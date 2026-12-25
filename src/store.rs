use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Params, Transaction, TransactionBehavior,
};

use crate::config::{
    ensure_private_dir, parse_repo_name, valid_phases, Ctx, DEFAULT_AGENT_COMMAND,
    DEFAULT_GLOBAL_MAX_CONCURRENT, DEFAULT_MAX_AUTO_DIFF_LINES, DEFAULT_REPO_MAX_CONCURRENT,
    LABEL_READY, PHASE_CI_WAIT, PHASE_CLAIM, SETTING_GLOBAL_MAX_CONCURRENT,
};
use crate::error::LumenError;

const ACTIVE_PREDICATE: &str = "phase NOT IN ('done', 'blocked')";
const SLOT_PREDICATE: &str = "phase NOT IN ('done', 'blocked', 'ci_wait')";

const SCHEMA_TABLES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS repos (
  name TEXT PRIMARY KEY,
  base_branch TEXT NOT NULL,
  ready_label TEXT NOT NULL DEFAULT 'ready',
  max_concurrent INTEGER NOT NULL DEFAULT 1,
  max_auto_diff_lines INTEGER NOT NULL DEFAULT 400,
  validate_command TEXT NOT NULL,
  pr_body_check TEXT,
  base_push_checks TEXT,
  high_risk_paths TEXT,
  agent_command TEXT NOT NULL DEFAULT 'pi',
  gh_config_dir TEXT
);

CREATE TABLE IF NOT EXISTS runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  repo TEXT NOT NULL,
  issue INTEGER NOT NULL,
  phase TEXT NOT NULL,
  branch TEXT NOT NULL,
  session_id TEXT,
  base_sha TEXT,
  head_sha TEXT,
  pr_number INTEGER,
  lease_until INTEGER NOT NULL,
  started_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  blocked_reason TEXT
);
"#;

const REPO_COLUMNS: &str = "name, base_branch, ready_label, max_concurrent, max_auto_diff_lines, validate_command, pr_body_check, base_push_checks, high_risk_paths, agent_command, gh_config_dir";

const RUN_COLUMNS: &str = "id, repo, issue, phase, branch, session_id, base_sha, head_sha, pr_number, lease_until, started_at, updated_at, blocked_reason";

fn schema_sql() -> String {
    format!(
        "{SCHEMA_TABLES_SQL}\nCREATE UNIQUE INDEX IF NOT EXISTS one_active_run\n  ON runs (repo, issue)\n  WHERE {ACTIVE_PREDICATE};\n"
    )
}

fn sqlite_error(action: &str, err: rusqlite::Error) -> LumenError {
    LumenError::Runtime(format!("could not {action}: {err}"))
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn ensure_known_setting(key: &str) -> Result<(), LumenError> {
    if key == SETTING_GLOBAL_MAX_CONCURRENT {
        Ok(())
    } else {
        Err(LumenError::Usage(format!(
            "unknown setting '{key}'; the only known setting is '{SETTING_GLOBAL_MAX_CONCURRENT}'"
        )))
    }
}

fn parse_positive_text(text: &str, what: &str) -> Result<i64, LumenError> {
    match text.parse::<i64>() {
        Ok(value) if value > 0 => Ok(value),
        _ => Err(LumenError::Usage(format!(
            "{what} must be a positive integer, got '{text}'"
        ))),
    }
}

fn validate_positive(value: i64, what: &str) -> Result<(), LumenError> {
    if value > 0 {
        Ok(())
    } else {
        Err(LumenError::Usage(format!(
            "{what} must be a positive integer"
        )))
    }
}

fn validate_label_text(label: &str) -> Result<(), LumenError> {
    if label.is_empty()
        || label.trim() != label
        || label.chars().count() > 50
        || label.chars().any(|c| c.is_control())
    {
        return Err(LumenError::Usage(format!(
            "ready label '{label}' must be 1 to 50 characters without leading, trailing, or control characters"
        )));
    }
    Ok(())
}

fn require_changed(changed: usize, missing: impl FnOnce() -> LumenError) -> Result<(), LumenError> {
    if changed == 0 {
        Err(missing())
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    pub name: String,
    pub base_branch: String,
    pub ready_label: String,
    pub max_concurrent: i64,
    pub max_auto_diff_lines: i64,
    pub validate_command: String,
    pub pr_body_check: Option<String>,
    pub base_push_checks: Option<String>,
    pub high_risk_paths: Option<String>,
    pub agent_command: String,
    pub gh_config_dir: Option<String>,
}

impl Repo {
    pub fn apply_auth(&self, command: &mut Command) {
        if let Some(dir) = &self.gh_config_dir {
            command.env("GH_CONFIG_DIR", dir);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRepo {
    pub name: String,
    pub base_branch: String,
    pub validate_command: String,
    pub ready_label: Option<String>,
    pub max_concurrent: Option<i64>,
    pub max_auto_diff_lines: Option<i64>,
    pub pr_body_check: Option<String>,
    pub base_push_checks: Option<String>,
    pub high_risk_paths: Option<String>,
    pub agent_command: Option<String>,
    pub gh_config_dir: Option<String>,
}

impl NewRepo {
    #[cfg(test)]
    pub fn new(
        name: impl Into<String>,
        base_branch: impl Into<String>,
        validate_command: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            base_branch: base_branch.into(),
            validate_command: validate_command.into(),
            ready_label: None,
            max_concurrent: None,
            max_auto_diff_lines: None,
            pr_body_check: None,
            base_push_checks: None,
            high_risk_paths: None,
            agent_command: None,
            gh_config_dir: None,
        }
    }

    pub fn resolve(&self) -> Result<Repo, LumenError> {
        parse_repo_name(&self.name)?;
        if self.base_branch.trim().is_empty() {
            return Err(LumenError::Usage(
                "base branch must not be empty".to_string(),
            ));
        }
        if self.validate_command.trim().is_empty() {
            return Err(LumenError::Usage(
                "validate command must not be empty".to_string(),
            ));
        }
        let ready_label = self
            .ready_label
            .clone()
            .unwrap_or_else(|| LABEL_READY.to_string());
        validate_label_text(&ready_label)?;
        let max_concurrent = self
            .max_concurrent
            .unwrap_or(DEFAULT_REPO_MAX_CONCURRENT as i64);
        validate_positive(max_concurrent, "max_concurrent")?;
        let max_auto_diff_lines = self
            .max_auto_diff_lines
            .unwrap_or(DEFAULT_MAX_AUTO_DIFF_LINES as i64);
        validate_positive(max_auto_diff_lines, "max_auto_diff_lines")?;
        let agent_command = self
            .agent_command
            .clone()
            .unwrap_or_else(|| DEFAULT_AGENT_COMMAND.to_string());
        if agent_command.trim().is_empty() {
            return Err(LumenError::Usage(
                "agent command must not be empty".to_string(),
            ));
        }
        Ok(Repo {
            name: self.name.clone(),
            base_branch: self.base_branch.clone(),
            ready_label,
            max_concurrent,
            max_auto_diff_lines,
            validate_command: self.validate_command.clone(),
            pr_body_check: self.pr_body_check.clone(),
            base_push_checks: self.base_push_checks.clone(),
            high_risk_paths: self.high_risk_paths.clone(),
            agent_command,
            gh_config_dir: self.gh_config_dir.clone(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub id: i64,
    pub repo: String,
    pub issue: i64,
    pub phase: String,
    pub branch: String,
    pub session_id: Option<String>,
    pub base_sha: Option<String>,
    pub head_sha: Option<String>,
    pub pr_number: Option<i64>,
    pub lease_until: i64,
    pub started_at: i64,
    pub updated_at: i64,
    pub blocked_reason: Option<String>,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(ctx: &Ctx) -> Result<Self, LumenError> {
        let path = ctx.db_path();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_private_dir(parent)?;
            }
        }
        let conn = Connection::open(&path).map_err(|e| sqlite_error("open state database", e))?;
        conn.busy_timeout(Duration::from_millis(5000))
            .map_err(|e| sqlite_error("set SQLite busy timeout", e))?;
        let mode: String = conn
            .query_row("PRAGMA journal_mode = WAL", (), |row| row.get(0))
            .map_err(|e| sqlite_error("set SQLite WAL mode", e))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(LumenError::Runtime(format!(
                "could not set SQLite WAL mode: journal_mode is '{mode}'"
            )));
        }
        conn.execute_batch(&schema_sql())
            .map_err(|e| sqlite_error("create schema", e))?;
        migrate_schema(&conn)?;
        conn.execute(
            "UPDATE runs SET phase = 'done', lease_until = 0, updated_at = ?1
             WHERE phase = 'blocked' AND EXISTS (
               SELECT 1 FROM runs newer
               WHERE newer.repo = runs.repo AND newer.issue = runs.issue AND newer.id > runs.id
             )",
            params![now_unix()],
        )
        .map_err(|e| sqlite_error("supersede stale blocked runs", e))?;
        Ok(Self { conn })
    }

    pub fn open_existing(ctx: &Ctx) -> Result<Self, LumenError> {
        let path = ctx.db_path();
        if !path.is_file() {
            return Err(LumenError::NotFound(format!(
                "state database '{}' does not exist",
                path.display()
            )));
        }
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|e| sqlite_error("open state database", e))?;
        conn.busy_timeout(Duration::from_millis(5000))
            .map_err(|e| sqlite_error("set SQLite busy timeout", e))?;
        Ok(Self { conn })
    }

    pub fn schema_present(&self) -> Result<bool, LumenError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE
                    (type = 'table' AND name IN ('settings', 'repos', 'runs'))
                    OR (type = 'index' AND name = 'one_active_run')",
            )
            .map_err(|e| sqlite_error("check state database schema", e))?;
        let names: Vec<String> = stmt
            .query_map((), |row| row.get(0))
            .map_err(|e| sqlite_error("check state database schema", e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| sqlite_error("check state database schema", e))?;
        Ok(["settings", "repos", "runs", "one_active_run"]
            .iter()
            .all(|expected| names.iter().any(|name| name == expected)))
    }

    pub fn get_setting(&self, key: &str) -> Result<i64, LumenError> {
        ensure_known_setting(key)?;
        let stored: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| sqlite_error("read setting", e))?;
        match stored {
            None => Ok(DEFAULT_GLOBAL_MAX_CONCURRENT as i64),
            Some(value) => value
                .parse::<i64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| {
                    LumenError::Runtime(format!(
                        "setting '{key}' has invalid stored value '{value}'; expected a positive integer"
                    ))
                }),
        }
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), LumenError> {
        ensure_known_setting(key)?;
        let parsed = parse_positive_text(value, &format!("setting '{key}'"))?;
        self.conn
            .execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, parsed.to_string()],
            )
            .map_err(|e| sqlite_error("write setting", e))?;
        Ok(())
    }

    pub fn insert_repo(&self, repo: &NewRepo) -> Result<Repo, LumenError> {
        let stored = repo.resolve()?;
        self.insert_resolved_repo(&stored)?;
        Ok(stored)
    }

    pub fn insert_resolved_repo(&self, stored: &Repo) -> Result<(), LumenError> {
        self.conn
            .execute(
                "INSERT INTO repos (name, base_branch, ready_label, max_concurrent,
                    max_auto_diff_lines, validate_command, pr_body_check, base_push_checks,
                    high_risk_paths, agent_command, gh_config_dir)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    stored.name,
                    stored.base_branch,
                    stored.ready_label,
                    stored.max_concurrent,
                    stored.max_auto_diff_lines,
                    stored.validate_command,
                    stored.pr_body_check.as_deref(),
                    stored.base_push_checks.as_deref(),
                    stored.high_risk_paths.as_deref(),
                    stored.agent_command,
                    stored.gh_config_dir.as_deref(),
                ],
            )
            .map_err(|e| sqlite_error("insert repository", e))?;
        Ok(())
    }

    pub fn get_repo(&self, name: &str) -> Result<Option<Repo>, LumenError> {
        let sql = format!("SELECT {REPO_COLUMNS} FROM repos WHERE name = ?1");
        self.conn
            .query_row(&sql, params![name], row_to_repo)
            .optional()
            .map_err(|e| sqlite_error("read repository", e))
    }

    pub fn list_repos(&self) -> Result<Vec<Repo>, LumenError> {
        let sql = format!("SELECT {REPO_COLUMNS} FROM repos ORDER BY name");
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| sqlite_error("list repositories", e))?;
        let rows = stmt
            .query_map((), row_to_repo)
            .map_err(|e| sqlite_error("list repositories", e))?;
        let mut repos = Vec::new();
        for row in rows {
            repos.push(row.map_err(|e| sqlite_error("read repository row", e))?);
        }
        Ok(repos)
    }

    pub fn set_repo_max_concurrent(
        &self,
        name: &str,
        max_concurrent: i64,
    ) -> Result<(), LumenError> {
        validate_positive(max_concurrent, "max_concurrent")?;
        let changed = self
            .conn
            .execute(
                "UPDATE repos SET max_concurrent = ?1 WHERE name = ?2",
                params![max_concurrent, name],
            )
            .map_err(|e| sqlite_error("update repository", e))?;
        require_changed(changed, || {
            LumenError::NotFound(format!("repository '{name}' not found"))
        })
    }

    pub fn set_repo_gh_config_dir(
        &self,
        name: &str,
        gh_config_dir: Option<&str>,
    ) -> Result<(), LumenError> {
        let changed = self
            .conn
            .execute(
                "UPDATE repos SET gh_config_dir = ?1 WHERE name = ?2",
                params![gh_config_dir, name],
            )
            .map_err(|e| sqlite_error("update repository", e))?;
        require_changed(changed, || {
            LumenError::NotFound(format!("repository '{name}' not found"))
        })
    }

    pub fn insert_run(
        &self,
        repo: &str,
        issue: i64,
        branch: &str,
        lease_until: i64,
        now: i64,
    ) -> Result<i64, LumenError> {
        parse_repo_name(repo)?;
        validate_positive(issue, "issue")?;
        if branch.trim().is_empty() {
            return Err(LumenError::Usage("branch must not be empty".to_string()));
        }
        if lease_until < 0 {
            return Err(LumenError::Usage(
                "lease_until must be a non-negative unix timestamp".to_string(),
            ));
        }
        if now < 0 {
            return Err(LumenError::Usage(
                "now must be a non-negative unix timestamp".to_string(),
            ));
        }
        self.conn
            .execute(
                "INSERT INTO runs (repo, issue, phase, branch, lease_until, started_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![repo, issue, PHASE_CLAIM, branch, lease_until, now],
            )
            .map_err(|e| sqlite_error("insert run", e))?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn supersede_blocked_runs(
        &self,
        repo: &str,
        issue: i64,
        now: i64,
    ) -> Result<(), LumenError> {
        parse_repo_name(repo)?;
        validate_positive(issue, "issue")?;
        if now < 0 {
            return Err(LumenError::Usage(
                "now must be a non-negative unix timestamp".to_string(),
            ));
        }
        self.conn
            .execute(
                "UPDATE runs SET phase = 'done', lease_until = 0, updated_at = ?1
                 WHERE repo = ?2 AND issue = ?3 AND phase = 'blocked'",
                params![now, repo, issue],
            )
            .map_err(|e| sqlite_error("supersede blocked runs", e))?;
        Ok(())
    }

    pub fn supersede_blocked_runs_without_pr(
        &self,
        repo: &str,
        issue: i64,
        now: i64,
    ) -> Result<(), LumenError> {
        parse_repo_name(repo)?;
        validate_positive(issue, "issue")?;
        if now < 0 {
            return Err(LumenError::Usage(
                "now must be a non-negative unix timestamp".to_string(),
            ));
        }
        self.conn
            .execute(
                "UPDATE runs SET phase = 'done', lease_until = 0, updated_at = ?1
                 WHERE repo = ?2 AND issue = ?3 AND phase = 'blocked' AND pr_number IS NULL",
                params![now, repo, issue],
            )
            .map_err(|e| sqlite_error("supersede queued blocked runs", e))?;
        Ok(())
    }

    pub fn get_run(&self, run_id: i64) -> Result<Option<Run>, LumenError> {
        let sql = format!("SELECT {RUN_COLUMNS} FROM runs WHERE id = ?1");
        self.conn
            .query_row(&sql, params![run_id], row_to_run)
            .optional()
            .map_err(|e| sqlite_error("read run", e))
    }

    pub fn latest_run(&self, repo: &str, issue: i64) -> Result<Option<Run>, LumenError> {
        let sql = format!(
            "SELECT {RUN_COLUMNS} FROM runs WHERE repo = ?1 AND issue = ?2 ORDER BY id DESC LIMIT 1"
        );
        self.conn
            .query_row(&sql, params![repo, issue], row_to_run)
            .optional()
            .map_err(|e| sqlite_error("read latest run", e))
    }

    pub fn active_run(&self, repo: &str, issue: i64) -> Result<Option<Run>, LumenError> {
        let sql = format!(
            "SELECT {RUN_COLUMNS} FROM runs WHERE repo = ?1 AND issue = ?2 AND {ACTIVE_PREDICATE} LIMIT 1"
        );
        self.conn
            .query_row(&sql, params![repo, issue], row_to_run)
            .optional()
            .map_err(|e| sqlite_error("read active run", e))
    }

    pub fn list_active_runs(&self) -> Result<Vec<Run>, LumenError> {
        let sql = format!("SELECT {RUN_COLUMNS} FROM runs WHERE {ACTIVE_PREDICATE} ORDER BY id");
        self.query_runs(&sql, ())
    }

    pub fn list_unfinished_runs(&self) -> Result<Vec<Run>, LumenError> {
        let sql = format!("SELECT {RUN_COLUMNS} FROM runs WHERE phase != 'done' ORDER BY id");
        self.query_runs(&sql, ())
    }

    #[cfg(test)]
    pub fn list_runs_for_issue(&self, issue: i64) -> Result<Vec<Run>, LumenError> {
        let sql = format!("SELECT {RUN_COLUMNS} FROM runs WHERE issue = ?1 ORDER BY id DESC");
        self.query_runs(&sql, params![issue])
    }

    pub fn list_ci_wait_runs(&self) -> Result<Vec<Run>, LumenError> {
        let sql = format!("SELECT {RUN_COLUMNS} FROM runs WHERE phase = ?1 ORDER BY id");
        self.query_runs(&sql, params![PHASE_CI_WAIT])
    }

    pub fn active_run_count(&self) -> Result<i64, LumenError> {
        let sql = format!("SELECT COUNT(*) FROM runs WHERE {SLOT_PREDICATE}");
        self.conn
            .query_row(&sql, (), |row| row.get(0))
            .map_err(|e| sqlite_error("count active runs", e))
    }

    pub fn active_run_count_for_repo(&self, repo: &str) -> Result<i64, LumenError> {
        let sql = format!("SELECT COUNT(*) FROM runs WHERE repo = ?1 AND {SLOT_PREDICATE}");
        self.conn
            .query_row(&sql, params![repo], |row| row.get(0))
            .map_err(|e| sqlite_error("count active runs", e))
    }

    pub fn stale_active_runs(&self, now: i64) -> Result<Vec<Run>, LumenError> {
        let sql = format!(
            "SELECT {RUN_COLUMNS} FROM runs WHERE {SLOT_PREDICATE} AND lease_until <= ?1 ORDER BY id"
        );
        self.query_runs(&sql, params![now])
    }

    pub fn set_run_phase(&self, run_id: i64, phase: &str) -> Result<(), LumenError> {
        if !valid_phases().contains(&phase) {
            return Err(LumenError::Usage(format!("unknown run phase '{phase}'")));
        }
        self.update_run(
            "UPDATE runs SET phase = ?1, updated_at = ?2 WHERE id = ?3",
            params![phase, now_unix(), run_id],
            run_id,
        )
    }

    pub fn set_run_lease(&self, run_id: i64, lease_until: i64) -> Result<(), LumenError> {
        if lease_until < 0 {
            return Err(LumenError::Usage(
                "lease_until must be a non-negative unix timestamp".to_string(),
            ));
        }
        self.update_run(
            "UPDATE runs SET lease_until = ?1, updated_at = ?2 WHERE id = ?3",
            params![lease_until, now_unix(), run_id],
            run_id,
        )
    }

    pub fn expire_run_lease(&self, run_id: i64) -> Result<(), LumenError> {
        let now = now_unix();
        let sql = format!(
            "UPDATE runs SET lease_until = ?1, updated_at = ?1 WHERE id = ?2 AND {ACTIVE_PREDICATE}"
        );
        let changed = self
            .conn
            .execute(&sql, params![now, run_id])
            .map_err(|e| sqlite_error("expire run lease", e))?;
        require_changed(changed, || {
            LumenError::NotFound(format!("active run {run_id} not found"))
        })
    }

    pub fn set_run_session_id(&self, run_id: i64, session_id: &str) -> Result<(), LumenError> {
        if session_id.trim().is_empty() {
            return Err(LumenError::Usage(
                "session id must not be empty".to_string(),
            ));
        }
        self.update_run(
            "UPDATE runs SET session_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![session_id, now_unix(), run_id],
            run_id,
        )
    }

    pub fn clear_run_session_id(&self, run_id: i64) -> Result<(), LumenError> {
        self.update_run(
            "UPDATE runs SET session_id = NULL, updated_at = ?1 WHERE id = ?2",
            params![now_unix(), run_id],
            run_id,
        )
    }

    pub fn set_run_base_sha(&self, run_id: i64, base_sha: &str) -> Result<(), LumenError> {
        if base_sha.trim().is_empty() {
            return Err(LumenError::Usage("base SHA must not be empty".to_string()));
        }
        self.update_run(
            "UPDATE runs SET base_sha = ?1, updated_at = ?2 WHERE id = ?3",
            params![base_sha, now_unix(), run_id],
            run_id,
        )
    }

    pub fn set_run_head_sha(&self, run_id: i64, head_sha: &str) -> Result<(), LumenError> {
        if head_sha.trim().is_empty() {
            return Err(LumenError::Usage("head SHA must not be empty".to_string()));
        }
        self.update_run(
            "UPDATE runs SET head_sha = ?1, updated_at = ?2 WHERE id = ?3",
            params![head_sha, now_unix(), run_id],
            run_id,
        )
    }

    pub fn set_run_pr_number(&self, run_id: i64, pr_number: i64) -> Result<(), LumenError> {
        validate_positive(pr_number, "PR number")?;
        self.update_run(
            "UPDATE runs SET pr_number = ?1, updated_at = ?2 WHERE id = ?3",
            params![pr_number, now_unix(), run_id],
            run_id,
        )
    }

    pub fn finish_run(&self, run_id: i64) -> Result<(), LumenError> {
        self.update_run(
            "UPDATE runs SET phase = 'done', lease_until = 0, updated_at = ?1 WHERE id = ?2",
            params![now_unix(), run_id],
            run_id,
        )
    }

    pub fn block_run(&self, run_id: i64, reason: &str) -> Result<(), LumenError> {
        if reason.trim().is_empty() {
            return Err(LumenError::Usage(
                "blocked reason must not be empty".to_string(),
            ));
        }
        self.update_run(
            "UPDATE runs SET phase = 'blocked', blocked_reason = ?1, lease_until = 0,
                updated_at = ?2 WHERE id = ?3",
            params![reason, now_unix(), run_id],
            run_id,
        )
    }

    pub fn delete_run(&self, run_id: i64) -> Result<(), LumenError> {
        let changed = self
            .conn
            .execute(
                "DELETE FROM runs WHERE id = ?1 AND phase = ?2",
                params![run_id, PHASE_CLAIM],
            )
            .map_err(|e| sqlite_error("delete run", e))?;
        require_changed(changed, || {
            LumenError::NotFound(format!("claim run {run_id} not found"))
        })
    }

    pub fn immediate_transaction<T>(
        &self,
        f: impl FnOnce(&Store) -> Result<T, LumenError>,
    ) -> Result<T, LumenError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(|e| sqlite_error("begin transaction", e))?;
        let value = f(self)?;
        tx.commit()
            .map_err(|e| sqlite_error("commit transaction", e))?;
        Ok(value)
    }

    fn update_run<P: Params>(&self, sql: &str, params: P, run_id: i64) -> Result<(), LumenError> {
        let changed = self
            .conn
            .execute(sql, params)
            .map_err(|e| sqlite_error("update run", e))?;
        require_changed(changed, || {
            LumenError::NotFound(format!("run {run_id} not found"))
        })
    }

    fn query_runs<P: Params>(&self, sql: &str, params: P) -> Result<Vec<Run>, LumenError> {
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|e| sqlite_error("query runs", e))?;
        let rows = stmt
            .query_map(params, row_to_run)
            .map_err(|e| sqlite_error("query runs", e))?;
        let mut runs = Vec::new();
        for row in rows {
            runs.push(row.map_err(|e| sqlite_error("read run row", e))?);
        }
        Ok(runs)
    }
}

fn migrate_schema(conn: &Connection) -> Result<(), LumenError> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(repos)")
        .map_err(|e| sqlite_error("read repositories schema", e))?;
    let has_column = stmt
        .query_map((), |row| row.get::<_, String>(1))
        .map_err(|e| sqlite_error("read repositories schema", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| sqlite_error("read repositories schema", e))?
        .iter()
        .any(|name| name == "gh_config_dir");
    if !has_column {
        conn.execute("ALTER TABLE repos ADD COLUMN gh_config_dir TEXT", ())
            .map_err(|e| sqlite_error("migrate repositories schema", e))?;
    }
    Ok(())
}

fn row_to_repo(row: &rusqlite::Row<'_>) -> rusqlite::Result<Repo> {
    Ok(Repo {
        name: row.get(0)?,
        base_branch: row.get(1)?,
        ready_label: row.get(2)?,
        max_concurrent: row.get(3)?,
        max_auto_diff_lines: row.get(4)?,
        validate_command: row.get(5)?,
        pr_body_check: row.get(6)?,
        base_push_checks: row.get(7)?,
        high_risk_paths: row.get(8)?,
        agent_command: row.get(9)?,
        gh_config_dir: row.get(10)?,
    })
}

fn row_to_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<Run> {
    Ok(Run {
        id: row.get(0)?,
        repo: row.get(1)?,
        issue: row.get(2)?,
        phase: row.get(3)?,
        branch: row.get(4)?,
        session_id: row.get(5)?,
        base_sha: row.get(6)?,
        head_sha: row.get(7)?,
        pr_number: row.get(8)?,
        lease_until: row.get(9)?,
        started_at: row.get(10)?,
        updated_at: row.get(11)?,
        blocked_reason: row.get(12)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use crate::config::{
        PHASE_BLOCKED, PHASE_CLAIM, PHASE_DONE, PHASE_MERGE, PHASE_PREPARE, PHASE_REVIEW,
    };
    use crate::error::LumenError;

    fn open_store() -> (tempfile::TempDir, Ctx, Store) {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        let store = Store::open(&ctx).unwrap();
        (tmp, ctx, store)
    }

    fn insert_test_run(store: &Store, repo: &str, issue: i64, lease: i64, now: i64) -> i64 {
        store
            .insert_run(
                repo,
                issue,
                &format!("lumen/issue-{issue}-work"),
                lease,
                now,
            )
            .unwrap()
    }

    #[test]
    fn open_creates_private_dir_and_sets_wal_and_busy_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        assert!(!state_dir.exists());
        let ctx = Ctx::with_state_dir(&state_dir);
        let store = Store::open(&ctx).unwrap();

        let mode = fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert!(ctx.db_path().exists());

        let journal_mode: String = store
            .conn
            .query_row("PRAGMA journal_mode", (), |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        let busy_timeout: i64 = store
            .conn
            .query_row("PRAGMA busy_timeout", (), |row| row.get(0))
            .unwrap();
        assert_eq!(busy_timeout, 5000);
    }

    #[test]
    fn open_is_idempotent() {
        let (_tmp, ctx, store) = open_store();
        drop(store);
        let second = Store::open(&ctx).unwrap();
        let third = Store::open(&ctx).unwrap();
        let tables: Vec<String> = third
            .conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap()
            .query_map((), |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(tables, vec!["repos", "runs", "settings"]);
        drop(second);
        drop(third);
        let fourth = Store::open(&ctx).unwrap();
        assert_eq!(fourth.active_run_count().unwrap(), 0);
    }

    #[test]
    fn schema_has_exact_columns_and_active_unique_index() {
        let (_tmp, _ctx, store) = open_store();
        let conn = &store.conn;

        let columns = |table: &str| -> Vec<(String, String, bool, Option<String>, bool)> {
            let sql = format!("PRAGMA table_info({table})");
            conn.prepare(&sql)
                .unwrap()
                .query_map((), |row| {
                    Ok((
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)? != 0,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, i64>(5)? != 0,
                    ))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };

        let settings = columns("settings");
        assert_eq!(
            settings,
            vec![
                ("key".to_string(), "TEXT".to_string(), false, None, true),
                ("value".to_string(), "TEXT".to_string(), true, None, false),
            ]
        );

        let repos = columns("repos");
        let repo_names: Vec<&str> = repos.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(
            repo_names,
            vec![
                "name",
                "base_branch",
                "ready_label",
                "max_concurrent",
                "max_auto_diff_lines",
                "validate_command",
                "pr_body_check",
                "base_push_checks",
                "high_risk_paths",
                "agent_command",
                "gh_config_dir",
            ]
        );
        assert_eq!(repos[2].3.as_deref(), Some("'ready'"));
        assert_eq!(repos[3].3.as_deref(), Some("1"));
        assert_eq!(repos[4].3.as_deref(), Some("400"));
        assert_eq!(repos[9].3.as_deref(), Some("'pi'"));
        assert_eq!(repos[10].3, None);
        assert!(repos[0].4);

        let runs = columns("runs");
        let run_names: Vec<&str> = runs.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(
            run_names,
            vec![
                "id",
                "repo",
                "issue",
                "phase",
                "branch",
                "session_id",
                "base_sha",
                "head_sha",
                "pr_number",
                "lease_until",
                "started_at",
                "updated_at",
                "blocked_reason",
            ]
        );
        assert!(runs[0].4);

        let index_rows: Vec<(String, bool, bool)> = conn
            .prepare("PRAGMA index_list(runs)")
            .unwrap()
            .query_map((), |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? != 0,
                    row.get::<_, i64>(4)? != 0,
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(index_rows, vec![("one_active_run".to_string(), true, true)]);
        let index_columns: Vec<String> = conn
            .prepare("PRAGMA index_info(one_active_run)")
            .unwrap()
            .query_map((), |row| row.get::<_, String>(2))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(index_columns, vec!["repo", "issue"]);
        let index_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'one_active_run'",
                (),
                |row| row.get(0),
            )
            .unwrap();
        assert!(index_sql.contains("WHERE phase NOT IN ('done', 'blocked')"));
        assert!(index_sql.to_ascii_uppercase().contains("UNIQUE"));

        let triggers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'",
                (),
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(triggers, 0);
        let user_version: i64 = conn
            .query_row("PRAGMA user_version", (), |row| row.get(0))
            .unwrap();
        assert_eq!(user_version, 0);
    }

    #[test]
    fn unique_active_run_blocks_duplicates_until_done_or_blocked() {
        let (_tmp, _ctx, store) = open_store();
        let first = insert_test_run(&store, "owner/name", 7, 500, 100);
        let second = store.insert_run("owner/name", 7, "lumen/issue-7-second", 500, 100);
        assert!(matches!(second, Err(LumenError::Runtime(_))));

        store.finish_run(first).unwrap();
        let done = store.get_run(first).unwrap().unwrap();
        assert_eq!(done.phase, PHASE_DONE);
        assert_eq!(done.lease_until, 0);

        let second = insert_test_run(&store, "owner/name", 7, 500, 100);
        store.block_run(second, "needs a design decision").unwrap();
        let blocked = store.get_run(second).unwrap().unwrap();
        assert_eq!(blocked.phase, PHASE_BLOCKED);
        assert_eq!(blocked.lease_until, 0);

        let third = insert_test_run(&store, "owner/name", 7, 500, 100);
        assert_ne!(third, first);
        assert_ne!(third, second);
        assert!(store.active_run("owner/name", 7).unwrap().is_some());

        let other_issue = insert_test_run(&store, "owner/name", 8, 500, 100);
        let other_repo = insert_test_run(&store, "owner/other", 7, 500, 100);
        assert_ne!(other_issue, other_repo);
    }

    #[test]
    fn superseding_blocked_runs_clears_old_rows_from_status_queries() {
        let (_tmp, _ctx, store) = open_store();
        let blocked = insert_test_run(&store, "owner/name", 7, 500, 100);
        store.block_run(blocked, "needs a decision").unwrap();
        let active = insert_test_run(&store, "owner/name", 7, 500, 200);
        assert_eq!(
            store.get_run(blocked).unwrap().unwrap().phase,
            PHASE_BLOCKED
        );

        store.supersede_blocked_runs("owner/name", 7, 300).unwrap();
        let old = store.get_run(blocked).unwrap().unwrap();
        assert_eq!(old.phase, PHASE_DONE);
        assert_eq!(old.lease_until, 0);
        assert_eq!(old.updated_at, 300);
        assert_eq!(
            store
                .list_unfinished_runs()
                .unwrap()
                .into_iter()
                .map(|run| run.id)
                .collect::<Vec<_>>(),
            vec![active]
        );
    }

    #[test]
    fn open_supersedes_legacy_blocked_runs_with_newer_runs() {
        let (_tmp, ctx, store) = open_store();
        let blocked = insert_test_run(&store, "owner/name", 7, 500, 100);
        store.block_run(blocked, "needs a decision").unwrap();
        let active = insert_test_run(&store, "owner/name", 7, 500, 200);
        store
            .conn
            .execute(
                "UPDATE runs SET phase = 'blocked' WHERE id = ?1",
                params![blocked],
            )
            .unwrap();
        drop(store);

        let reopened = Store::open(&ctx).unwrap();
        assert_eq!(
            reopened.get_run(blocked).unwrap().unwrap().phase,
            PHASE_DONE
        );
        assert_eq!(
            reopened
                .list_unfinished_runs()
                .unwrap()
                .into_iter()
                .map(|run| run.id)
                .collect::<Vec<_>>(),
            vec![active]
        );
    }

    #[test]
    fn run_queries_use_shared_active_definition() {
        let (_tmp, _ctx, store) = open_store();
        let active_claim = insert_test_run(&store, "a/b", 1, 100, 10);
        let active_review = insert_test_run(&store, "a/b", 2, 500, 10);
        store.set_run_phase(active_review, PHASE_REVIEW).unwrap();
        let done = insert_test_run(&store, "a/b", 3, 40, 10);
        store.finish_run(done).unwrap();
        let blocked = insert_test_run(&store, "a/b", 4, 40, 10);
        store.block_run(blocked, "blocked reason").unwrap();
        let other_repo = insert_test_run(&store, "c/d", 1, 100, 10);

        assert_eq!(store.active_run_count().unwrap(), 3);
        assert_eq!(store.active_run_count_for_repo("a/b").unwrap(), 2);
        assert_eq!(store.active_run_count_for_repo("c/d").unwrap(), 1);
        assert_eq!(store.active_run_count_for_repo("x/y").unwrap(), 0);

        let active_ids: Vec<i64> = store
            .list_active_runs()
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(active_ids, vec![active_claim, active_review, other_repo]);

        assert_eq!(
            store.active_run("a/b", 1).unwrap().unwrap().id,
            active_claim
        );
        assert!(store.active_run("a/b", 3).unwrap().is_none());
        assert!(store.active_run("a/b", 4).unwrap().is_none());
        assert_eq!(store.latest_run("a/b", 3).unwrap().unwrap().id, done);
        assert_eq!(store.latest_run("a/b", 4).unwrap().unwrap().id, blocked);
        assert!(store.latest_run("a/b", 99).unwrap().is_none());

        let stale_ids: Vec<i64> = store
            .stale_active_runs(100)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(stale_ids, vec![active_claim, other_repo]);
        let stale_at_99: Vec<i64> = store
            .stale_active_runs(99)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert!(stale_at_99.is_empty());
        let stale_at_500: Vec<i64> = store
            .stale_active_runs(500)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(stale_at_500, vec![active_claim, active_review, other_repo]);

        let across: Vec<Run> = store.list_runs_for_issue(1).unwrap();
        assert_eq!(
            across.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![other_repo, active_claim]
        );
        assert_eq!(store.list_runs_for_issue(3).unwrap().len(), 1);
        assert_eq!(
            store.list_runs_for_issue(4).unwrap()[0].phase,
            PHASE_BLOCKED
        );

        store.finish_run(active_claim).unwrap();
        let across_done = store.list_runs_for_issue(1).unwrap();
        assert_eq!(across_done.len(), 2);
        assert!(across_done.iter().any(|r| r.phase == PHASE_DONE));
    }

    #[test]
    fn settings_defaults_persist_and_reject_invalid_input() {
        let (_tmp, ctx, store) = open_store();
        assert_eq!(
            store.get_setting(SETTING_GLOBAL_MAX_CONCURRENT).unwrap(),
            DEFAULT_GLOBAL_MAX_CONCURRENT as i64
        );

        store
            .set_setting(SETTING_GLOBAL_MAX_CONCURRENT, "3")
            .unwrap();
        assert_eq!(store.get_setting(SETTING_GLOBAL_MAX_CONCURRENT).unwrap(), 3);
        drop(store);
        let reopened = Store::open(&ctx).unwrap();
        assert_eq!(
            reopened.get_setting(SETTING_GLOBAL_MAX_CONCURRENT).unwrap(),
            3
        );

        for bad_key in ["unknown", "", "global_max_concurrent_2"] {
            assert!(matches!(
                reopened.get_setting(bad_key),
                Err(LumenError::Usage(_))
            ));
            assert!(matches!(
                reopened.set_setting(bad_key, "2"),
                Err(LumenError::Usage(_))
            ));
        }
        for bad_value in ["0", "-1", "abc", "", " 2", "2.5"] {
            assert!(matches!(
                reopened.set_setting(SETTING_GLOBAL_MAX_CONCURRENT, bad_value),
                Err(LumenError::Usage(_))
            ));
        }
        assert_eq!(
            reopened.get_setting(SETTING_GLOBAL_MAX_CONCURRENT).unwrap(),
            3
        );
    }

    #[test]
    fn repos_round_trip_defaults_json_fields_and_updates() {
        let (_tmp, _ctx, store) = open_store();
        let defaults = NewRepo::new("owner/name", "main", "./scripts/validate");
        let inserted = store.insert_repo(&defaults).unwrap();
        assert_eq!(inserted.ready_label, "ready");
        assert_eq!(inserted.max_concurrent, 1);
        assert_eq!(inserted.max_auto_diff_lines, 400);
        assert_eq!(inserted.agent_command, "pi");
        assert_eq!(inserted.pr_body_check, None);
        assert_eq!(inserted.base_push_checks, None);
        assert_eq!(inserted.high_risk_paths, None);
        assert_eq!(inserted.gh_config_dir, None);
        assert_eq!(store.get_repo("owner/name").unwrap().unwrap(), inserted);

        let mut full = NewRepo::new("owner/other", "develop", "make test");
        full.ready_label = Some("go".to_string());
        full.max_concurrent = Some(3);
        full.max_auto_diff_lines = Some(250);
        full.pr_body_check = Some("grep -q '## Summary'".to_string());
        full.base_push_checks = Some(r#"["cargo test","cargo clippy"]"#.to_string());
        full.high_risk_paths = Some(r#"["internal/auth/","Cargo.lock"]"#.to_string());
        full.agent_command = Some("custom-agent".to_string());
        full.gh_config_dir = Some("/tmp/gh-other".to_string());
        let inserted_full = store.insert_repo(&full).unwrap();
        let got_full = store.get_repo("owner/other").unwrap().unwrap();
        assert_eq!(got_full, inserted_full);
        assert_eq!(got_full.ready_label, "go");
        assert_eq!(got_full.max_concurrent, 3);
        assert_eq!(got_full.max_auto_diff_lines, 250);
        assert_eq!(
            got_full.pr_body_check.as_deref(),
            Some("grep -q '## Summary'")
        );
        assert_eq!(
            got_full.base_push_checks.as_deref(),
            Some(r#"["cargo test","cargo clippy"]"#)
        );
        assert_eq!(
            got_full.high_risk_paths.as_deref(),
            Some(r#"["internal/auth/","Cargo.lock"]"#)
        );
        assert_eq!(got_full.agent_command, "custom-agent");
        assert_eq!(got_full.gh_config_dir.as_deref(), Some("/tmp/gh-other"));

        let names: Vec<String> = store
            .list_repos()
            .unwrap()
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(names, vec!["owner/name", "owner/other"]);

        store.set_repo_max_concurrent("owner/name", 4).unwrap();
        let updated = store.get_repo("owner/name").unwrap().unwrap();
        assert_eq!(updated.max_concurrent, 4);
        assert_eq!(updated.ready_label, "ready");
        assert_eq!(updated.validate_command, "./scripts/validate");

        assert!(matches!(
            store.set_repo_max_concurrent("owner/name", 0),
            Err(LumenError::Usage(_))
        ));
        assert!(matches!(
            store.set_repo_max_concurrent("owner/name", -2),
            Err(LumenError::Usage(_))
        ));
        assert!(matches!(
            store.set_repo_max_concurrent("owner/missing", 2),
            Err(LumenError::NotFound(_))
        ));
        store
            .set_repo_gh_config_dir("owner/name", Some("/tmp/gh-name"))
            .unwrap();
        assert_eq!(
            store
                .get_repo("owner/name")
                .unwrap()
                .unwrap()
                .gh_config_dir
                .as_deref(),
            Some("/tmp/gh-name")
        );
        store.set_repo_gh_config_dir("owner/name", None).unwrap();
        assert_eq!(
            store.get_repo("owner/name").unwrap().unwrap().gh_config_dir,
            None
        );
        assert!(matches!(
            store.set_repo_gh_config_dir("owner/missing", Some("/tmp/gh")),
            Err(LumenError::NotFound(_))
        ));
        assert!(matches!(
            store.insert_repo(&NewRepo::new("owner/name", "main", "./validate")),
            Err(LumenError::Runtime(_))
        ));
    }

    #[test]
    fn open_migrates_repositories_table_to_add_gh_config_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::with_state_dir(tmp.path().join("state"));
        ctx.ensure_state_dir().unwrap();
        let conn = Connection::open(ctx.db_path()).unwrap();
        conn.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE repos (
               name TEXT PRIMARY KEY,
               base_branch TEXT NOT NULL,
               ready_label TEXT NOT NULL DEFAULT 'ready',
               max_concurrent INTEGER NOT NULL DEFAULT 1,
               max_auto_diff_lines INTEGER NOT NULL DEFAULT 400,
               validate_command TEXT NOT NULL,
               pr_body_check TEXT,
               base_push_checks TEXT,
               high_risk_paths TEXT,
               agent_command TEXT NOT NULL DEFAULT 'pi'
             );",
        )
        .unwrap();
        drop(conn);

        let store = Store::open(&ctx).unwrap();
        let repo = store
            .insert_repo(&NewRepo::new("owner/name", "main", "./validate"))
            .unwrap();
        assert_eq!(repo.gh_config_dir, None);
        store
            .set_repo_gh_config_dir("owner/name", Some("/tmp/gh-name"))
            .unwrap();
        assert_eq!(
            store
                .get_repo("owner/name")
                .unwrap()
                .unwrap()
                .gh_config_dir
                .as_deref(),
            Some("/tmp/gh-name")
        );
    }

    #[test]
    fn repo_insert_rejects_invalid_input() {
        let (_tmp, _ctx, store) = open_store();
        for bad_name in ["owner", "owner/", "/name", "a/b/c", "a b/c", "a/.."] {
            let repo = NewRepo::new(bad_name, "main", "./validate");
            assert!(
                matches!(store.insert_repo(&repo), Err(LumenError::Usage(_))),
                "{bad_name} should be a usage error"
            );
        }

        let mut repo = NewRepo::new("owner/name", "  ", "./validate");
        assert!(matches!(
            store.insert_repo(&repo),
            Err(LumenError::Usage(_))
        ));
        repo.base_branch = "main".to_string();
        repo.validate_command = "  ".to_string();
        assert!(matches!(
            store.insert_repo(&repo),
            Err(LumenError::Usage(_))
        ));
        repo.validate_command = "./validate".to_string();

        let mut bad_label = repo.clone();
        bad_label.ready_label = Some("".to_string());
        assert!(matches!(
            store.insert_repo(&bad_label),
            Err(LumenError::Usage(_))
        ));
        bad_label.ready_label = Some(" ready ".to_string());
        assert!(matches!(
            store.insert_repo(&bad_label),
            Err(LumenError::Usage(_))
        ));
        bad_label.ready_label = Some("bad\nlabel".to_string());
        assert!(matches!(
            store.insert_repo(&bad_label),
            Err(LumenError::Usage(_))
        ));
        bad_label.ready_label = Some("x".repeat(51));
        assert!(matches!(
            store.insert_repo(&bad_label),
            Err(LumenError::Usage(_))
        ));

        let mut bad_concurrency = repo.clone();
        bad_concurrency.max_concurrent = Some(0);
        assert!(matches!(
            store.insert_repo(&bad_concurrency),
            Err(LumenError::Usage(_))
        ));
        bad_concurrency.max_concurrent = Some(-1);
        assert!(matches!(
            store.insert_repo(&bad_concurrency),
            Err(LumenError::Usage(_))
        ));

        let mut bad_diff = repo.clone();
        bad_diff.max_auto_diff_lines = Some(0);
        assert!(matches!(
            store.insert_repo(&bad_diff),
            Err(LumenError::Usage(_))
        ));
        bad_diff.max_auto_diff_lines = Some(-5);
        assert!(matches!(
            store.insert_repo(&bad_diff),
            Err(LumenError::Usage(_))
        ));

        let mut bad_agent = repo.clone();
        bad_agent.agent_command = Some("  ".to_string());
        assert!(matches!(
            store.insert_repo(&bad_agent),
            Err(LumenError::Usage(_))
        ));

        assert!(store.list_repos().unwrap().is_empty());
    }

    #[test]
    fn ci_wait_runs_are_parked_and_do_not_occupy_slots_or_stale_resume() {
        let (_tmp, _ctx, store) = open_store();
        let parked = insert_test_run(&store, "a/b", 1, 500, 10);
        store
            .set_run_phase(parked, crate::config::PHASE_CI_WAIT)
            .unwrap();

        assert_eq!(store.active_run_count().unwrap(), 0);
        assert_eq!(store.active_run_count_for_repo("a/b").unwrap(), 0);
        assert!(store.stale_active_runs(1000).unwrap().is_empty());
        let parked_runs = store.list_ci_wait_runs().unwrap();
        assert_eq!(parked_runs.len(), 1);
        assert_eq!(parked_runs[0].id, parked);
        assert!(store.active_run("a/b", 1).unwrap().is_some());
    }

    #[test]
    fn run_insert_and_field_updates_follow_contract() {
        let (_tmp, _ctx, store) = open_store();
        let id = insert_test_run(&store, "owner/name", 12, 500, 100);
        let run = store.get_run(id).unwrap().unwrap();
        assert_eq!(run.id, id);
        assert_eq!(run.repo, "owner/name");
        assert_eq!(run.issue, 12);
        assert_eq!(run.phase, PHASE_CLAIM);
        assert_eq!(run.branch, "lumen/issue-12-work");
        assert_eq!(run.session_id, None);
        assert_eq!(run.base_sha, None);
        assert_eq!(run.head_sha, None);
        assert_eq!(run.pr_number, None);
        assert_eq!(run.lease_until, 500);
        assert_eq!(run.started_at, 100);
        assert_eq!(run.updated_at, 100);
        assert_eq!(run.blocked_reason, None);

        store.set_run_phase(id, PHASE_PREPARE).unwrap();
        let run = store.get_run(id).unwrap().unwrap();
        assert_eq!(run.phase, PHASE_PREPARE);
        assert!(run.updated_at > 100);
        assert!(matches!(
            store.set_run_phase(id, "bogus"),
            Err(LumenError::Usage(_))
        ));

        store.set_run_lease(id, 900).unwrap();
        let run = store.get_run(id).unwrap().unwrap();
        assert_eq!(run.lease_until, 900);
        assert!(matches!(
            store.set_run_lease(id, -1),
            Err(LumenError::Usage(_))
        ));

        store.set_run_session_id(id, "session-123").unwrap();
        store.set_run_base_sha(id, "base123").unwrap();
        store.set_run_head_sha(id, "head456").unwrap();
        store.set_run_pr_number(id, 77).unwrap();
        let run = store.get_run(id).unwrap().unwrap();
        assert_eq!(run.session_id.as_deref(), Some("session-123"));
        assert_eq!(run.base_sha.as_deref(), Some("base123"));
        assert_eq!(run.head_sha.as_deref(), Some("head456"));
        assert_eq!(run.pr_number, Some(77));

        assert!(matches!(
            store.set_run_session_id(id, " "),
            Err(LumenError::Usage(_))
        ));
        assert!(matches!(
            store.set_run_base_sha(id, ""),
            Err(LumenError::Usage(_))
        ));
        assert!(matches!(
            store.set_run_head_sha(id, " "),
            Err(LumenError::Usage(_))
        ));
        assert!(matches!(
            store.set_run_pr_number(id, 0),
            Err(LumenError::Usage(_))
        ));
        assert!(matches!(
            store.set_run_pr_number(9999, 1),
            Err(LumenError::NotFound(_))
        ));

        store.set_run_phase(id, PHASE_MERGE).unwrap();
        let before_expire = now_unix();
        store.expire_run_lease(id).unwrap();
        let after_expire = now_unix();
        let run = store.get_run(id).unwrap().unwrap();
        assert!(run.lease_until >= before_expire);
        assert!(run.lease_until <= after_expire);
        assert_eq!(run.updated_at, run.lease_until);

        store.finish_run(id).unwrap();
        let run = store.get_run(id).unwrap().unwrap();
        assert_eq!(run.phase, PHASE_DONE);
        assert_eq!(run.lease_until, 0);
        assert!(run.updated_at > 100);
        assert!(matches!(
            store.expire_run_lease(id),
            Err(LumenError::NotFound(_))
        ));
        assert!(matches!(
            store.finish_run(9999),
            Err(LumenError::NotFound(_))
        ));

        let blocked_id = insert_test_run(&store, "owner/name", 13, 500, 100);
        assert!(matches!(
            store.block_run(blocked_id, " "),
            Err(LumenError::Usage(_))
        ));
        store
            .block_run(blocked_id, "missing acceptance criteria")
            .unwrap();
        let blocked = store.get_run(blocked_id).unwrap().unwrap();
        assert_eq!(blocked.phase, PHASE_BLOCKED);
        assert_eq!(
            blocked.blocked_reason.as_deref(),
            Some("missing acceptance criteria")
        );
        assert_eq!(blocked.lease_until, 0);
        assert!(matches!(
            store.block_run(9999, "reason"),
            Err(LumenError::NotFound(_))
        ));
        assert!(matches!(
            store.expire_run_lease(blocked_id),
            Err(LumenError::NotFound(_))
        ));
    }

    #[test]
    fn run_insert_rejects_invalid_input() {
        let (_tmp, _ctx, store) = open_store();
        assert!(matches!(
            store.insert_run("bad", 1, "lumen/issue-1-x", 10, 1),
            Err(LumenError::Usage(_))
        ));
        assert!(matches!(
            store.insert_run("owner/name", 0, "lumen/issue-1-x", 10, 1),
            Err(LumenError::Usage(_))
        ));
        assert!(matches!(
            store.insert_run("owner/name", 1, "  ", 10, 1),
            Err(LumenError::Usage(_))
        ));
        assert!(matches!(
            store.insert_run("owner/name", 1, "lumen/issue-1-x", -1, 1),
            Err(LumenError::Usage(_))
        ));
        assert!(matches!(
            store.insert_run("owner/name", 1, "lumen/issue-1-x", 10, -1),
            Err(LumenError::Usage(_))
        ));
    }

    #[test]
    fn delete_run_removes_only_claim_rows() {
        let (_tmp, _ctx, store) = open_store();
        let id = insert_test_run(&store, "owner/name", 20, 500, 100);
        store.delete_run(id).unwrap();
        assert!(store.get_run(id).unwrap().is_none());
        assert!(matches!(store.delete_run(id), Err(LumenError::NotFound(_))));

        let active = insert_test_run(&store, "owner/name", 21, 500, 100);
        store.set_run_phase(active, PHASE_PREPARE).unwrap();
        assert!(matches!(
            store.delete_run(active),
            Err(LumenError::NotFound(_))
        ));
        assert!(store.get_run(active).unwrap().is_some());
    }

    #[test]
    fn immediate_transaction_commits_rolls_back_and_takes_write_lock() {
        let (_tmp, ctx, store) = open_store();
        let id = store
            .immediate_transaction(|tx_store| {
                assert_eq!(tx_store.active_run_count()?, 0);
                tx_store.insert_run("a/b", 5, "lumen/issue-5-x", 500, 100)
            })
            .unwrap();
        assert!(store.get_run(id).unwrap().is_some());

        let err = store
            .immediate_transaction::<()>(|tx_store| {
                tx_store.insert_run("a/b", 6, "lumen/issue-6-x", 500, 100)?;
                Err(LumenError::Usage("rollback".to_string()))
            })
            .unwrap_err();
        assert!(matches!(err, LumenError::Usage(_)));
        assert!(store.active_run("a/b", 6).unwrap().is_none());

        let other = Connection::open(ctx.db_path()).unwrap();
        other.busy_timeout(Duration::from_millis(0)).unwrap();
        store
            .immediate_transaction(|tx_store| {
                let blocked = other.execute(
                    "INSERT INTO settings (key, value) VALUES (?1, ?2)",
                    params![SETTING_GLOBAL_MAX_CONCURRENT, "9"],
                );
                assert!(blocked.is_err(), "a second writer must be locked out");
                tx_store.set_setting(SETTING_GLOBAL_MAX_CONCURRENT, "2")
            })
            .unwrap();
        assert_eq!(store.get_setting(SETTING_GLOBAL_MAX_CONCURRENT).unwrap(), 2);
    }
}

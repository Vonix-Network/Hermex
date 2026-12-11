use crate::error::AppError;
use crate::home::ProfileHome;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    pub id: String,
    pub profile: String,
    pub model: String,
    pub title: Option<String>,
    pub started_at: i64,
    pub message_count: i64,
}

pub struct SessionStore {
    connection: Connection,
}

impl SessionStore {
    pub fn open(home: &ProfileHome) -> Result<Self, AppError> {
        home.ensure()?;
        let state_path = home.state_path();
        let connection = Connection::open(&state_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&state_path, std::fs::Permissions::from_mode(0o600))?;
        }
        connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS sessions (
               id TEXT PRIMARY KEY,
               profile TEXT NOT NULL,
               model TEXT NOT NULL,
               title TEXT,
               started_at INTEGER NOT NULL,
               ended_at INTEGER
             );
             CREATE TABLE IF NOT EXISTS messages (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
               role TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
               content TEXT NOT NULL,
               created_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id, id);
             CREATE INDEX IF NOT EXISTS idx_sessions_started ON sessions(started_at DESC);",
        )?;
        Ok(Self { connection })
    }

    pub fn create_session(
        &self,
        profile: &str,
        model: &str,
        title: Option<&str>,
    ) -> Result<String, AppError> {
        let now = now_seconds();
        let id = format!(
            "local-{now}-{}-{}",
            std::process::id(),
            SESSION_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        self.connection.execute(
            "INSERT INTO sessions (id, profile, model, title, started_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, profile, model, title, now],
        )?;
        Ok(id)
    }

    pub fn append_message(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
    ) -> Result<(), AppError> {
        if !matches!(role, "user" | "assistant") {
            return Err(AppError::Persistence(
                rusqlite::Error::InvalidParameterName(role.into()),
            ));
        }
        self.connection.execute(
            "INSERT INTO messages (session_id, role, content, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![session_id, role, content, now_seconds()],
        )?;
        Ok(())
    }

    pub fn list(&self, limit: u32) -> Result<Vec<SessionSummary>, AppError> {
        let mut statement = self.connection.prepare(
            "SELECT s.id, s.profile, s.model, s.title, s.started_at, COUNT(m.id)
             FROM sessions s LEFT JOIN messages m ON m.session_id = s.id
             GROUP BY s.id ORDER BY s.started_at DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![limit], |row| {
            Ok(SessionSummary {
                id: row.get(0)?,
                profile: row.get(1)?,
                model: row.get(2)?,
                title: row.get(3)?,
                started_at: row.get(4)?,
                message_count: row.get(5)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(AppError::from)
    }
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

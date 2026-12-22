use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use rusqlite::Connection;
use tauri::{AppHandle, Manager};

use crate::terminal::TerminalSessions;

pub struct AppState {
    pub db: Mutex<Connection>,
    pub data_dir: PathBuf,
    pub terminals: TerminalSessions,
}

impl AppState {
    pub fn initialize(app: &AppHandle) -> Result<Self, String> {
        let data_dir = app
            .path()
            .app_data_dir()
            .map_err(|error| format!("Could not resolve Relay data directory: {error}"))?;
        fs::create_dir_all(&data_dir)
            .map_err(|error| format!("Could not create Relay data directory: {error}"))?;

        let db_path = data_dir.join("relay.sqlite3");
        let connection = Connection::open(&db_path)
            .map_err(|error| format!("Could not open Relay database: {error}"))?;
        connection
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 CREATE TABLE IF NOT EXISTS projects (
                    id TEXT PRIMARY KEY NOT NULL,
                    name TEXT NOT NULL,
                    path TEXT NOT NULL UNIQUE,
                    created_at TEXT NOT NULL,
                    last_opened_at TEXT NOT NULL,
                    is_recent INTEGER NOT NULL DEFAULT 1
                 );
                 CREATE TABLE IF NOT EXISTS queue_items (
                    id TEXT PRIMARY KEY NOT NULL,
                    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                    title TEXT NOT NULL,
                    prompt TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    provider TEXT NOT NULL,
                    mode TEXT NOT NULL,
                    status TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    approved_at TEXT,
                    position INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE IF NOT EXISTS review_batches (
                    id TEXT PRIMARY KEY NOT NULL,
                    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                    implementation_item_id TEXT NOT NULL UNIQUE REFERENCES queue_items(id) ON DELETE CASCADE,
                    diff_snapshot TEXT,
                    created_at TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS review_batch_items (
                    batch_id TEXT NOT NULL REFERENCES review_batches(id) ON DELETE CASCADE,
                    queue_item_id TEXT NOT NULL UNIQUE REFERENCES queue_items(id) ON DELETE CASCADE,
                    review_position INTEGER NOT NULL,
                    PRIMARY KEY(batch_id, queue_item_id)
                 );
                 CREATE TABLE IF NOT EXISTS queue_retry_links (
                    previous_item_id TEXT PRIMARY KEY NOT NULL REFERENCES queue_items(id) ON DELETE CASCADE,
                    retry_item_id TEXT NOT NULL UNIQUE REFERENCES queue_items(id) ON DELETE CASCADE,
                    created_at TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS chat_messages (
                    id TEXT PRIMARY KEY NOT NULL,
                    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                    provider TEXT NOT NULL,
                    role TEXT NOT NULL CHECK(role IN ('user', 'assistant')),
                    source_item_id TEXT NOT NULL,
                    content TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    UNIQUE(source_item_id, role)
                 );
                 CREATE INDEX IF NOT EXISTS chat_messages_project_provider
                    ON chat_messages(project_id, provider, created_at);
                 CREATE INDEX IF NOT EXISTS queue_items_project_created
                    ON queue_items(project_id, created_at);
                 CREATE TABLE IF NOT EXISTS figcraft_roots (
                    project_id TEXT PRIMARY KEY NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                    read_root TEXT NOT NULL,
                    write_root TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS app_settings (
                    key TEXT PRIMARY KEY NOT NULL,
                    value TEXT NOT NULL
                 );",
            )
            .map_err(|error| format!("Could not initialize Relay database: {error}"))?;

        let has_position = {
            let mut statement = connection
                .prepare("PRAGMA table_info(queue_items)")
                .map_err(|error| format!("Could not inspect Relay database: {error}"))?;
            let names = statement
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(|error| format!("Could not inspect Relay database: {error}"))?;
            let mut found = false;
            for name in names {
                if name.map_err(|error| format!("Could not inspect Relay database: {error}"))? == "position" {
                    found = true;
                }
            }
            found
        };
        if !has_position {
            connection
                .execute("ALTER TABLE queue_items ADD COLUMN position INTEGER NOT NULL DEFAULT 0", [])
                .map_err(|error| format!("Could not update Relay database: {error}"))?;
        }
        let has_is_recent = {
            let mut statement = connection
                .prepare("PRAGMA table_info(projects)")
                .map_err(|error| format!("Could not inspect Relay database: {error}"))?;
            let names = statement
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(|error| format!("Could not inspect Relay database: {error}"))?;
            let mut found = false;
            for name in names {
                if name.map_err(|error| format!("Could not inspect Relay database: {error}"))? == "is_recent" {
                    found = true;
                }
            }
            found
        };
        if !has_is_recent {
            connection
                .execute("ALTER TABLE projects ADD COLUMN is_recent INTEGER NOT NULL DEFAULT 1", [])
                .map_err(|error| format!("Could not update Relay database: {error}"))?;
        }

        connection
            .execute(
                "UPDATE queue_items SET kind = 'design' WHERE kind = 'custom' AND title LIKE 'Design ·%'",
                [],
            )
            .map_err(|error| format!("Could not migrate FigCraft Design tasks: {error}"))?;

        recover_interrupted_runs(&connection)?;

        Ok(Self {
            db: Mutex::new(connection),
            data_dir,
            terminals: TerminalSessions::default(),
        })
    }

    pub fn lock_db(&self) -> Result<std::sync::MutexGuard<'_, Connection>, String> {
        self.db
            .lock()
            .map_err(|_| "Relay database lock is unavailable".to_string())
    }
}

/// No provider process survives a restart, so a task still marked "running"
/// was interrupted. "blocked" lets the user retry, edit, or remove it.
fn recover_interrupted_runs(connection: &Connection) -> Result<(), String> {
    connection
        .execute(
            "UPDATE queue_items SET status = 'blocked', approved_at = NULL, updated_at = ?1 WHERE status = 'running'",
            [chrono::Utc::now().to_rfc3339()],
        )
        .map(|_| ())
        .map_err(|error| format!("Could not recover interrupted tasks: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_runs_become_blocked() {
        let db = Connection::open_in_memory().expect("db");
        db.execute_batch(
            "CREATE TABLE queue_items (id TEXT, status TEXT, approved_at TEXT, updated_at TEXT);
             INSERT INTO queue_items VALUES ('a', 'running', 'x', 'x'), ('b', 'queued', NULL, 'x');",
        )
        .expect("seed");
        recover_interrupted_runs(&db).expect("recover");
        let status = |id: &str| -> String {
            db.query_row("SELECT status FROM queue_items WHERE id = ?1", [id], |row| row.get(0))
                .expect("status")
        };
        assert_eq!(status("a"), "blocked");
        assert_eq!(status("b"), "queued");
    }
}

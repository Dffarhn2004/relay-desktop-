use chrono::Utc;
use rusqlite::{params, OptionalExtension, Row};
use tauri::State;
use uuid::Uuid;
use std::path::{Path, PathBuf};

use crate::models::{MemoryBundle, QueueItem};
use crate::memory::load_memory_for_agent;
use crate::projects::project_for_memory;
use crate::security::verify_registered_root;
use crate::state::AppState;

const TASK_KINDS: &[&str] = &[
    "implementation",
    "code_review",
    "ui_review",
    "security_review",
    "design",
    "custom",
];
const PROVIDERS: &[&str] = &["codex", "claude", "cursor"];
const MODES: &[&str] = &["ask", "plan", "agent"];
const REVIEW_KINDS: &[&str] = &["code_review", "ui_review", "security_review"];

fn queue_pause_key(project_id: &str) -> String {
    format!("queue_paused:{project_id}")
}

fn project_queue_is_paused(state: &AppState, project_id: &str) -> Result<bool, String> {
    let key = queue_pause_key(project_id);
    state
        .lock_db()?
        .query_row("SELECT value FROM app_settings WHERE key = ?1", [&key], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .map(|value| value.as_deref() == Some("true"))
        .map_err(|error| format!("Could not read queue pause state: {error}"))
}

/// Backend-validated context for starting a provider session. This is kept
/// internal to Rust so a renderer cannot invent a project path or bypass the
/// queue's explicit Agent approval state.
pub(crate) struct AgentRunContext {
    pub item: QueueItem,
    pub project_path: PathBuf,
    pub memory: MemoryBundle,
    pub read_only: bool,
}

fn now() -> String {
    Utc::now().to_rfc3339()
}

fn queue_item_from_row(row: &Row<'_>) -> rusqlite::Result<QueueItem> {
    let mode: String = row.get(6)?;
    let kind: String = row.get(4)?;
    let requires_approval = mode == "agent" && !REVIEW_KINDS.contains(&kind.as_str());
    Ok(QueueItem {
        id: row.get(0)?,
        project_id: row.get(1)?,
        title: row.get(2)?,
        prompt: row.get(3)?,
        kind,
        provider: row.get(5)?,
        mode,
        status: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
        approved_at: row.get(10)?,
        requires_approval,
        position: row.get(11)?,
    })
}

fn queue_item_by_id(state: &AppState, item_id: &str) -> Result<QueueItem, String> {
    let db = state.lock_db()?;
    db.query_row(
        "SELECT id, project_id, title, prompt, kind, provider, mode, status, created_at, updated_at, approved_at, position FROM queue_items WHERE id = ?1",
        [item_id],
        queue_item_from_row,
    )
    .optional()
    .map_err(|error| format!("Could not read queue item: {error}"))?
    .ok_or_else(|| "Queue item was not found".to_string())
}

/// Validate and claim one queue item for the ACP worker. Ask/Plan and review
/// tasks can start from queued/ready. A write-capable Agent task must carry the
/// persisted approval timestamp and approved status. The conditional update
/// makes duplicate starts fail even if two invoke requests race.
pub(crate) fn claim_agent_run(
    state: &AppState,
    item_id: &str,
) -> Result<AgentRunContext, String> {
    let item = queue_item_by_id(state, item_id)?;
    if project_queue_is_paused(state, &item.project_id)? {
        return Err("Resume this project's queue before starting another task".into());
    }
    let project = project_for_memory(state, &item.project_id)?;
    let project_path = verify_registered_root(Path::new(&project.path))?;
    let read_only = validate_run_permission(&item)?;

    // Resolve and read memory before changing queue status, so an invalid
    // memory path cannot leave an item stuck in `running`.
    let memory = load_memory_for_agent(state, &item.project_id)?;
    let timestamp = now();
    let db = state.lock_db()?;
    let changed = if read_only {
        db.execute(
            "UPDATE queue_items SET status = 'running', updated_at = ?1 WHERE id = ?2 AND status IN ('queued', 'ready')",
            params![timestamp, item_id],
        )
    } else {
        db.execute(
            "UPDATE queue_items SET status = 'running', updated_at = ?1 WHERE id = ?2 AND status = 'approved' AND approved_at IS NOT NULL",
            params![timestamp, item_id],
        )
    }
    .map_err(|error| format!("Could not start provider run: {error}"))?;
    if changed != 1 {
        return Err("This queue item changed before the provider run could start".into());
    }

    let mut item = item;
    item.status = "running".into();
    item.updated_at = timestamp;
    Ok(AgentRunContext {
        item,
        project_path,
        memory,
        read_only,
    })
}

fn validate_run_permission(item: &QueueItem) -> Result<bool, String> {
    let read_only = item.mode != "agent" || REVIEW_KINDS.contains(&item.kind.as_str());
    if read_only && !matches!(item.status.as_str(), "queued" | "ready") {
        return Err("Ask, Plan, and review tasks must be queued or ready before they can run".into());
    }
    if !read_only && (item.status != "approved" || item.approved_at.is_none()) {
        return Err("Approve this Agent task before it can run".into());
    }
    Ok(read_only)
}

/// Complete or block an active provider run. The renderer has no command that
/// can invoke this transition; only the Rust worker should call it.
pub(crate) fn finish_agent_run(
    state: &AppState,
    item_id: &str,
    status: &str,
) -> Result<(), String> {
    if !matches!(status, "done" | "blocked" | "cancelled") {
        return Err("Provider runs can finish only as done, blocked, or cancelled".into());
    }
    let changed = state.lock_db()?.execute(
        "UPDATE queue_items SET status = ?1, updated_at = ?2, approved_at = NULL WHERE id = ?3 AND status = 'running'",
        params![status, now(), item_id],
    ).map_err(|error| format!("Could not finish provider run: {error}"))?;
    if changed != 1 {
        return Err("This queue item is no longer running".into());
    }
    Ok(())
}

#[tauri::command]
pub fn list_queue(project_id: String, state: State<'_, AppState>) -> Result<Vec<QueueItem>, String> {
    // Confirm the project ID before reading tasks to avoid exposing another project's queue.
    project_for_memory(&state, &project_id)?;
    let db = state.lock_db()?;
    let mut statement = db
        .prepare("SELECT id, project_id, title, prompt, kind, provider, mode, status, created_at, updated_at, approved_at, position FROM queue_items WHERE project_id = ?1 ORDER BY position ASC, created_at ASC")
        .map_err(|error| format!("Could not read prompt queue: {error}"))?;
    let rows = statement
        .query_map([project_id], queue_item_from_row)
        .map_err(|error| format!("Could not read prompt queue: {error}"))?;
    let mut items = Vec::new();
    for row in rows {
        items.push(row.map_err(|error| format!("Could not read queue item: {error}"))?);
    }
    Ok(items)
}

#[tauri::command]
pub fn get_queue_paused(project_id: String, state: State<'_, AppState>) -> Result<bool, String> {
    project_for_memory(&state, &project_id)?;
    project_queue_is_paused(&state, &project_id)
}

#[tauri::command]
pub fn enqueue_prompt(
    project_id: String,
    title: String,
    prompt: String,
    kind: String,
    provider: String,
    mode: String,
    state: State<'_, AppState>,
) -> Result<QueueItem, String> {
    project_for_memory(&state, &project_id)?;
    let title = title.trim();
    let prompt = prompt.trim();
    if title.is_empty() || title.len() > 180 {
        return Err("Prompt titles must contain 1 to 180 characters".into());
    }
    if prompt.is_empty() || prompt.len() > 16_000 {
        return Err("Prompt text must contain 1 to 16,000 characters".into());
    }
    if !TASK_KINDS.contains(&kind.as_str()) {
        return Err("Choose a supported queue task type".into());
    }
    if !PROVIDERS.contains(&provider.as_str()) {
        return Err("Choose a supported agent provider".into());
    }
    if !MODES.contains(&mode.as_str()) {
        return Err("Choose Ask, Plan, or Agent mode".into());
    }

    // Review prompts are always read-only, even if a renderer is manipulated.
    let mode = if REVIEW_KINDS.contains(&kind.as_str()) {
        "ask".to_string()
    } else {
        mode
    };
    let timestamp = now();
    let requires_approval = mode == "agent" && !REVIEW_KINDS.contains(&kind.as_str());
    let mut item = QueueItem {
        id: Uuid::new_v4().to_string(),
        project_id,
        title: title.to_string(),
        prompt: prompt.to_string(),
        kind,
        provider,
        mode: mode.clone(),
        status: "queued".into(),
        created_at: timestamp.clone(),
        updated_at: timestamp,
        approved_at: None,
        requires_approval,
        position: 0,
    };
    let db = state.lock_db()?;
    let pause_key = queue_pause_key(&item.project_id);
    let paused = db
        .query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            [&pause_key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("Could not read queue pause state: {error}"))?
        .as_deref()
        == Some("true");
    if paused {
        item.status = "paused".into();
    }
    let position: i64 = db
        .query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM queue_items WHERE project_id = ?1",
            [&item.project_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("Could not determine queue position: {error}"))?;
    db.execute(
        "INSERT INTO queue_items(id, project_id, title, prompt, kind, provider, mode, status, created_at, updated_at, approved_at, position) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, ?11)",
        params![
            item.id,
            item.project_id,
            item.title,
            item.prompt,
            item.kind,
            item.provider,
            item.mode,
            item.status,
            item.created_at,
            item.updated_at,
            position
        ],
    )
    .map_err(|error| format!("Could not add prompt to the queue: {error}"))?;
    item.position = position;
    Ok(item)
}

/// Prepare a queued task for a future provider adapter. This does not launch a
/// process. A write-capable Agent task must receive a separate explicit approval.
#[tauri::command]
pub fn prepare_agent_run(item_id: String, state: State<'_, AppState>) -> Result<QueueItem, String> {
    let mut item = queue_item_by_id(&state, &item_id)?;
    if project_queue_is_paused(&state, &item.project_id)? {
        return Err("Resume this project's queue before preparing a task".into());
    }
    let next_status = if item.requires_approval {
        "awaiting_approval"
    } else {
        "ready"
    };
    if !matches!(item.status.as_str(), "queued" | "blocked") {
        return Err("This queue item is not ready to be prepared".into());
    }
    let updated_at = now();
    let db = state.lock_db()?;
    db.execute(
        "UPDATE queue_items SET status = ?1, updated_at = ?2 WHERE id = ?3",
        params![next_status, updated_at, item_id],
    )
    .map_err(|error| format!("Could not prepare queue item: {error}"))?;
    item.status = next_status.into();
    item.updated_at = updated_at;
    item.approved_at = None;
    Ok(item)
}

#[tauri::command]
pub fn approve_agent_run(
    item_id: String,
    approved: bool,
    state: State<'_, AppState>,
) -> Result<QueueItem, String> {
    let mut item = queue_item_by_id(&state, &item_id)?;
    if !item.requires_approval {
        return Err("This item is read-only and does not use the write approval gate".into());
    }
    if item.status != "awaiting_approval" {
        return Err("This task is not waiting for approval".into());
    }
    let updated_at = now();
    let status = if approved { "approved" } else { "cancelled" };
    let approved_at = if approved { Some(updated_at.clone()) } else { None };
    let db = state.lock_db()?;
    db.execute(
        "UPDATE queue_items SET status = ?1, updated_at = ?2, approved_at = ?3 WHERE id = ?4",
        params![status, updated_at, approved_at, item_id],
    )
    .map_err(|error| format!("Could not record task approval: {error}"))?;
    item.status = status.into();
    item.updated_at = updated_at;
    item.approved_at = approved_at;
    Ok(item)
}

/// UI transitions are limited to cancellation and retry. `running`, `done`, and
/// `approved` are reserved for the future backend worker so the renderer cannot
/// claim work ran or bypass the approval command.
#[tauri::command]
pub fn update_queue_item(
    item_id: String,
    status: String,
    state: State<'_, AppState>,
) -> Result<QueueItem, String> {
    if !matches!(status.as_str(), "cancelled" | "queued") {
        return Err("The requested queue status can only be changed by Relay's worker".into());
    }
    let mut item = queue_item_by_id(&state, &item_id)?;
    let allowed = match status.as_str() {
        "cancelled" => matches!(item.status.as_str(), "queued" | "ready" | "awaiting_approval" | "blocked" | "paused" | "approved"),
        "queued" => matches!(item.status.as_str(), "blocked" | "ready" | "paused"),
        _ => false,
    };
    if !allowed {
        return Err("That queue transition is not allowed".into());
    }
    let updated_at = now();
    let db = state.lock_db()?;
    db.execute(
        "UPDATE queue_items SET status = ?1, updated_at = ?2, approved_at = CASE WHEN ?1 = 'queued' THEN NULL WHEN ?1 = 'cancelled' THEN NULL ELSE approved_at END WHERE id = ?3",
        params![status, updated_at, item_id],
    )
    .map_err(|error| format!("Could not update queue item: {error}"))?;
    item.status = status;
    item.updated_at = updated_at;
    if item.status == "queued" {
        item.approved_at = None;
    }
    Ok(item)
}

#[tauri::command]
pub fn delete_queue_item(item_id: String, state: State<'_, AppState>) -> Result<(), String> {
    let item = queue_item_by_id(&state, &item_id)?;
    if matches!(item.status.as_str(), "running") {
        return Err("A running queue item cannot be removed".into());
    }
    let db = state.lock_db()?;
    db.execute("DELETE FROM queue_items WHERE id = ?1", [item_id])
        .map_err(|error| format!("Could not delete queue item: {error}"))?;
    Ok(())
}

#[tauri::command]
pub fn edit_queue_item(
    item_id: String,
    title: String,
    prompt: String,
    state: State<'_, AppState>,
) -> Result<QueueItem, String> {
    let title = title.trim();
    let prompt = prompt.trim();
    if title.is_empty() || title.len() > 180 || prompt.is_empty() || prompt.len() > 16_000 {
        return Err("Prompt title and text must be within the queue limits".into());
    }
    let mut item = queue_item_by_id(&state, &item_id)?;
    if !matches!(item.status.as_str(), "queued" | "paused" | "blocked") {
        return Err("Only queued, paused, or blocked prompts can be edited".into());
    }
    let updated_at = now();
    let db = state.lock_db()?;
    db.execute(
        "UPDATE queue_items SET title = ?1, prompt = ?2, updated_at = ?3 WHERE id = ?4",
        params![title, prompt, updated_at, item_id],
    )
    .map_err(|error| format!("Could not edit queue item: {error}"))?;
    item.title = title.to_string();
    item.prompt = prompt.to_string();
    item.updated_at = updated_at;
    Ok(item)
}

#[tauri::command]
pub fn reorder_queue_item(
    item_id: String,
    position: i64,
    state: State<'_, AppState>,
) -> Result<QueueItem, String> {
    let mut item = queue_item_by_id(&state, &item_id)?;
    if !matches!(item.status.as_str(), "queued" | "paused" | "blocked") {
        return Err("Only queued, paused, or blocked prompts can be reordered".into());
    }
    let mut db = state.lock_db()?;
    let tx = db
        .transaction()
        .map_err(|error| format!("Could not reorder prompt queue: {error}"))?;
    let max_position: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(position), 0) FROM queue_items WHERE project_id = ?1",
            [&item.project_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("Could not reorder prompt queue: {error}"))?;
    let new_position = position.clamp(0, max_position);
    if new_position < item.position {
        tx.execute(
            "UPDATE queue_items SET position = position + 1 WHERE project_id = ?1 AND position >= ?2 AND position < ?3",
            params![item.project_id, new_position, item.position],
        )
        .map_err(|error| format!("Could not reorder prompt queue: {error}"))?;
    } else if new_position > item.position {
        tx.execute(
            "UPDATE queue_items SET position = position - 1 WHERE project_id = ?1 AND position > ?2 AND position <= ?3",
            params![item.project_id, item.position, new_position],
        )
        .map_err(|error| format!("Could not reorder prompt queue: {error}"))?;
    }
    let updated_at = now();
    tx.execute(
        "UPDATE queue_items SET position = ?1, updated_at = ?2 WHERE id = ?3",
        params![new_position, updated_at, item_id],
    )
    .map_err(|error| format!("Could not reorder prompt queue: {error}"))?;
    tx.commit()
        .map_err(|error| format!("Could not save prompt order: {error}"))?;
    item.position = new_position;
    item.updated_at = updated_at;
    Ok(item)
}

#[tauri::command]
pub fn set_queue_paused(
    project_id: String,
    paused: bool,
    state: State<'_, AppState>,
) -> Result<Vec<QueueItem>, String> {
    project_for_memory(&state, &project_id)?;
    let updated_at = now();
    let mut db = state.lock_db()?;
    let tx = db
        .transaction()
        .map_err(|error| format!("Could not update queue pause state: {error}"))?;
    let pause_key = queue_pause_key(&project_id);
    tx.execute(
        "INSERT INTO app_settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![pause_key, if paused { "true" } else { "false" }],
    )
    .map_err(|error| format!("Could not save queue pause state: {error}"))?;
    if paused {
        tx.execute(
            "UPDATE queue_items SET status = 'paused', approved_at = NULL, updated_at = ?1 WHERE project_id = ?2 AND status IN ('queued', 'ready', 'awaiting_approval', 'approved')",
            params![updated_at, project_id],
        )
    } else {
        tx.execute(
            "UPDATE queue_items SET status = 'queued', approved_at = NULL, updated_at = ?1 WHERE project_id = ?2 AND status = 'paused'",
            params![updated_at, project_id],
        )
    }
    .map_err(|error| format!("Could not update queue pause state: {error}"))?;
    tx.commit()
        .map_err(|error| format!("Could not commit queue pause state: {error}"))?;
    drop(db);
    list_queue(project_id, state)
}

#[tauri::command]
pub fn retry_queue_item(item_id: String, state: State<'_, AppState>) -> Result<QueueItem, String> {
    let previous = queue_item_by_id(&state, &item_id)?;
    if !matches!(previous.status.as_str(), "blocked" | "done" | "cancelled" | "approved") {
        return Err("Only blocked or finished prompts can be retried".into());
    }
    let timestamp = now();
    let mut retry = QueueItem {
        id: Uuid::new_v4().to_string(),
        project_id: previous.project_id,
        title: previous.title,
        prompt: previous.prompt,
        kind: previous.kind,
        provider: previous.provider,
        mode: previous.mode,
        status: "queued".into(),
        created_at: timestamp.clone(),
        updated_at: timestamp,
        approved_at: None,
        requires_approval: previous.requires_approval,
        position: 0,
    };
    let db = state.lock_db()?;
    let pause_key = queue_pause_key(&retry.project_id);
    let paused = db
        .query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            [&pause_key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("Could not read queue pause state: {error}"))?
        .as_deref()
        == Some("true");
    if paused {
        retry.status = "paused".into();
    }
    retry.position = db
        .query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM queue_items WHERE project_id = ?1",
            [&retry.project_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("Could not determine retry position: {error}"))?;
    db.execute(
        "INSERT INTO queue_items(id, project_id, title, prompt, kind, provider, mode, status, created_at, updated_at, approved_at, position) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, ?11)",
        params![
            retry.id,
            retry.project_id,
            retry.title,
            retry.prompt,
            retry.kind,
            retry.provider,
            retry.mode,
            retry.status,
            retry.created_at,
            retry.updated_at,
            retry.position
        ],
    )
    .map_err(|error| format!("Could not retry queue item: {error}"))?;
    Ok(retry)
}


#[cfg(test)]
mod tests {
    use super::*;

    fn item(mode: &str, status: &str, approved_at: Option<&str>) -> QueueItem {
        QueueItem {
            id: "test-item".into(),
            project_id: "test-project".into(),
            title: "Test task".into(),
            prompt: "Test prompt".into(),
            kind: "implementation".into(),
            provider: "codex".into(),
            mode: mode.into(),
            status: status.into(),
            created_at: "2026-12-20T00:00:00Z".into(),
            updated_at: "2026-12-20T00:00:00Z".into(),
            approved_at: approved_at.map(str::to_string),
            requires_approval: mode == "agent",
            position: 0,
        }
    }

    #[test]
    fn agent_writes_require_persisted_approval() {
        assert!(validate_run_permission(&item("agent", "queued", None)).is_err());
        assert!(validate_run_permission(&item("agent", "approved", None)).is_err());
        assert_eq!(
            validate_run_permission(&item("agent", "approved", Some("2026-12-20T00:00:00Z"))),
            Ok(false)
        );
    }

    #[test]
    fn ask_and_plan_runs_remain_read_only() {
        assert_eq!(validate_run_permission(&item("ask", "queued", None)), Ok(true));
        assert_eq!(validate_run_permission(&item("plan", "ready", None)), Ok(true));
    }
}

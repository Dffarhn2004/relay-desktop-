use chrono::Utc;
use rusqlite::{params, OptionalExtension, Row};
use serde::Deserialize;
use tauri::State;
use uuid::Uuid;
use std::path::{Path, PathBuf};

use crate::models::{MemoryBundle, QueueItem};
use crate::conversations::insert_user_message;
use crate::memory::load_memory_for_agent;
use crate::projects::{git_diff_for_agent, project_for_memory};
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewPromptInput {
    pub kind: String,
    pub title: String,
    pub prompt: String,
}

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

fn validate_batch_review_order(
    has_diff_snapshot: bool,
    unfinished_previous_reviews: i64,
) -> Result<(), String> {
    if !has_diff_snapshot {
        return Err("This review is waiting for its implementation task to finish and capture a diff".into());
    }
    if unfinished_previous_reviews > 0 {
        return Err("Generated reviews must finish in Code, UI/UX, then Security order".into());
    }
    Ok(())
}

fn validate_batch_review_can_start(
    db: &rusqlite::Connection,
    item_id: &str,
) -> Result<(), String> {
    let readiness = db
        .query_row(
            "SELECT rb.diff_snapshot IS NOT NULL, (SELECT COUNT(*) FROM review_batch_items prior JOIN queue_items previous_item ON previous_item.id = prior.queue_item_id WHERE prior.batch_id = rbi.batch_id AND prior.review_position < rbi.review_position AND previous_item.status != 'done') FROM review_batch_items rbi JOIN review_batches rb ON rb.id = rbi.batch_id WHERE rbi.queue_item_id = ?1",
            [item_id],
            |row| Ok((row.get::<_, bool>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(|error| format!("Could not check review batch order: {error}"))?;
    if let Some((has_diff_snapshot, unfinished_previous_reviews)) = readiness {
        validate_batch_review_order(has_diff_snapshot, unfinished_previous_reviews)?;
    }
    Ok(())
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
        review_batch_member: row.get(12)?,
        linked_review_count: row.get(13)?,
        has_retry: row.get(14)?,
    })
}

fn queue_item_by_id(state: &AppState, item_id: &str) -> Result<QueueItem, String> {
    let db = state.lock_db()?;
    db.query_row(
        "SELECT id, project_id, title, prompt, kind, provider, mode, status, created_at, updated_at, approved_at, position, EXISTS(SELECT 1 FROM review_batches rb WHERE rb.implementation_item_id = queue_items.id) OR EXISTS(SELECT 1 FROM review_batch_items rbi WHERE rbi.queue_item_id = queue_items.id), (SELECT COUNT(*) FROM review_batches rb JOIN review_batch_items rbi ON rbi.batch_id = rb.id WHERE rb.implementation_item_id = queue_items.id), EXISTS(SELECT 1 FROM queue_retry_links retry_link WHERE retry_link.previous_item_id = queue_items.id) FROM queue_items WHERE id = ?1",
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
    let mut db = state.lock_db()?;
    let tx = db
        .transaction()
        .map_err(|error| format!("Could not start provider run: {error}"))?;
    let pause_key = queue_pause_key(&item.project_id);
    let paused = tx
        .query_row("SELECT value FROM app_settings WHERE key = ?1", [&pause_key], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .map_err(|error| format!("Could not read queue pause state: {error}"))?
        .as_deref()
        == Some("true");
    if paused {
        return Err("Resume this project's queue before starting another task".into());
    }
    let already_retried: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_retry_links WHERE previous_item_id = ?1)",
            [item_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("Could not check queue retry state: {error}"))?;
    if already_retried {
        return Err("This task has already been replaced by a retry".into());
    }
    if REVIEW_KINDS.contains(&item.kind.as_str()) {
        validate_batch_review_can_start(&tx, item_id)?;
    }
    let changed = if read_only {
        tx.execute(
            "UPDATE queue_items SET status = 'running', updated_at = ?1 WHERE id = ?2 AND status IN ('queued', 'ready')",
            params![timestamp, item_id],
        )
    } else {
        tx.execute(
            "UPDATE queue_items SET status = 'running', updated_at = ?1 WHERE id = ?2 AND status = 'approved' AND approved_at IS NOT NULL",
            params![timestamp, item_id],
        )
    }
    .map_err(|error| format!("Could not start provider run: {error}"))?;
    if changed != 1 {
        return Err("This queue item changed before the provider run could start".into());
    }
    tx.commit()
        .map_err(|error| format!("Could not claim provider run: {error}"))?;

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
        .prepare("SELECT qi.id, qi.project_id, qi.title, qi.prompt, qi.kind, qi.provider, qi.mode, CASE WHEN qi.status = 'queued' AND EXISTS (SELECT 1 FROM review_batch_items rbi JOIN review_batches rb ON rb.id = rbi.batch_id WHERE rbi.queue_item_id = qi.id AND (rb.diff_snapshot IS NULL OR EXISTS (SELECT 1 FROM review_batch_items prior JOIN queue_items previous_item ON previous_item.id = prior.queue_item_id WHERE prior.batch_id = rbi.batch_id AND prior.review_position < rbi.review_position AND previous_item.status != 'done'))) THEN 'waiting' ELSE qi.status END, qi.created_at, qi.updated_at, qi.approved_at, qi.position, EXISTS(SELECT 1 FROM review_batches rb WHERE rb.implementation_item_id = qi.id) OR EXISTS(SELECT 1 FROM review_batch_items rbi WHERE rbi.queue_item_id = qi.id), (SELECT COUNT(*) FROM review_batches rb JOIN review_batch_items rbi ON rbi.batch_id = rb.id WHERE rb.implementation_item_id = qi.id), EXISTS(SELECT 1 FROM queue_retry_links retry_link WHERE retry_link.previous_item_id = qi.id) FROM queue_items qi WHERE qi.project_id = ?1 ORDER BY qi.position ASC, qi.created_at ASC")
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
        review_batch_member: false,
        linked_review_count: 0,
        has_retry: false,
    };
    let mut db = state.lock_db()?;
    let tx = db
        .transaction()
        .map_err(|error| format!("Could not start queue update: {error}"))?;
    let pause_key = queue_pause_key(&item.project_id);
    let paused = tx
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
    let position: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM queue_items WHERE project_id = ?1",
            [&item.project_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("Could not determine queue position: {error}"))?;
    tx.execute(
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
    insert_user_message(&tx, &item)?;
    tx.commit()
        .map_err(|error| format!("Could not save the queued prompt: {error}"))?;
    item.position = position;
    Ok(item)
}

#[tauri::command]
pub fn enqueue_review_batch(
    project_id: String,
    implementation_title: String,
    implementation_prompt: String,
    provider: String,
    review_prompts: Vec<ReviewPromptInput>,
    state: State<'_, AppState>,
) -> Result<Vec<QueueItem>, String> {
    project_for_memory(&state, &project_id)?;
    if !PROVIDERS.contains(&provider.as_str()) {
        return Err("Choose a supported agent provider".into());
    }
    let implementation_title = implementation_title.trim();
    let implementation_prompt = implementation_prompt.trim();
    if implementation_title.is_empty() || implementation_title.len() > 180 {
        return Err("Prompt titles must contain 1 to 180 characters".into());
    }
    if implementation_prompt.is_empty() || implementation_prompt.len() > 16_000 {
        return Err("Prompt text must contain 1 to 16,000 characters".into());
    }
    let expected_kinds = ["code_review", "ui_review", "security_review"];
    if review_prompts.len() != expected_kinds.len() {
        return Err("A review batch must contain Code, UI/UX, and Security reviews".into());
    }
    for (review, expected_kind) in review_prompts.iter().zip(expected_kinds) {
        if review.kind != expected_kind {
            return Err("Review batch tasks must use the Code, UI/UX, and Security sequence".into());
        }
        if review.title.trim().is_empty() || review.title.trim().len() > 180 {
            return Err("Review titles must contain 1 to 180 characters".into());
        }
        if review.prompt.trim().is_empty() || review.prompt.trim().len() > 16_000 {
            return Err("Review prompts must contain 1 to 16,000 characters".into());
        }
    }

    let timestamp = now();
    let batch_id = Uuid::new_v4().to_string();
    let mut items = Vec::with_capacity(4);
    let mut db = state.lock_db()?;
    let tx = db
        .transaction()
        .map_err(|error| format!("Could not start review batch: {error}"))?;
    let pause_key = queue_pause_key(&project_id);
    let paused = tx
        .query_row("SELECT value FROM app_settings WHERE key = ?1", [&pause_key], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .map_err(|error| format!("Could not read queue pause state: {error}"))?
        .as_deref()
        == Some("true");
    let status = if paused { "paused" } else { "queued" };
    let first_position: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM queue_items WHERE project_id = ?1",
            [&project_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("Could not determine queue position: {error}"))?;

    items.push(QueueItem {
        id: Uuid::new_v4().to_string(),
        project_id: project_id.clone(),
        title: implementation_title.to_string(),
        prompt: implementation_prompt.to_string(),
        kind: "implementation".into(),
        provider: provider.clone(),
        mode: "agent".into(),
        status: status.into(),
        created_at: timestamp.clone(),
        updated_at: timestamp.clone(),
        approved_at: None,
        requires_approval: true,
        position: first_position,
        review_batch_member: true,
        linked_review_count: review_prompts.len() as i64,
        has_retry: false,
    });
    for (offset, review) in review_prompts.iter().enumerate() {
        items.push(QueueItem {
            id: Uuid::new_v4().to_string(),
            project_id: project_id.clone(),
            title: review.title.trim().to_string(),
            prompt: review.prompt.trim().to_string(),
            kind: review.kind.clone(),
            provider: provider.clone(),
            mode: "ask".into(),
            status: status.into(),
            created_at: timestamp.clone(),
            updated_at: timestamp.clone(),
            approved_at: None,
            requires_approval: false,
            position: first_position + offset as i64 + 1,
            review_batch_member: true,
            linked_review_count: 0,
            has_retry: false,
        });
    }
    for item in &items {
        tx.execute(
            "INSERT INTO queue_items(id, project_id, title, prompt, kind, provider, mode, status, created_at, updated_at, approved_at, position) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, ?11)",
            params![item.id, item.project_id, item.title, item.prompt, item.kind, item.provider, item.mode, item.status, item.created_at, item.updated_at, item.position],
        )
        .map_err(|error| format!("Could not add review batch task: {error}"))?;
    }
    tx.execute(
        "INSERT INTO review_batches(id, project_id, implementation_item_id, diff_snapshot, created_at) VALUES (?1, ?2, ?3, NULL, ?4)",
        params![batch_id, project_id, items[0].id, timestamp],
    )
    .map_err(|error| format!("Could not save review batch: {error}"))?;
    for (position, item) in items.iter().skip(1).enumerate() {
        tx.execute(
            "INSERT INTO review_batch_items(batch_id, queue_item_id, review_position) VALUES (?1, ?2, ?3)",
            params![batch_id, item.id, position as i64 + 1],
        )
        .map_err(|error| format!("Could not link review task: {error}"))?;
    }
    tx.commit()
        .map_err(|error| format!("Could not save review batch: {error}"))?;
    if !paused {
        for item in items.iter_mut().skip(1) {
            item.status = "waiting".into();
        }
    }
    Ok(items)
}

#[tauri::command]
pub fn create_review_batch(
    implementation_item_id: String,
    review_item_ids: Vec<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if review_item_ids.len() != 3 {
        return Err("A review batch must contain Code, UI/UX, and Security reviews".into());
    }
    let implementation = queue_item_by_id(&state, &implementation_item_id)?;
    if implementation.kind != "implementation"
        || implementation.mode != "agent"
        || !matches!(implementation.status.as_str(), "queued" | "paused")
    {
        return Err("A review batch needs a queued Agent implementation task".into());
    }
    let expected = ["code_review", "ui_review", "security_review"];
    let mut review_items = Vec::with_capacity(review_item_ids.len());
    for (position, item_id) in review_item_ids.iter().enumerate() {
        let item = queue_item_by_id(&state, item_id)?;
        if item.project_id != implementation.project_id
            || item.kind != expected[position]
            || item.mode != "ask"
            || !matches!(item.status.as_str(), "queued" | "paused")
        {
            return Err("Review batch tasks must match the queued Code, UI/UX, and Security sequence in the same project".into());
        }
        review_items.push(item);
    }
    if review_item_ids.contains(&implementation_item_id) {
        return Err("The implementation task cannot also be a review task".into());
    }

    let batch_id = Uuid::new_v4().to_string();
    let mut db = state.lock_db()?;
    let tx = db
        .transaction()
        .map_err(|error| format!("Could not start review batch: {error}"))?;
    tx.execute(
        "INSERT INTO review_batches(id, project_id, implementation_item_id, diff_snapshot, created_at) VALUES (?1, ?2, ?3, NULL, ?4)",
        params![batch_id, implementation.project_id, implementation_item_id, now()],
    )
    .map_err(|error| format!("Could not create review batch: {error}"))?;
    for (position, item) in review_items.iter().enumerate() {
        tx.execute(
            "INSERT INTO review_batch_items(batch_id, queue_item_id, review_position) VALUES (?1, ?2, ?3)",
            params![batch_id, item.id, position as i64 + 1],
        )
        .map_err(|error| format!("Could not link review task: {error}"))?;
    }
    tx.commit()
        .map_err(|error| format!("Could not save review batch: {error}"))?;
    Ok(())
}

/// Capture one diff after a successful implementation and return the next
/// read-only review in the saved sequence. Successful reviews advance to the
/// following review; errors, cancellations, and paused queues do not advance.
#[tauri::command]
pub fn complete_review_batch_item(
    item_id: String,
    state: State<'_, AppState>,
) -> Result<Option<QueueItem>, String> {
    let item = queue_item_by_id(&state, &item_id)?;
    if item.status != "done" {
        return Ok(None);
    }
    if !matches!(item.kind.as_str(), "implementation" | "code_review" | "ui_review" | "security_review") {
        return Ok(None);
    }
    let batch = {
        let db = state.lock_db()?;
        db.query_row(
            "SELECT rb.id, rb.project_id, rb.diff_snapshot, COALESCE(rbi.review_position, 0) FROM review_batches rb LEFT JOIN review_batch_items rbi ON rbi.batch_id = rb.id AND rbi.queue_item_id = ?2 WHERE rb.implementation_item_id = ?1 OR rbi.queue_item_id = ?2 LIMIT 1",
            params![item_id, item_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, i64>(3)?)),
        )
        .optional()
        .map_err(|error| format!("Could not read review batch: {error}"))?
    };
    let Some((batch_id, project_id, snapshot, current_position)) = batch else {
        return Ok(None);
    };

    if item.kind == "implementation" && snapshot.is_none() {
        let diff = git_diff_for_agent(&state, &project_id)?;
        state
            .lock_db()?
            .execute(
                "UPDATE review_batches SET diff_snapshot = ?1 WHERE id = ?2 AND diff_snapshot IS NULL",
                params![diff, batch_id],
            )
            .map_err(|error| format!("Could not save the review diff snapshot: {error}"))?;
    }

    // Capture the implementation diff even if the queue was paused while the
    // implementation was finishing. Resume can then safely continue at Code.
    if project_queue_is_paused(&state, &item.project_id)? {
        return Ok(None);
    }

    let next_id: Option<String> = state
        .lock_db()?
        .query_row(
            "SELECT qi.id FROM review_batch_items rbi JOIN queue_items qi ON qi.id = rbi.queue_item_id WHERE rbi.batch_id = ?1 AND rbi.review_position > ?2 AND qi.status = 'queued' AND NOT EXISTS (SELECT 1 FROM review_batch_items prior JOIN queue_items previous_item ON previous_item.id = prior.queue_item_id WHERE prior.batch_id = rbi.batch_id AND prior.review_position < rbi.review_position AND previous_item.status != 'done') ORDER BY rbi.review_position ASC LIMIT 1",
            params![batch_id, current_position],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("Could not advance review batch: {error}"))?;
    next_id.map(|id| queue_item_by_id(&state, &id)).transpose()
}

/// Recover eligible review batches after project load or queue resume. This
/// also captures a completed implementation's diff if the UI was closed before
/// its completion event could persist the snapshot.
#[tauri::command]
pub fn resume_review_batches(
    project_id: String,
    state: State<'_, AppState>,
) -> Result<Option<QueueItem>, String> {
    project_for_memory(&state, &project_id)?;
    let pending_snapshots = {
        let db = state.lock_db()?;
        let mut statement = db
            .prepare("SELECT rb.id, rb.project_id FROM review_batches rb JOIN queue_items implementation ON implementation.id = rb.implementation_item_id WHERE rb.project_id = ?1 AND rb.diff_snapshot IS NULL AND implementation.status = 'done'")
            .map_err(|error| format!("Could not find completed review batches: {error}"))?;
        let rows = statement
            .query_map([&project_id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .map_err(|error| format!("Could not find completed review batches: {error}"))?;
        let mut batches = Vec::new();
        for row in rows {
            batches.push(row.map_err(|error| format!("Could not read completed review batch: {error}"))?);
        }
        batches
    };
    for (batch_id, batch_project_id) in pending_snapshots {
        let diff = git_diff_for_agent(&state, &batch_project_id)?;
        state
            .lock_db()?
            .execute(
                "UPDATE review_batches SET diff_snapshot = ?1 WHERE id = ?2 AND diff_snapshot IS NULL",
                params![diff, batch_id],
            )
            .map_err(|error| format!("Could not save the review diff snapshot: {error}"))?;
    }
    if project_queue_is_paused(&state, &project_id)? {
        return Ok(None);
    }
    let next_id: Option<String> = state
        .lock_db()?
        .query_row(
            "SELECT qi.id FROM review_batches rb JOIN review_batch_items rbi ON rbi.batch_id = rb.id JOIN queue_items qi ON qi.id = rbi.queue_item_id WHERE rb.project_id = ?1 AND rb.diff_snapshot IS NOT NULL AND qi.status = 'queued' AND NOT EXISTS (SELECT 1 FROM review_batch_items prior JOIN queue_items previous_item ON previous_item.id = prior.queue_item_id WHERE prior.batch_id = rbi.batch_id AND prior.review_position < rbi.review_position AND previous_item.status != 'done') ORDER BY rb.created_at ASC, rbi.review_position ASC LIMIT 1",
            [&project_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("Could not resume review batch: {error}"))?;
    next_id.map(|id| queue_item_by_id(&state, &id)).transpose()
}

pub(crate) fn review_snapshot_for_item(
    state: &AppState,
    item_id: &str,
) -> Result<Option<String>, String> {
    let snapshot = state
        .lock_db()?
        .query_row(
            "SELECT rb.diff_snapshot FROM review_batches rb JOIN review_batch_items rbi ON rbi.batch_id = rb.id WHERE rbi.queue_item_id = ?1",
            [item_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|error| format!("Could not read captured review diff: {error}"))?;
    Ok(snapshot.flatten())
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
    let mut db = state.lock_db()?;
    let tx = db
        .transaction()
        .map_err(|error| format!("Could not start queue deletion: {error}"))?;
    let current_status: String = tx
        .query_row("SELECT status FROM queue_items WHERE id = ?1", [&item_id], |row| row.get(0))
        .optional()
        .map_err(|error| format!("Could not recheck queue item status: {error}"))?
        .ok_or_else(|| "Queue item was not found".to_string())?;
    if current_status == "running" {
        return Err("A running queue item cannot be removed".into());
    }
    let is_batch_implementation: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM review_batches WHERE implementation_item_id = ?1)",
            [&item_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("Could not check review batch membership: {error}"))?;
    let linked_reviews: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM review_batches rb JOIN review_batch_items rbi ON rbi.batch_id = rb.id WHERE rb.implementation_item_id = ?1",
            [&item_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("Could not check linked review tasks: {error}"))?;
    if item.kind == "implementation" && is_batch_implementation && linked_reviews > 0 {
        return Err("Remove this implementation's linked review tasks before removing it".into());
    }
    let linked_review_batch_id: Option<String> = if REVIEW_KINDS.contains(&item.kind.as_str()) {
        tx.query_row(
            "SELECT batch_id FROM review_batch_items WHERE queue_item_id = ?1",
            [&item_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("Could not check linked review batch: {error}"))?
    } else {
        None
    };
    tx.execute("DELETE FROM queue_items WHERE id = ?1", [&item_id])
        .map_err(|error| format!("Could not delete queue item: {error}"))?;
    if let Some(batch_id) = linked_review_batch_id {
        tx.execute(
            "DELETE FROM review_batches WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM review_batch_items WHERE batch_id = ?1)",
            [&batch_id],
        )
        .map_err(|error| format!("Could not clear an empty review batch: {error}"))?;
    }
    tx.commit()
        .map_err(|error| format!("Could not save queue deletion: {error}"))?;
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
    let is_batch_member: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM review_batch_items WHERE queue_item_id = ?1 UNION ALL SELECT 1 FROM review_batches WHERE implementation_item_id = ?1)",
            [&item_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("Could not check review batch order: {error}"))?;
    if is_batch_member {
        return Err("Implementation and review tasks in a generated batch keep their sequence fixed".into());
    }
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
    let mut db = state.lock_db()?;
    let tx = db
        .transaction()
        .map_err(|error| format!("Could not start queue retry: {error}"))?;
    let previous = tx
        .query_row(
            "SELECT id, project_id, title, prompt, kind, provider, mode, status, created_at, updated_at, approved_at, position, EXISTS(SELECT 1 FROM review_batches rb WHERE rb.implementation_item_id = queue_items.id) OR EXISTS(SELECT 1 FROM review_batch_items rbi WHERE rbi.queue_item_id = queue_items.id), (SELECT COUNT(*) FROM review_batches rb JOIN review_batch_items rbi ON rbi.batch_id = rb.id WHERE rb.implementation_item_id = queue_items.id), EXISTS(SELECT 1 FROM queue_retry_links retry_link WHERE retry_link.previous_item_id = queue_items.id) FROM queue_items WHERE id = ?1",
            [&item_id],
            queue_item_from_row,
        )
        .optional()
        .map_err(|error| format!("Could not read queue item for retry: {error}"))?
        .ok_or_else(|| "Queue item was not found".to_string())?;
    if !matches!(previous.status.as_str(), "blocked" | "done" | "cancelled" | "approved") {
        return Err("Only blocked or finished prompts can be retried".into());
    }
    let already_retried: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_retry_links WHERE previous_item_id = ?1)",
            [&item_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("Could not check queue retry state: {error}"))?;
    if already_retried {
        return Err("A retry is already queued for this task".into());
    }
    let active_review: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM review_batches rb JOIN review_batch_items rbi ON rbi.batch_id = rb.id JOIN queue_items active_review ON active_review.id = rbi.queue_item_id WHERE active_review.status = 'running' AND (rb.implementation_item_id = ?1 OR rb.id IN (SELECT batch_id FROM review_batch_items WHERE queue_item_id = ?1)))",
            [&item_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("Could not check active review tasks: {error}"))?;
    if active_review {
        return Err("Wait for the linked review task to finish before retrying this batch item".into());
    }
    let previous_id = previous.id.clone();
    let previous_kind = previous.kind.clone();
    let pause_key = queue_pause_key(&previous.project_id);
    let paused = tx
        .query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            [&pause_key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("Could not read queue pause state: {error}"))?
        .as_deref()
        == Some("true");
    let timestamp = now();
    let mut retry = QueueItem {
        id: Uuid::new_v4().to_string(),
        project_id: previous.project_id.clone(),
        title: previous.title.clone(),
        prompt: previous.prompt.clone(),
        kind: previous_kind.clone(),
        provider: previous.provider.clone(),
        mode: previous.mode.clone(),
        status: if paused { "paused" } else { "queued" }.into(),
        created_at: timestamp.clone(),
        updated_at: timestamp.clone(),
        approved_at: None,
        requires_approval: previous.requires_approval,
        position: 0,
        review_batch_member: previous.review_batch_member,
        linked_review_count: previous.linked_review_count,
        has_retry: false,
    };
    let batch_insert_position: Option<i64> = if previous_kind == "implementation" {
        tx.query_row(
            "SELECT MIN(review_item.position) FROM review_batches rb JOIN review_batch_items rbi ON rbi.batch_id = rb.id JOIN queue_items review_item ON review_item.id = rbi.queue_item_id WHERE rb.implementation_item_id = ?1",
            [&previous_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("Could not determine review batch position: {error}"))?
    } else if previous.review_batch_member && REVIEW_KINDS.contains(&previous_kind.as_str()) {
        Some(previous.position + 1)
    } else {
        None
    };
    let append_position: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM queue_items WHERE project_id = ?1",
            [&retry.project_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("Could not determine retry position: {error}"))?;
    retry.position = batch_insert_position.unwrap_or(append_position);
    if batch_insert_position.is_some() {
        tx.execute(
            "UPDATE queue_items SET position = position + 1 WHERE project_id = ?1 AND position >= ?2",
            params![retry.project_id, retry.position],
        )
        .map_err(|error| format!("Could not make room for a batch retry: {error}"))?;
    }
    tx.execute(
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
    insert_user_message(&tx, &retry)?;
    tx.execute(
        "INSERT INTO queue_retry_links(previous_item_id, retry_item_id, created_at) VALUES (?1, ?2, ?3)",
        params![previous_id, retry.id, timestamp],
    )
    .map_err(|error| format!("Could not record queue retry: {error}"))?;
    if previous_kind == "implementation" {
        tx.execute(
            "UPDATE review_batches SET implementation_item_id = ?1, diff_snapshot = NULL WHERE implementation_item_id = ?2",
            params![retry.id, previous_id],
        )
        .map_err(|error| format!("Could not reconnect retried implementation to reviews: {error}"))?;
        tx.execute(
            "UPDATE queue_items SET status = ?1, approved_at = NULL, updated_at = ?2 WHERE id IN (SELECT rbi.queue_item_id FROM review_batch_items rbi JOIN review_batches rb ON rb.id = rbi.batch_id WHERE rb.implementation_item_id = ?3)",
            params![if paused { "paused" } else { "queued" }, now(), retry.id],
        )
        .map_err(|error| format!("Could not reset reviews for the retried implementation: {error}"))?;
    } else if REVIEW_KINDS.contains(&previous_kind.as_str()) {
        tx.execute(
            "UPDATE review_batch_items SET queue_item_id = ?1 WHERE queue_item_id = ?2",
            params![retry.id, previous_id],
        )
        .map_err(|error| format!("Could not reconnect retried review task: {error}"))?;
    }
    tx.commit()
        .map_err(|error| format!("Could not save queue retry: {error}"))?;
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
            review_batch_member: false,
            linked_review_count: 0,
            has_retry: false,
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

    #[test]
    fn review_batches_require_a_captured_diff_and_finished_predecessors() {
        assert!(validate_batch_review_order(false, 0).is_err());
        assert!(validate_batch_review_order(true, 1).is_err());
        assert!(validate_batch_review_order(true, 0).is_ok());
    }
}

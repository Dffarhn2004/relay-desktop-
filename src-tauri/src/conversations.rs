use chrono::Utc;
use rusqlite::{params, Row, Transaction};
use tauri::State;
use uuid::Uuid;

use crate::models::{ConversationMessage, QueueItem};
use crate::projects::project_for_memory;
use crate::state::AppState;

const MAX_CONTEXT_TURNS: i64 = 10;
const MAX_CONTEXT_BYTES: usize = 48 * 1024;
const MAX_VISIBLE_TURNS: i64 = 100;

fn now() -> String {
    Utc::now().to_rfc3339()
}

fn conversation_message_from_row(row: &Row<'_>) -> rusqlite::Result<ConversationMessage> {
    Ok(ConversationMessage {
        id: row.get(0)?,
        project_id: row.get(1)?,
        provider: row.get(2)?,
        role: row.get(3)?,
        item_id: row.get(4)?,
        content: row.get(5)?,
        created_at: row.get(6)?,
        status: row.get(7)?,
    })
}

fn is_conversation_turn(item: &QueueItem) -> bool {
    item.kind == "custom" && matches!(item.mode.as_str(), "ask" | "plan")
}

pub(crate) fn insert_user_message(tx: &Transaction<'_>, item: &QueueItem) -> Result<(), String> {
    if !is_conversation_turn(item) {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO chat_messages(id, project_id, provider, role, source_item_id, content, created_at) VALUES (?1, ?2, ?3, 'user', ?4, ?5, ?6) ON CONFLICT(source_item_id, role) DO UPDATE SET content = excluded.content",
        params![Uuid::new_v4().to_string(), item.project_id, item.provider, item.id, item.prompt, now()],
    )
    .map_err(|error| format!("Could not save the local chat message: {error}"))?;
    Ok(())
}

/// Store the user's current Ask/Plan prompt and return recent earlier turns.
/// Only local text messages are persisted; provider session identifiers and
/// credentials remain with the provider CLI. A project's transcript is shared
/// across supported providers so the owner can switch agents mid-conversation.
pub(crate) fn begin_turn(
    state: &AppState,
    item: &QueueItem,
) -> Result<Vec<ConversationMessage>, String> {
    if !is_conversation_turn(item) {
        return Ok(Vec::new());
    }
    let mut db = state.lock_db()?;
    let tx = db
        .transaction()
        .map_err(|error| format!("Could not start local chat history update: {error}"))?;
    insert_user_message(&tx, item)?;

    let mut statement = tx
        .prepare(
            "SELECT message.id, message.project_id, message.provider, message.role, message.source_item_id, message.content, message.created_at, 'done' FROM chat_messages message JOIN (SELECT user.source_item_id, user.rowid AS turn_order FROM chat_messages user WHERE user.project_id = ?1 AND user.role = 'user' AND user.source_item_id != ?2 AND EXISTS (SELECT 1 FROM chat_messages assistant WHERE assistant.source_item_id = user.source_item_id AND assistant.role = 'assistant') ORDER BY user.rowid DESC LIMIT ?3) turns ON turns.source_item_id = message.source_item_id ORDER BY turns.turn_order ASC, CASE message.role WHEN 'user' THEN 0 ELSE 1 END ASC",
        )
        .map_err(|error| format!("Could not read recent chat history: {error}"))?;
    let rows = statement
        .query_map(params![item.project_id, item.id, MAX_CONTEXT_TURNS], conversation_message_from_row)
        .map_err(|error| format!("Could not read recent chat history: {error}"))?;
    let mut history = Vec::new();
    for row in rows {
        history.push(row.map_err(|error| format!("Could not read a chat message: {error}"))?);
    }
    drop(statement);
    let mut turns: Vec<Vec<ConversationMessage>> = Vec::new();
    for message in history {
        if turns.last().and_then(|turn| turn.first()).is_some_and(|first| first.item_id == message.item_id) {
            if let Some(turn) = turns.last_mut() {
                turn.push(message);
            }
        } else {
            turns.push(vec![message]);
        }
    }
    let mut bytes = 0usize;
    let mut bounded_turns = Vec::new();
    for mut turn in turns.into_iter().rev() {
        let remaining = MAX_CONTEXT_BYTES.saturating_sub(bytes);
        if remaining == 0 {
            break;
        }
        let turn_bytes: usize = turn.iter().map(|message| message.content.len()).sum();
        if turn_bytes > remaining {
            let user_bytes = turn
                .iter()
                .find(|message| message.role == "user")
                .map(|message| message.content.len())
                .unwrap_or(0);
            if user_bytes > remaining {
                break;
            }
            let assistant_remaining = remaining - user_bytes;
            if let Some(assistant) = turn.iter_mut().find(|message| message.role == "assistant") {
                if assistant.content.len() > assistant_remaining {
                    let mut end = assistant_remaining;
                    while !assistant.content.is_char_boundary(end) {
                        end -= 1;
                    }
                    assistant.content.truncate(end);
                }
            }
            bytes += turn.iter().map(|message| message.content.len()).sum::<usize>();
            bounded_turns.push(turn);
            break;
        }
        bytes += turn_bytes;
        bounded_turns.push(turn);
    }
    bounded_turns.reverse();
    let bounded = bounded_turns.into_iter().flatten().collect();
    tx.commit()
        .map_err(|error| format!("Could not save local chat history: {error}"))?;
    Ok(bounded)
}

pub(crate) fn save_assistant_turn(
    state: &AppState,
    item: &QueueItem,
    content: &str,
) -> Result<(), String> {
    if !is_conversation_turn(item) || content.trim().is_empty() {
        return Ok(());
    }
    state.lock_db()?.execute(
        "INSERT INTO chat_messages(id, project_id, provider, role, source_item_id, content, created_at) VALUES (?1, ?2, ?3, 'assistant', ?4, ?5, ?6) ON CONFLICT(source_item_id, role) DO UPDATE SET content = excluded.content",
        params![Uuid::new_v4().to_string(), item.project_id, item.provider, item.id, content, now()],
    )
    .map_err(|error| format!("Could not save the provider response locally: {error}"))?;
    Ok(())
}

#[tauri::command]
pub fn list_conversation_messages(
    project_id: String,
    state: State<'_, AppState>,
) -> Result<Vec<ConversationMessage>, String> {
    project_for_memory(&state, &project_id)?;
    let db = state.lock_db()?;
    let mut statement = db
        .prepare(
            "SELECT message.id, message.project_id, message.provider, message.role, message.source_item_id, message.content, message.created_at, CASE WHEN queue_item.id IS NULL AND EXISTS (SELECT 1 FROM chat_messages assistant WHERE assistant.source_item_id = message.source_item_id AND assistant.role = 'assistant') THEN 'done' WHEN queue_item.id IS NULL THEN 'cancelled' ELSE queue_item.status END FROM chat_messages message JOIN (SELECT source_item_id, rowid AS turn_order FROM chat_messages WHERE project_id = ?1 AND role = 'user' ORDER BY rowid DESC LIMIT ?2) turns ON turns.source_item_id = message.source_item_id LEFT JOIN queue_items queue_item ON queue_item.id = message.source_item_id ORDER BY turns.turn_order ASC, CASE message.role WHEN 'user' THEN 0 ELSE 1 END ASC",
        )
        .map_err(|error| format!("Could not read chat history: {error}"))?;
    let rows = statement
        .query_map(params![project_id, MAX_VISIBLE_TURNS], conversation_message_from_row)
        .map_err(|error| format!("Could not read chat history: {error}"))?;
    let mut messages = Vec::new();
    for row in rows {
        messages.push(row.map_err(|error| format!("Could not read a chat message: {error}"))?);
    }
    Ok(messages)
}


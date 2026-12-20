use rusqlite::OptionalExtension;
use tauri::State;

use crate::models::{AppSettings, SaveAppSettingsInput};
use crate::projects::project_for_memory;
use crate::providers::validate_figcraft_executable_path;
use crate::security::verify_registered_root;
use crate::state::AppState;

const WORKSPACE_MODES: &[&str] = &["chat", "hybrid", "ide", "design"];
const PROVIDERS: &[&str] = &["codex", "claude", "cursor"];
const AGENT_MODES: &[&str] = &["ask", "plan", "agent"];

fn read_setting(state: &AppState, key: &str) -> Result<Option<String>, String> {
    state
        .lock_db()?
        .query_row("SELECT value FROM app_settings WHERE key = ?1", [key], |row| row.get(0))
        .optional()
        .map_err(|error| format!("Could not read Relay settings: {error}"))
}

#[tauri::command]
pub fn get_app_settings(state: State<'_, AppState>) -> Result<AppSettings, String> {
    let active_project_id = read_setting(&state, "active_project_id")?;
    let active_project_id = match active_project_id {
        Some(project_id) => {
            match project_for_memory(&state, &project_id) {
                Ok(project) if verify_registered_root(std::path::Path::new(&project.path)).is_ok() => {
                    Some(project_id)
                }
                _ => None,
            }
        }
        None => None,
    };
    Ok(AppSettings {
        active_project_id,
        workspace_mode: read_setting(&state, "workspace_mode")?.unwrap_or_else(|| "hybrid".into()),
        selected_provider: read_setting(&state, "selected_provider")?.unwrap_or_else(|| "codex".into()),
        agent_mode: read_setting(&state, "agent_mode")?.unwrap_or_else(|| "ask".into()),
        figcraft_executable: read_setting(&state, "figcraft_executable")?,
    })
}

#[tauri::command]
pub fn save_app_settings(
    settings: SaveAppSettingsInput,
    state: State<'_, AppState>,
) -> Result<AppSettings, String> {
    let input = settings;
    if !WORKSPACE_MODES.contains(&input.workspace_mode.as_str()) {
        return Err("Choose a supported workspace mode".into());
    }
    if !PROVIDERS.contains(&input.selected_provider.as_str()) {
        return Err("Choose a supported provider".into());
    }
    if !AGENT_MODES.contains(&input.agent_mode.as_str()) {
        return Err("Choose Ask, Plan, or Agent mode".into());
    }
    if let Some(project_id) = input.active_project_id.as_deref() {
        let project = project_for_memory(&state, project_id)?;
        verify_registered_root(std::path::Path::new(&project.path))?;
    }
    let figcraft_executable = input
        .figcraft_executable
        .as_deref()
        .map(validate_figcraft_executable_path)
        .transpose()?;

    let db = state.lock_db()?;
    let tx = db
        .unchecked_transaction()
        .map_err(|error| format!("Could not save Relay settings: {error}"))?;
    let settings = [
        ("active_project_id", input.active_project_id.as_deref().unwrap_or("")),
        ("workspace_mode", input.workspace_mode.as_str()),
        ("selected_provider", input.selected_provider.as_str()),
        ("agent_mode", input.agent_mode.as_str()),
    ];
    for (key, value) in settings {
        tx.execute(
            "INSERT INTO app_settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [key, value],
        )
        .map_err(|error| format!("Could not save Relay settings: {error}"))?;
    }
    if let Some(path) = figcraft_executable.as_deref() {
        tx.execute(
            "INSERT INTO app_settings(key, value) VALUES ('figcraft_executable', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [path],
        )
        .map_err(|error| format!("Could not save FigCraft settings: {error}"))?;
    } else {
        tx.execute("DELETE FROM app_settings WHERE key = 'figcraft_executable'", [])
            .map_err(|error| format!("Could not clear FigCraft settings: {error}"))?;
    }
    tx.commit()
        .map_err(|error| format!("Could not finish saving Relay settings: {error}"))?;

    Ok(AppSettings {
        active_project_id: input.active_project_id,
        workspace_mode: input.workspace_mode,
        selected_provider: input.selected_provider,
        agent_mode: input.agent_mode,
        figcraft_executable,
    })
}

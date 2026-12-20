use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use tauri::State;
use uuid::Uuid;

use crate::models::MemoryBundle;
use crate::projects::project_for_memory;
use crate::security::{
    contains_high_confidence_secret, is_link_or_reparse_point, replace_file_atomically,
    verify_registered_root, MAX_MEMORY_BYTES,
};
use crate::state::AppState;

const PROJECT_MEMORY_DIRECTORY: &str = ".relay";
const PROJECT_MEMORY_FILENAME: &str = "MEMORY.md";

fn check_real_directory(path: &Path, create: bool) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_link_or_reparse_point(path)? || !metadata.is_dir() {
                return Err("Memory storage must be a regular directory".into());
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && create => {
            fs::create_dir(path).map_err(|error| format!("Could not create memory folder: {error}"))?;
            if is_link_or_reparse_point(path)? {
                return Err("Memory storage cannot be a symbolic link or reparse point".into());
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("Could not inspect memory folder: {error}")),
    }
}

fn checked_memory_file(path: &Path) -> Result<Option<String>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_link_or_reparse_point(path)? || !metadata.is_file() {
                return Err("Memory files cannot be symbolic links or folders".into());
            }
            if metadata.len() > MAX_MEMORY_BYTES as u64 {
                return Err("Memory file exceeds the 64 KB limit".into());
            }
            let text = fs::read_to_string(path)
                .map_err(|error| format!("Could not read Markdown memory: {error}"))?;
            if contains_high_confidence_secret(&text) {
                return Err("Markdown memory contains a credential-like value. Remove it before sharing memory with agents.".into());
            }
            Ok(Some(text))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Could not inspect Markdown memory: {error}")),
    }
}

fn global_memory_path(state: &AppState, create_dir: bool) -> Result<PathBuf, String> {
    if !check_real_directory(&state.data_dir, false)? {
        return Err("Relay's data folder is unavailable".into());
    }
    let memory_dir = state.data_dir.join("memory");
    if create_dir {
        check_real_directory(&memory_dir, true)?;
    } else {
        if !check_real_directory(&memory_dir, false)? {
            return Ok(memory_dir.join("global.md"));
        }
    }
    check_real_directory(&memory_dir, false)?;
    Ok(memory_dir.join("global.md"))
}

fn project_memory_path(project_root: &Path, create_dir: bool) -> Result<PathBuf, String> {
    let root = verify_registered_root(project_root)?;
    if !root.is_dir() {
        return Err("The active project folder is no longer available".into());
    }
    let memory_dir = root.join(PROJECT_MEMORY_DIRECTORY);
    if !check_real_directory(&memory_dir, create_dir)? {
        return Ok(memory_dir.join(PROJECT_MEMORY_FILENAME));
    }
    let canonical_memory_dir = fs::canonicalize(&memory_dir)
        .map_err(|error| format!("Could not resolve project memory folder: {error}"))?;
    if !canonical_memory_dir.starts_with(&root) {
        return Err("Project memory resolved outside the active project".into());
    }
    Ok(canonical_memory_dir.join(PROJECT_MEMORY_FILENAME))
}

fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Memory file has no parent folder".to_string())?;
    let temp = parent.join(format!(".relay-memory-{}.tmp", Uuid::new_v4()));
    let result = (|| -> Result<(), String> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|error| format!("Could not prepare memory save: {error}"))?;
        file.write_all(content.as_bytes())
            .map_err(|error| format!("Could not write memory file: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("Could not finish memory save: {error}"))?;
        replace_file_atomically(&temp, path)
            .map_err(|error| format!("Could not replace memory file: {error}"))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

/// Load memory for an approved provider run using the same path checks as the
/// editor-facing memory commands. Agent implementations should never assemble
/// memory paths themselves.
pub(crate) fn load_memory_for_agent(
    state: &AppState,
    project_id: &str,
) -> Result<MemoryBundle, String> {
    let global_path = global_memory_path(state, false)?;
    let global = checked_memory_file(&global_path)?.unwrap_or_default();
    let project = project_for_memory(state, project_id)?;
    let project_path = project_memory_path(Path::new(&project.path), false)?;
    Ok(MemoryBundle {
        global,
        project: checked_memory_file(&project_path)?,
    })
}

#[tauri::command]
pub fn get_memory(
    project_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<MemoryBundle, String> {
    let global_path = global_memory_path(&state, false)?;
    let global = checked_memory_file(&global_path)?.unwrap_or_default();
    let project = match project_id {
        Some(project_id) => {
            let project = project_for_memory(&state, &project_id)?;
            let path = project_memory_path(Path::new(&project.path), false)?;
            checked_memory_file(&path)?
        }
        None => None,
    };
    Ok(MemoryBundle { global, project })
}

#[tauri::command]
pub fn save_memory(
    scope: String,
    project_id: Option<String>,
    content: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if content.len() > MAX_MEMORY_BYTES {
        return Err("Markdown memory is limited to 64 KB".into());
    }
    if contains_high_confidence_secret(&content) {
        return Err("This looks like a credential or secret. Keep secrets out of Markdown memory.".into());
    }

    let path = match scope.as_str() {
        "global" => global_memory_path(&state, true)?,
        "project" => {
            let project_id = project_id
                .as_deref()
                .ok_or_else(|| "Choose a project for project memory".to_string())?;
            let project = project_for_memory(&state, project_id)?;
            project_memory_path(Path::new(&project.path), true)?
        }
        _ => return Err("Memory scope must be global or project".into()),
    };

    if let Some(parent) = path.parent() {
        check_real_directory(parent, false)?;
    }
    if path.exists() {
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("Could not inspect memory file: {error}"))?;
        if is_link_or_reparse_point(&path)? || !metadata.is_file() {
            return Err("Memory files cannot be symbolic links or folders".into());
        }
    }
    atomic_write(&path, &content)
}

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use rusqlite::OptionalExtension;
use tauri::State;

use crate::models::{FigCraftRoots, ProviderStatus};
use crate::projects::project_for_memory;
use crate::security::{is_excluded_root, is_link_or_reparse_point, resolve_project_path, verify_registered_root};
use crate::state::AppState;

fn executable_label(executable: Option<&Path>) -> String {
    executable
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Not found".into())
}

fn path_candidates(name: &str) -> Vec<String> {
    let mut candidates = vec![name.to_string()];
    #[cfg(windows)]
    {
        if !name.to_lowercase().ends_with(".exe") {
            candidates.push(format!("{name}.exe"));
        }
        if !name.to_lowercase().ends_with(".cmd") {
            candidates.push(format!("{name}.cmd"));
        }
        if !name.to_lowercase().ends_with(".bat") {
            candidates.push(format!("{name}.bat"));
        }
    }
    candidates
}

fn find_executable(fixed_candidates: &[&str]) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for directory in env::split_paths(&path) {
        for name in fixed_candidates {
            for candidate in path_candidates(name) {
                let full_path = directory.join(candidate);
                if full_path.is_file() {
                    return Some(full_path);
                }
            }
        }
    }
    None
}

#[tauri::command]
pub fn discover_providers() -> Vec<ProviderStatus> {
    let definitions: [(&str, &str, &[&str], &str); 3] = [
        (
            "codex",
            "ChatGPT via Codex ACP",
            &["npx"],
            "Install Node.js 22+ with npm/npx. Relay launches the pinned official @agentclientprotocol/codex-acp adapter; provider authentication is handled by its ACP login flow.",
        ),
        (
            "claude",
            "Claude via ACP",
            &["npx"],
            "Install Node.js 22+ with npm/npx. Relay launches the pinned official @agentclientprotocol/claude-agent-acp adapter; provider authentication is handled by the adapter's supported Claude flow.",
        ),
        (
            "cursor",
            "Cursor Agent ACP",
            &["agent", "cursor-agent"],
            "Install Cursor Agent CLI and sign in with your Cursor account. Relay connects through the documented `agent acp` or `cursor-agent acp` command.",
        ),
    ];

    definitions
        .iter()
        .map(|(id, label, candidates, install_hint)| {
            let executable = find_executable(candidates);
            ProviderStatus {
                id: (*id).into(),
                label: (*label).into(),
                installed: executable.is_some(),
                executable_name: Some(executable_label(executable.as_deref())),
                install_hint: (*install_hint).into(),
                authentication: "Not checked; Relay does not read or store provider credentials".into(),
            }
        })
        .collect()
}

/// Return the fixed executable and ACP arguments Relay supports for each
/// provider. The renderer cannot select a command or append process arguments.
pub(crate) fn agent_launch_spec(provider: &str) -> Result<(PathBuf, Vec<OsString>), String> {
    let (candidates, arguments): (&[&str], &[&str]) = match provider {
        "codex" => (&["npx"], &["-y", "@agentclientprotocol/codex-acp@2.16.1"]),
        "claude" => (&["npx"], &["-y", "@agentclientprotocol/claude-agent-acp@0.118.1"]),
        "cursor" => (&["agent", "cursor-agent"], &["acp"]),
        _ => return Err("Choose a supported ACP provider".into()),
    };
    let executable = find_executable(candidates)
        .ok_or_else(|| format!("Required provider executable was not found on PATH: {}", candidates.join(" or ")))?;
    Ok((
        executable,
        arguments.iter().map(OsString::from).collect(),
    ))
}

pub fn figcraft_executable_from_path() -> Option<PathBuf> {
    find_executable(&["figcraft-cli", "figcraft"])
}

pub fn validate_figcraft_executable_path(path: &str) -> Result<String, String> {
    let supplied = Path::new(path);
    if !supplied.is_absolute() {
        return Err("FigCraft CLI path must be absolute".into());
    }
    if is_link_or_reparse_point(supplied)? {
        return Err("FigCraft CLI cannot be a symbolic link or reparse point".into());
    }
    let file_name = supplied
        .file_name()
        .ok_or_else(|| "Choose the FigCraft CLI executable".to_string())?
        .to_string_lossy()
        .to_lowercase();
    let accepted = ["figcraft-cli", "figcraft-cli.exe", "figcraft", "figcraft.exe"];
    if !accepted.contains(&file_name.as_str()) {
        return Err("Choose a file named figcraft-cli or figcraft".into());
    }
    let metadata = fs::symlink_metadata(supplied)
        .map_err(|error| format!("Could not access FigCraft CLI: {error}"))?;
    if !metadata.is_file() {
        return Err("FigCraft CLI path must be a regular file".into());
    }
    let canonical = fs::canonicalize(supplied)
        .map_err(|error| format!("Could not resolve FigCraft CLI path: {error}"))?;
    Ok(canonical.to_string_lossy().to_string())
}

pub fn resolve_figcraft_executable(
    state: &AppState,
    selected_path: Option<&str>,
) -> Result<PathBuf, String> {
    if let Some(path) = selected_path {
        return validate_figcraft_executable_path(path).map(PathBuf::from);
    }
    let configured = state
        .lock_db()?
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'figcraft_executable'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("Could not read FigCraft CLI settings: {error}"))?;
    if let Some(path) = configured {
        return validate_figcraft_executable_path(&path).map(PathBuf::from);
    }
    figcraft_executable_from_path()
        .ok_or_else(|| "FigCraft CLI was not found on PATH. Select its executable in Design settings.".into())
}

fn resolve_figcraft_root(project_path: &str, relative: &str) -> Result<String, String> {
    let project_root = verify_registered_root(Path::new(project_path))?;
    let normalized = if relative.trim().is_empty() {
        return Err("A FigCraft project root is required".into());
    } else if relative.trim() == "." {
        project_root.clone()
    } else {
        if is_excluded_root(Path::new(relative)) {
            return Err("FigCraft roots cannot include secret or generated folders".into());
        }
        resolve_project_path(&project_root, relative, false)?
    };
    if !normalized.is_dir() {
        return Err("FigCraft read and write roots must be existing folders".into());
    }
    let canonical = fs::canonicalize(&normalized)
        .map_err(|error| format!("Could not resolve FigCraft root: {error}"))?;
    if !canonical.starts_with(&project_root) {
        return Err("FigCraft roots must stay inside the active project".into());
    }
    canonical
        .strip_prefix(&project_root)
        .map(|relative| {
            if relative.as_os_str().is_empty() {
                ".".to_string()
            } else {
                relative
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/")
            }
        })
        .map_err(|_| "FigCraft root is outside the active project".to_string())
}

#[tauri::command]
pub fn get_figcraft_roots(
    project_id: String,
    state: State<'_, AppState>,
) -> Result<Option<FigCraftRoots>, String> {
    let project = project_for_memory(&state, &project_id)?;
    let configured = {
        let db = state.lock_db()?;
        db.query_row(
            "SELECT read_root, write_root FROM figcraft_roots WHERE project_id = ?1",
            [&project_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|error| format!("Could not read FigCraft roots: {error}"))?
    };
    let Some((read_root, write_root)) = configured else {
        return Ok(None);
    };
    let validation = resolve_figcraft_root(&project.path, &read_root)
        .and_then(|_| resolve_figcraft_root(&project.path, &write_root));
    let (valid, message) = match validation {
        Ok(_) => (
            true,
            if read_root == "." || write_root == "." {
                "Saved roots are valid. A `.` root gives FigCraft access to every file under the project root, including hidden files.".to_string()
            } else {
                "Saved read and write roots exist and stay inside the project".into()
            },
        ),
        Err(error) => (false, format!("Saved roots need repair: {error}")),
    };
    Ok(Some(FigCraftRoots {
        project_id,
        read_root,
        write_root,
        valid,
        message,
    }))
}

#[tauri::command]
pub fn configure_figcraft_roots(
    project_id: String,
    read_root: String,
    write_root: String,
    state: State<'_, AppState>,
) -> Result<FigCraftRoots, String> {
    let project = project_for_memory(&state, &project_id)?;
    let safe_read_root = resolve_figcraft_root(&project.path, &read_root)?;
    let safe_write_root = resolve_figcraft_root(&project.path, &write_root)?;
    let timestamp = Utc::now().to_rfc3339();
    let db = state.lock_db()?;
    db.execute(
        "INSERT INTO figcraft_roots(project_id, read_root, write_root, updated_at) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(project_id) DO UPDATE SET read_root = excluded.read_root, write_root = excluded.write_root, updated_at = excluded.updated_at",
        rusqlite::params![project_id, safe_read_root, safe_write_root, timestamp],
    )
    .map_err(|error| format!("Could not save FigCraft roots: {error}"))?;
    Ok(FigCraftRoots {
        project_id,
        read_root: safe_read_root,
        write_root: safe_write_root,
        valid: true,
        message: "Read and write roots are valid and stay inside this project".into(),
    })
}

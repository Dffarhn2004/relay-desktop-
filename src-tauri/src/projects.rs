use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use tauri::State;
use uuid::Uuid;

use crate::models::{FileEntry, GitChange, GitStatus, Project, SearchMatch, SearchResult};
use crate::security::{
    canonicalize_selected_root, contains_high_confidence_secret, is_link_or_reparse_point,
    is_hidden_directory_name, is_output_directory_name, reject_sensitive_project_file, replace_file_atomically, resolve_project_path,
    should_hide_relative_path, verify_registered_root, MAX_TEXT_FILE_BYTES,
};
use crate::state::AppState;

fn now() -> String {
    Utc::now().to_rfc3339()
}

fn project_by_id(state: &AppState, project_id: &str) -> Result<Project, String> {
    let db = state.lock_db()?;
    db.query_row(
        "SELECT id, name, path, created_at, last_opened_at FROM projects WHERE id = ?1",
        [project_id],
        |row| {
            Ok(Project {
                id: row.get(0)?,
                name: row.get(1)?,
                path: row.get(2)?,
                created_at: row.get(3)?,
                last_opened_at: row.get(4)?,
            })
        },
    )
    .optional()
    .map_err(|error| format!("Could not read project: {error}"))?
    .ok_or_else(|| "The project is not in Relay's recent projects".to_string())
}

fn canonical_existing_project(path: &str) -> Result<PathBuf, String> {
    canonicalize_selected_root(Path::new(path))
}

#[tauri::command]
pub fn list_projects(state: State<'_, AppState>) -> Result<Vec<Project>, String> {
    let db = state.lock_db()?;
    let mut statement = db
        .prepare("SELECT id, name, path, created_at, last_opened_at FROM projects WHERE is_recent = 1 ORDER BY last_opened_at DESC")
        .map_err(|error| format!("Could not list projects: {error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok(Project {
                id: row.get(0)?,
                name: row.get(1)?,
                path: row.get(2)?,
                created_at: row.get(3)?,
                last_opened_at: row.get(4)?,
            })
        })
        .map_err(|error| format!("Could not list projects: {error}"))?;
    let mut projects = Vec::new();
    for row in rows {
        let project = row.map_err(|error| format!("Could not read project row: {error}"))?;
        // A recent ID must not silently follow a replaced root symlink/junction.
        if verify_registered_root(Path::new(&project.path)).is_ok() {
            projects.push(project);
        }
    }
    Ok(projects)
}

#[tauri::command]
pub fn open_project(path: String, state: State<'_, AppState>) -> Result<Project, String> {
    let canonical = canonical_existing_project(&path)?;
    let canonical_text = canonical.to_string_lossy().to_string();
    let name = canonical
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| canonical_text.clone());
    let timestamp = now();
    let db = state.lock_db()?;
    let existing: Option<Project> = db
        .query_row(
            "SELECT id, name, path, created_at, last_opened_at FROM projects WHERE path = ?1",
            [&canonical_text],
            |row| {
                Ok(Project {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    path: row.get(2)?,
                    created_at: row.get(3)?,
                    last_opened_at: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(|error| format!("Could not open project: {error}"))?;

    if let Some(mut project) = existing {
        db.execute(
            "UPDATE projects SET name = ?1, last_opened_at = ?2, is_recent = 1 WHERE id = ?3",
            params![name, timestamp, project.id],
        )
        .map_err(|error| format!("Could not update recent project: {error}"))?;
        project.name = name;
        project.last_opened_at = timestamp;
        return Ok(project);
    }

    let project = Project {
        id: Uuid::new_v4().to_string(),
        name,
        path: canonical_text,
        created_at: timestamp.clone(),
        last_opened_at: timestamp,
    };
    db.execute(
        "INSERT INTO projects(id, name, path, created_at, last_opened_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![project.id, project.name, project.path, project.created_at, project.last_opened_at],
    )
    .map_err(|error| format!("Could not save recent project: {error}"))?;
    Ok(project)
}

#[tauri::command]
pub fn remove_project(project_id: String, state: State<'_, AppState>) -> Result<(), String> {
    let db = state.lock_db()?;
    let tx = db
        .unchecked_transaction()
        .map_err(|error| format!("Could not remove recent project: {error}"))?;
    tx.execute("UPDATE projects SET is_recent = 0 WHERE id = ?1", [&project_id])
        .map_err(|error| format!("Could not remove recent project: {error}"))?;
    tx.execute(
        "UPDATE app_settings SET value = '' WHERE key = 'active_project_id' AND value = ?1",
        [&project_id],
    )
    .map_err(|error| format!("Could not update active project: {error}"))?;
    tx.commit()
        .map_err(|error| format!("Could not finish removing recent project: {error}"))?;
    Ok(())
}

#[tauri::command]
pub fn read_project_tree(
    project_id: String,
    max_depth: Option<usize>,
    state: State<'_, AppState>,
) -> Result<Vec<FileEntry>, String> {
    let project = project_by_id(&state, &project_id)?;
    let root = verify_registered_root(Path::new(&project.path))?;
    let max_depth = max_depth.unwrap_or(3).clamp(1, 8);
    let mut entries = Vec::new();
    collect_tree(&root, &root, 1, max_depth, &mut entries)?;
    entries.sort_by(|left, right| {
        left.path
            .split('/')
            .count()
            .cmp(&right.path.split('/').count())
            .then_with(|| left.kind.cmp(&right.kind))
            .then_with(|| left.path.to_lowercase().cmp(&right.path.to_lowercase()))
    });
    Ok(entries)
}

/// `build`, `dist`, and `target` are hidden only when git ignores them. Without
/// a git answer (not a repository, git missing) they stay hidden as before.
fn output_directory_is_hidden(root: &Path, relative: &Path) -> bool {
    let Some(name) = relative.file_name() else {
        return false;
    };
    if !is_output_directory_name(&name.to_string_lossy()) {
        return false;
    }
    let mut git_path = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    git_path.push('/');
    let status = git_command_for_project(root)
        .args(["check-ignore", "-q", "--", &git_path])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    // check-ignore exits 1 only when the path is definitely not ignored.
    !matches!(status.map(|status| status.code()), Ok(Some(1)))
}

fn collect_tree(
    root: &Path,
    current: &Path,
    depth: usize,
    max_depth: usize,
    entries: &mut Vec<FileEntry>,
) -> Result<(), String> {
    if depth > max_depth || entries.len() >= 5_000 {
        return Ok(());
    }
    let read_dir = fs::read_dir(current)
        .map_err(|error| format!("Could not read project folder: {error}"))?;
    let mut children: Vec<_> = read_dir.filter_map(Result::ok).collect();
    children.sort_by_key(|entry| entry.file_name().to_string_lossy().to_lowercase());

    for entry in children {
        if entries.len() >= 5_000 {
            break;
        }
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if is_link_or_reparse_point(&path).unwrap_or(true) {
            continue;
        }
        let relative = match path.strip_prefix(root) {
            Ok(relative) => relative,
            Err(_) => continue,
        };
        let is_directory = metadata.is_dir();
        if should_hide_relative_path(relative)
            || (is_directory && is_hidden_directory_name(&entry.file_name().to_string_lossy()))
            || (is_directory && output_directory_is_hidden(root, relative))
        {
            continue;
        }
        let relative_text = relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let name = entry.file_name().to_string_lossy().to_string();
        entries.push(FileEntry {
            path: relative_text,
            name,
            kind: if is_directory { "directory" } else { "file" }.into(),
            depth,
            size: if is_directory { None } else { Some(metadata.len()) },
        });
        if is_directory {
            collect_tree(root, &path, depth + 1, max_depth, entries)?;
        }
    }
    Ok(())
}

fn is_reserved_windows_device_name(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(|character| character == ' ' || character == '.')
        .to_ascii_uppercase();
    matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ["COM", "LPT"].iter().any(|prefix| {
            base.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
            })
        })
}

fn validate_project_item_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.trim() != name || name == "." || name == ".." {
        return Err("Enter a valid file or folder name".into());
    }
    if name.chars().count() > 255
        || name.chars().any(|character| {
            matches!(
                character,
                '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*' | '\0'
            )
        })
        || name.ends_with('.')
        || name.ends_with(' ')
        || is_reserved_windows_device_name(name)
    {
        return Err("The name contains a character or ending Windows does not allow, or is reserved".into());
    }
    Ok(())
}

fn resolve_mutable_project_path(
    project: &Project,
    relative_path: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let relative = Path::new(relative_path);
    reject_sensitive_project_file(relative)?;
    if should_hide_relative_path(relative) {
        return Err("Hidden or protected project items cannot be renamed or deleted".into());
    }
    let root = verify_registered_root(Path::new(&project.path))?;
    let target = resolve_project_path(&root, relative_path, false)?;
    if is_link_or_reparse_point(&target)? {
        return Err("This action does not follow symbolic links or reparse points".into());
    }
    let metadata = fs::symlink_metadata(&target)
        .map_err(|error| format!("Could not inspect the project item: {error}"))?;
    if !metadata.is_file() && !metadata.is_dir() {
        return Err("Only regular files and folders can be changed from the project tree".into());
    }
    let canonical_target = fs::canonicalize(&target)
        .map_err(|error| format!("Could not resolve the project item: {error}"))?;
    if !canonical_target.starts_with(&root) || canonical_target == root {
        return Err("The project root cannot be changed from the file tree".into());
    }
    Ok((root, canonical_target))
}

fn project_relative_text(root: &Path, path: &Path) -> Result<String, String> {
    path.strip_prefix(root)
        .map_err(|_| "The project item is outside the active project".to_string())
        .map(|relative| {
            relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/")
        })
}

#[tauri::command]
pub fn rename_project_path(
    project_id: String,
    relative_path: String,
    new_name: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    validate_project_item_name(&new_name)?;
    let project = project_by_id(&state, &project_id)?;
    let (root, source) = resolve_mutable_project_path(&project, &relative_path)?;
    let parent = source
        .parent()
        .ok_or_else(|| "The project root cannot be renamed from the file tree".to_string())?;
    let target = parent.join(&new_name);
    let parent_relative = project_relative_text(&root, parent)?;
    let target_relative = if parent_relative.is_empty() {
        new_name.clone()
    } else {
        format!("{parent_relative}/{new_name}")
    };
    reject_sensitive_project_file(Path::new(&target_relative))?;
    if should_hide_relative_path(Path::new(&target_relative)) {
        return Err("A project item cannot be renamed to a hidden or protected name".into());
    }

    let latest_root = verify_registered_root(Path::new(&project.path))?;
    let latest_source = resolve_project_path(&latest_root, &relative_path, false)?;
    if latest_root != root || latest_source != source || is_link_or_reparse_point(&latest_source)? {
        return Err("The project item changed while it was being renamed. Refresh the project and try again.".into());
    }
    if fs::symlink_metadata(&target).is_ok() {
        return Err("A file or folder with that name already exists".into());
    }
    let latest_target = resolve_project_path(&latest_root, &target_relative, true)?;
    if fs::symlink_metadata(&latest_target).is_ok() {
        return Err("A file or folder with that name already exists".into());
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileW;

        let source_wide: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
        let target_wide: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
        let moved = unsafe { MoveFileW(source_wide.as_ptr(), target_wide.as_ptr()) };
        if moved == 0 {
            return Err(format!(
                "Windows could not rename the project item: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    #[cfg(not(windows))]
    {
        return Err("Project-tree rename is currently supported on Windows only".into());
    }

    Ok(target_relative)
}

#[tauri::command]
pub fn delete_project_path(
    project_id: String,
    relative_path: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let project = project_by_id(&state, &project_id)?;
    let (root, target) = resolve_mutable_project_path(&project, &relative_path)?;
    let latest_root = verify_registered_root(Path::new(&project.path))?;
    let latest_target = resolve_project_path(&latest_root, &relative_path, false)?;
    if latest_root != root || latest_target != target || is_link_or_reparse_point(&latest_target)? {
        return Err("The project item changed while it was being deleted. Refresh the project and try again.".into());
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::{
            SHFileOperationW, SHFILEOPSTRUCTW, FO_DELETE, FOF_ALLOWUNDO, FOF_WANTNUKEWARNING,
        };

        // SHFileOperationW expects a double-NUL-terminated path list. ALLOWUNDO
        // sends the item to the Recycle Bin; WANTNUKEWARNING surfaces Windows'
        // warning if recycling is unavailable instead of silently hiding that fallback.
        let mut source_wide: Vec<u16> = target.as_os_str().encode_wide().collect();
        let extended_prefix = [92u16, 92, 63, 92];
        let extended_unc_prefix = [92u16, 92, 63, 92, 85, 78, 67, 92];
        if source_wide.starts_with(&extended_unc_prefix) {
            let mut normalized = vec![92u16, 92];
            normalized.extend_from_slice(&source_wide[extended_unc_prefix.len()..]);
            source_wide = normalized;
        } else if source_wide.starts_with(&extended_prefix) {
            source_wide = source_wide[extended_prefix.len()..].to_vec();
        }
        if source_wide.len() >= 260 {
            return Err("This path is longer than the Windows Recycle Bin shell API supports. Shorten the project path and try again.".into());
        }
        source_wide.extend([0, 0]);
        let mut operation: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
        operation.wFunc = FO_DELETE;
        operation.pFrom = source_wide.as_ptr();
        operation.fFlags = (FOF_ALLOWUNDO | FOF_WANTNUKEWARNING) as u16;
        let result = unsafe { SHFileOperationW(&mut operation) };
        if result != 0 {
            return Err(format!(
                "Windows could not move the project item to the Recycle Bin (code {result})"
            ));
        }
        if operation.fAnyOperationsAborted != 0 {
            return Err("Moving the project item to the Recycle Bin was cancelled".into());
        }
        if fs::symlink_metadata(&target).is_ok() {
            return Err("Windows did not remove the project item".into());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err("Project-tree deletion is currently supported on Windows only".into())
    }
}

#[tauri::command]
pub fn read_project_file(
    project_id: String,
    relative_path: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let project = project_by_id(&state, &project_id)?;
    let root = verify_registered_root(Path::new(&project.path))?;
    let relative = Path::new(&relative_path);
    reject_sensitive_project_file(relative)?;
    let target = resolve_project_path(&root, &relative_path, false)?;
    let metadata = fs::metadata(&target).map_err(|error| format!("Could not read project file: {error}"))?;
    if !metadata.is_file() {
        return Err("Only text files can be opened in the editor".into());
    }
    if metadata.len() > MAX_TEXT_FILE_BYTES {
        return Err("This file is larger than the 2 MB editor limit".into());
    }
    fs::read_to_string(target).map_err(|error| {
        if error.kind() == std::io::ErrorKind::InvalidData {
            "This file is binary or is not valid UTF-8".into()
        } else {
            format!("Could not read project file: {error}")
        }
    })
}

#[tauri::command]
pub fn write_project_file(
    project_id: String,
    relative_path: String,
    content: String,
    expected_content: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if content.len() as u64 > MAX_TEXT_FILE_BYTES {
        return Err("The editor save exceeds the 2 MB file limit".into());
    }
    if expected_content.len() as u64 > MAX_TEXT_FILE_BYTES {
        return Err("The saved editor baseline exceeds the 2 MB file limit".into());
    }
    let project = project_by_id(&state, &project_id)?;
    let root = verify_registered_root(Path::new(&project.path))?;
    let relative = Path::new(&relative_path);
    reject_sensitive_project_file(relative)?;
    let target = resolve_project_path(&root, &relative_path, true)?;
    if target.exists() && !fs::metadata(&target).map_err(|error| error.to_string())?.is_file() {
        return Err("Only regular files can be saved from the editor".into());
    }
    let parent = target
        .parent()
        .ok_or_else(|| "The file path has no parent folder".to_string())?;
    let temp_path = parent.join(format!(".relay-save-{}.tmp", Uuid::new_v4()));
    let write_result = (|| -> Result<(), String> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|error| format!("Could not prepare editor save: {error}"))?;
        file.write_all(content.as_bytes())
            .map_err(|error| format!("Could not write editor save: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("Could not finish editor save: {error}"))?;
        let verified_root = verify_registered_root(Path::new(&project.path))?;
        let current_target = resolve_project_path(&verified_root, &relative_path, false)?;
        if current_target != target || is_link_or_reparse_point(&current_target)? {
            return Err("The file path changed while saving. Reopen the file and try again.".into());
        }
        let metadata = fs::symlink_metadata(&current_target)
            .map_err(|error| format!("Could not inspect the current file before saving: {error}"))?;
        if !metadata.is_file() {
            return Err("Only regular files can be saved from the editor".into());
        }
        if metadata.len() > MAX_TEXT_FILE_BYTES {
            return Err("The current file grew beyond the 2 MB editor limit. Your editor changes were kept.".into());
        }
        let mut current_file = fs::File::open(&current_target)
            .map_err(|error| format!("Could not verify the current file before saving: {error}"))?;
        let mut current_content = Vec::new();
        let read_count = std::io::Read::by_ref(&mut current_file)
            .take(MAX_TEXT_FILE_BYTES + 1)
            .read_to_end(&mut current_content)
            .map_err(|error| format!("Could not verify the current file before saving: {error}"))?;
        if read_count as u64 > MAX_TEXT_FILE_BYTES {
            return Err("The current file grew beyond the 2 MB editor limit. Your editor changes were kept.".into());
        }
        if current_content.as_slice() != expected_content.as_bytes() {
            return Err(
                "The file changed on disk after it was opened, so the save was stopped. Your editor changes are still here; copy them, then close and reopen the tab to load the newer file.".into(),
            );
        }
        drop(current_file);
        let latest_root = verify_registered_root(Path::new(&project.path))?;
        let latest_target = resolve_project_path(&latest_root, &relative_path, false)?;
        if latest_target != target || is_link_or_reparse_point(&latest_target)? {
            return Err("The file path changed while saving. Reopen the file and try again.".into());
        }
        let _ = fs::symlink_metadata(&latest_target).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                "The file was removed after it was opened, so the save was stopped. Your editor changes are still here; copy them before closing the tab.".to_string()
            } else {
                format!("Could not inspect the current file before saving: {error}")
            }
        })?;
        replace_file_atomically(&temp_path, &target)
            .map_err(|error| format!("Could not replace project file: {error}"))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

#[tauri::command]
pub fn search_project(
    project_id: String,
    query: String,
    state: State<'_, AppState>,
) -> Result<SearchResult, String> {
    let needle = query.trim();
    if needle.is_empty() || needle.len() > 128 {
        return Err("Search text must contain 1 to 128 characters".into());
    }
    let project = project_by_id(&state, &project_id)?;
    let root = verify_registered_root(Path::new(&project.path))?;
    let mut results = Vec::new();
    let mut visited_files = 0usize;
    let mut scanned_bytes = 0u64;
    let mut truncated = false;
    search_tree(
        &root,
        &root,
        0,
        &needle.to_lowercase(),
        &mut visited_files,
        &mut scanned_bytes,
        &mut truncated,
        &mut results,
    );
    Ok(SearchResult {
        matches: results,
        scanned_files: visited_files,
        scanned_bytes,
        truncated,
    })
}

const MAX_SEARCH_BYTES: u64 = 128 * 1024 * 1024;

fn search_tree(
    root: &Path,
    current: &Path,
    depth: usize,
    needle_lower: &str,
    visited_files: &mut usize,
    scanned_bytes: &mut u64,
    truncated: &mut bool,
    results: &mut Vec<SearchMatch>,
) {
    if depth > 12 || results.len() >= 100 {
        if results.len() >= 100 {
            *truncated = true;
        }
        return;
    }
    if *visited_files >= 5_000 || *scanned_bytes >= MAX_SEARCH_BYTES {
        *truncated = true;
        return;
    }
    let Ok(read_dir) = fs::read_dir(current) else {
        return;
    };
    let mut children: Vec<_> = read_dir.filter_map(Result::ok).collect();
    children.sort_by_key(|entry| entry.file_name().to_string_lossy().to_lowercase());
    for entry in children {
        if *visited_files >= 5_000 || *scanned_bytes >= MAX_SEARCH_BYTES || results.len() >= 100 {
            *truncated = true;
            break;
        }
        let path = entry.path();
        if is_link_or_reparse_point(&path).unwrap_or(true) {
            continue;
        }
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        if should_hide_relative_path(relative) {
            continue;
        }
        if metadata.is_dir() {
            if output_directory_is_hidden(root, relative) {
                continue;
            }
            search_tree(
                root,
                &path,
                depth + 1,
                needle_lower,
                visited_files,
                scanned_bytes,
                truncated,
                results,
            );
            continue;
        }
        if !metadata.is_file() || metadata.len() > MAX_TEXT_FILE_BYTES {
            continue;
        }
        if (*scanned_bytes).saturating_add(metadata.len()) > MAX_SEARCH_BYTES {
            *truncated = true;
            return;
        }
        *visited_files += 1;
        let Ok(mut file) = fs::File::open(&path) else {
            continue;
        };
        let mut bytes = Vec::new();
        let Ok(read_count) = std::io::Read::by_ref(&mut file)
            .take(MAX_TEXT_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
        else {
            continue;
        };
        *scanned_bytes = (*scanned_bytes).saturating_add(read_count as u64);
        if read_count as u64 > MAX_TEXT_FILE_BYTES || *scanned_bytes > MAX_SEARCH_BYTES {
            *truncated = true;
            return;
        }
        let Ok(contents) = String::from_utf8(bytes) else {
            continue;
        };
        let relative_text = relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        for (index, line) in contents.lines().enumerate() {
            if line.to_lowercase().contains(needle_lower) {
                let mut preview: String = line.trim().chars().take(300).collect();
                if line.trim().chars().count() > 300 {
                    preview.push('…');
                }
                results.push(SearchMatch {
                    path: relative_text.clone(),
                    line_number: index + 1,
                    preview,
                });
                if results.len() >= 100 {
                    *truncated = true;
                    return;
                }
            }
        }
    }
}

#[tauri::command]
pub fn git_status(project_id: String, state: State<'_, AppState>) -> Result<GitStatus, String> {
    let project = project_by_id(&state, &project_id)?;
    let root = verify_registered_root(Path::new(&project.path))?;
    let output = Command::new("git")
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "status",
            "--short",
            "--branch",
            "--untracked-files=normal",
        ])
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .map_err(|error| format!("Could not start Git: {error}"))?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        if error.to_lowercase().contains("not a git repository") {
            return Ok(GitStatus {
                is_repository: false,
                branch: None,
                changes: Vec::new(),
            });
        }
        return Err(format!("Could not read Git status: {}", error.trim()));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut branch = None;
    let mut changes = Vec::new();
    for line in stdout.lines() {
        if let Some(value) = line.strip_prefix("## ") {
            branch = Some(value.to_string());
        } else if line.len() >= 4 {
            changes.push(GitChange {
                code: line[..2].trim().to_string(),
                path: line[3..].trim().to_string(),
            });
        }
    }
    Ok(GitStatus {
        is_repository: true,
        branch,
        changes,
    })
}

#[tauri::command]
pub fn git_diff(
    project_id: String,
    staged: Option<bool>,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let project = project_by_id(&state, &project_id)?;
    let root = verify_registered_root(Path::new(&project.path))?;
    let mut command = Command::new("git");
    command
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--unified=3",
        ])
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0");
    if staged.unwrap_or(false) {
        command.arg("--cached");
    }
    command.arg("--");
    const MAX_DIFF_BYTES: usize = 512 * 1024;
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Could not start Git: {error}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Could not read Git diff output".to_string())?;
    let mut output = Vec::new();
    let read_count = std::io::Read::by_ref(&mut stdout)
        .take((MAX_DIFF_BYTES + 1) as u64)
        .read_to_end(&mut output)
        .map_err(|error| format!("Could not read Git diff: {error}"))?;
    let truncated = read_count > MAX_DIFF_BYTES;
    if truncated {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|error| format!("Could not finish Git diff: {error}"))?;
    if !status.success() && !truncated {
        return Err("Could not read Git diff".into());
    }
    let text = String::from_utf8_lossy(&output[..output.len().min(MAX_DIFF_BYTES)]);
    if truncated {
        Ok(format!("{text}\n\n[Diff truncated at 512 KB]"))
    } else {
        Ok(text.into_owned())
    }
}

const MAX_AGENT_DIFF_BYTES: usize = 1024 * 1024;
const MAX_AGENT_TRACKED_DIFF_BYTES: usize = 768 * 1024;
const TRACKED_DIFF_NOTE_RESERVE_BYTES: usize = 1024;
const MAX_AGENT_PATH_LIST_BYTES: usize = 128 * 1024;
const MAX_UNTRACKED_FILE_BYTES: usize = 128 * 1024;
const MAX_UNTRACKED_FILES: usize = 128;
const MAX_AGENT_TRACKED_PATHS: usize = 500;
const AGENT_DIFF_TRUNCATION_MARKER: &[u8] = b"\n\n[Git diff truncated at 1 MiB]\n";

fn git_command_for_project(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_CONFIG")
        .env_remove("GIT_CONFIG_GLOBAL");
    command
}

fn bounded_git_diff_part(
    root: &Path,
    args: &[&str],
    max_bytes: usize,
) -> Result<(Vec<u8>, bool, bool), String> {
    let mut child = git_command_for_project(root)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Could not start Git for an agent review: {error}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Could not read Git diff for an agent review".to_string())?;
    let mut output = Vec::new();
    let read_count = std::io::Read::by_ref(&mut stdout)
        .take((max_bytes.saturating_add(1)) as u64)
        .read_to_end(&mut output)
        .map_err(|error| format!("Could not read Git diff for an agent review: {error}"))?;
    let truncated = read_count > max_bytes;
    if truncated {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|error| format!("Could not finish Git diff for an agent review: {error}"))?;
    if !status.success() && !truncated {
        return Ok((output, false, false));
    }
    output.truncate(max_bytes);
    Ok((output, truncated, true))
}

/// Validate a Git-reported project-relative path without following any link.
/// Missing suffixes are allowed for deleted files, while every existing
/// segment must remain an ordinary in-project path.
fn review_path_is_safe(root: &Path, relative: &str) -> bool {
    let relative_path = Path::new(relative);
    if relative_path.is_absolute() || reject_sensitive_project_file(relative_path).is_err() {
        return false;
    }
    let mut parts = Vec::new();
    for component in relative_path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    if parts.is_empty() {
        return false;
    }

    let mut cursor = root.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        cursor.push(part);
        match fs::symlink_metadata(&cursor) {
            Ok(metadata) => {
                if is_link_or_reparse_point(&cursor).unwrap_or(true) {
                    return false;
                }
                if index + 1 < parts.len() && !metadata.is_dir() {
                    return false;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Deleted files/directories still have reviewable Git content.
                return true;
            }
            Err(_) => return false,
        }
    }
    true
}

fn changed_project_paths(
    root: &Path,
    list_args: &[&str],
) -> Result<(Vec<String>, bool, bool), String> {
    let (raw_paths, list_truncated, succeeded) =
        bounded_git_diff_part(root, list_args, MAX_AGENT_PATH_LIST_BYTES)?;
    if !succeeded {
        return Ok((Vec::new(), list_truncated, false));
    }
    let mut entries = raw_paths.split(|byte| *byte == 0).collect::<Vec<_>>();
    if list_truncated && raw_paths.last() != Some(&0) {
        // Ignore the last path if its NUL-terminated record was cut off.
        entries.pop();
    }

    let mut paths = Vec::new();
    let mut truncated = list_truncated;
    for entry in entries {
        if entry.is_empty() {
            continue;
        }
        let Ok(path) = std::str::from_utf8(entry) else {
            truncated = true;
            continue;
        };
        if !review_path_is_safe(root, path) {
            truncated = true;
            continue;
        }
        if paths.len() >= MAX_AGENT_TRACKED_PATHS {
            truncated = true;
            break;
        }
        paths.push(path.to_string());
    }
    Ok((paths, truncated, true))
}

fn diff_contains_high_confidence_secret(diff: &[u8]) -> bool {
    let text = String::from_utf8_lossy(diff);
    let normalized = text
        .lines()
        .map(|line| match line.as_bytes().first() {
            Some(b'+') | Some(b'-') | Some(b' ') => &line[1..],
            _ => line,
        })
        .collect::<Vec<_>>()
        .join("\n");
    contains_high_confidence_secret(&normalized)
}

fn append_tracked_diff(
    output: &mut Vec<u8>,
    diff: &[u8],
    truncated: bool,
    secret_omission_written: &mut bool,
) {
    if diff_contains_high_confidence_secret(diff) {
        if !*secret_omission_written {
            const NOTE: &[u8] = b"\n[Tracked diff omitted because credential-like content was detected]\n";
            if output.len().saturating_add(NOTE.len()) <= MAX_AGENT_TRACKED_DIFF_BYTES {
                output.extend_from_slice(NOTE);
            }
            *secret_omission_written = true;
        }
        return;
    }

    let remaining = MAX_AGENT_TRACKED_DIFF_BYTES.saturating_sub(output.len());
    let marker: &[u8] = if truncated {
        AGENT_DIFF_TRUNCATION_MARKER
    } else {
        &[]
    };
    if diff.len().saturating_add(marker.len()) > remaining {
        let available = remaining.saturating_sub(AGENT_DIFF_TRUNCATION_MARKER.len());
        output.extend_from_slice(&diff[..diff.len().min(available)]);
        if remaining >= AGENT_DIFF_TRUNCATION_MARKER.len() {
            output.extend_from_slice(AGENT_DIFF_TRUNCATION_MARKER);
        }
    } else {
        output.extend_from_slice(diff);
        output.extend_from_slice(marker);
    }
}

fn append_tracked_path_limit_note(output: &mut Vec<u8>) {
    const NOTE: &[u8] = b"\n[Some tracked paths were omitted because of path, file-count, or path-list limits]\n";
    let remaining = MAX_AGENT_TRACKED_DIFF_BYTES.saturating_sub(output.len());
    if NOTE.len() <= remaining {
        output.extend_from_slice(NOTE);
    }
}

fn git_diff_for_paths(
    root: &Path,
    diff_prefix: &[&str],
    extra: &[&str],
    paths: &[String],
    max_bytes: usize,
) -> Result<(Vec<u8>, bool, bool), String> {
    if paths.is_empty() {
        return Ok((Vec::new(), false, true));
    }
    verify_registered_root(root)?;
    if paths.iter().any(|path| !review_path_is_safe(root, path)) {
        return Err("A tracked review path changed or became unsafe before diff capture".into());
    }
    let mut args = diff_prefix.to_vec();
    args.extend_from_slice(extra);
    args.push("--");
    args.extend(paths.iter().map(String::as_str));
    let result = bounded_git_diff_part(root, &args, max_bytes)?;
    verify_registered_root(root)?;
    if paths.iter().any(|path| !review_path_is_safe(root, path)) {
        return Err("A tracked review path changed or became unsafe during diff capture".into());
    }
    Ok(result)
}

fn append_untracked_text_diff(root: &Path, output: &mut Vec<u8>) {
    if output.len() >= MAX_AGENT_DIFF_BYTES {
        return;
    }
    let list_args = [
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "ls-files",
        "--others",
        "--exclude-standard",
        "-z",
    ];
    let remaining = MAX_AGENT_PATH_LIST_BYTES;
    let Ok((paths, paths_truncated, succeeded)) =
        bounded_git_diff_part(root, &list_args, remaining)
    else {
        return;
    };
    if !succeeded || paths.is_empty() {
        return;
    }

    let mut included = 0usize;
    let mut omitted = 0usize;
    let mut listed_paths = paths.split(|byte| *byte == 0).collect::<Vec<_>>();
    if paths_truncated && paths.last() != Some(&0) {
        // The final NUL-delimited path may be incomplete at the byte budget.
        listed_paths.pop();
    }
    for raw_path in listed_paths {
        if raw_path.is_empty() {
            continue;
        }
        if included >= MAX_UNTRACKED_FILES || output.len() >= MAX_AGENT_DIFF_BYTES {
            omitted += 1;
            continue;
        }
        let Ok(relative_path) = std::str::from_utf8(raw_path) else {
            omitted += 1;
            continue;
        };
        let relative = Path::new(relative_path);
        if should_hide_relative_path(relative) || reject_sensitive_project_file(relative).is_err() {
            omitted += 1;
            continue;
        }
        let Ok(absolute) = resolve_project_path(root, relative_path, false) else {
            omitted += 1;
            continue;
        };
        let Ok(metadata) = fs::symlink_metadata(&absolute) else {
            omitted += 1;
            continue;
        };
        if is_link_or_reparse_point(&absolute).unwrap_or(true)
            || !metadata.is_file()
            || metadata.len() > MAX_UNTRACKED_FILE_BYTES as u64
        {
            omitted += 1;
            continue;
        }
        let Ok(mut file) = fs::OpenOptions::new().read(true).open(&absolute) else {
            omitted += 1;
            continue;
        };
        if !file.metadata().map(|metadata| metadata.is_file()).unwrap_or(false)
            || !review_path_is_safe(root, relative_path)
        {
            omitted += 1;
            continue;
        }
        let mut file_bytes = Vec::new();
        if std::io::Read::by_ref(&mut file)
            .take((MAX_UNTRACKED_FILE_BYTES + 1) as u64)
            .read_to_end(&mut file_bytes)
            .is_err()
            || file_bytes.len() > MAX_UNTRACKED_FILE_BYTES
        {
            omitted += 1;
            continue;
        }
        if verify_registered_root(root).is_err() || !review_path_is_safe(root, relative_path) {
            omitted += 1;
            continue;
        }
        let Ok(contents) = String::from_utf8(file_bytes) else {
            // Binary and non-UTF-8 files do not belong in the review prompt.
            omitted += 1;
            continue;
        };
        if contains_high_confidence_secret(&contents) {
            omitted += 1;
            continue;
        }

        let escaped_path = format!("{relative_path:?}");
        let line_count = contents.lines().count();
        let mut section = format!(
            "diff --git a/{escaped_path} b/{escaped_path}\nnew file mode 100644\n--- /dev/null\n+++ b/{escaped_path}\n@@ -0,0 +1,{line_count} @@\n"
        );
        for line in contents.lines() {
            section.push('+');
            section.push_str(line);
            section.push('\n');
        }
        if !contents.is_empty() && !contents.ends_with('\n') {
            section.push_str("\\ No newline at end of file\n");
        }
        let section_bytes = section.as_bytes();
        let remaining = MAX_AGENT_DIFF_BYTES.saturating_sub(output.len());
        if section_bytes.len() > remaining {
            omitted += 1;
            break;
        }
        output.extend_from_slice(section_bytes);
        included += 1;
    }

    if paths_truncated || omitted > 0 {
        let note = "\n[Some untracked files were omitted from the review diff because of path, file-size, format, secret, or output limits]\n";
        let available = MAX_AGENT_DIFF_BYTES.saturating_sub(output.len());
        if note.len() <= available {
            output.extend_from_slice(note.as_bytes());
        }
    }
}

/// Capture the current working diff for a read-only review run. Tracked files
/// use Git's staged and unstaged diff relative to HEAD when available;
/// bounded untracked UTF-8 files are appended after secret/path filtering.
/// Fixed Git options and a 1 MiB cap apply before the provider sees the result.
pub(crate) fn git_diff_for_agent(
    state: &AppState,
    project_id: &str,
) -> Result<String, String> {
    let project = project_by_id(state, project_id)?;
    let root = verify_registered_root(Path::new(&project.path))?;
    let probe = git_command_for_project(&root)
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "rev-parse", "--is-inside-work-tree"])
        .output()
        .map_err(|error| format!("Could not check Git for an agent review: {error}"))?;
    if !probe.status.success() {
        return Ok("[No Git working diff is available because this project is not a Git repository.]".into());
    }

    let has_head = git_command_for_project(&root)
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "rev-parse",
            "--verify",
            "--quiet",
            "HEAD",
        ])
        .status()
        .map_err(|error| format!("Could not inspect the Git base for an agent review: {error}"))?
        .success();

    let diff_prefix = [
        "--literal-pathspecs",
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-renames",
        "--unified=80",
    ];
    let name_prefix = [
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "diff",
        "--no-renames",
        "--name-only",
        "-z",
    ];
    let mut output = Vec::new();
    let mut tracked_paths_omitted = false;
    let mut secret_omission_written = false;

    if has_head {
        // Check the base reference separately. A failure from `git diff HEAD`
        // must not be silently treated as an unborn repository.
        let mut list_args = name_prefix.to_vec();
        list_args.extend(["HEAD", "--"]);
        let (paths, paths_truncated, listed) = changed_project_paths(&root, &list_args)?;
        if !listed {
            return Err("Could not list changed project paths for an agent review".into());
        }
        tracked_paths_omitted |= paths_truncated;
        if !paths.is_empty() {
            let remaining = MAX_AGENT_TRACKED_DIFF_BYTES
                .saturating_sub(output.len())
                .saturating_sub(AGENT_DIFF_TRUNCATION_MARKER.len())
                .saturating_sub(TRACKED_DIFF_NOTE_RESERVE_BYTES);
            let (part, part_truncated, succeeded) =
                git_diff_for_paths(&root, &diff_prefix, &["HEAD"], &paths, remaining)?;
            if !succeeded {
                return Err("Could not capture the filtered project diff for an agent review".into());
            }
            append_tracked_diff(
                &mut output,
                &part,
                part_truncated,
                &mut secret_omission_written,
            );
        }
    } else {
        // An unborn repository has no HEAD. Get staged and worktree path lists
        // separately, applying the same path checks before either diff call.
        for staged in [true, false] {
            let mut list_args = name_prefix.to_vec();
            if staged {
                list_args.push("--cached");
            }
            list_args.push("--");
            let (paths, paths_truncated, listed) = changed_project_paths(&root, &list_args)?;
            if !listed {
                return Err("Could not list changed project paths for an agent review".into());
            }
            tracked_paths_omitted |= paths_truncated;
            if paths.is_empty() {
                continue;
            }
            let remaining = MAX_AGENT_TRACKED_DIFF_BYTES
                .saturating_sub(output.len())
                .saturating_sub(AGENT_DIFF_TRUNCATION_MARKER.len())
                .saturating_sub(TRACKED_DIFF_NOTE_RESERVE_BYTES);
            let extra = if staged { &["--cached"][..] } else { &[][..] };
            let (part, part_truncated, succeeded) =
                git_diff_for_paths(&root, &diff_prefix, extra, &paths, remaining)?;
            if !succeeded {
                return Err("Could not capture the filtered project diff for an agent review".into());
            }
            append_tracked_diff(
                &mut output,
                &part,
                part_truncated,
                &mut secret_omission_written,
            );
        }
    }

    if tracked_paths_omitted {
        append_tracked_path_limit_note(&mut output);
    }

    append_untracked_text_diff(&root, &mut output);
    if output.is_empty() {
        return Ok("[No tracked or untracked text changes were found in the Git working tree.]".into());
    }
    if output.len() > MAX_AGENT_DIFF_BYTES {
        output.truncate(MAX_AGENT_DIFF_BYTES);
    }
    let mut text = String::from_utf8_lossy(&output).into_owned();
    if text.len() > MAX_AGENT_DIFF_BYTES {
        let mut end = MAX_AGENT_DIFF_BYTES.saturating_sub(AGENT_DIFF_TRUNCATION_MARKER.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str(std::str::from_utf8(AGENT_DIFF_TRUNCATION_MARKER).unwrap_or("\n[Diff truncated]\n"));
    }
    Ok(text)
}

pub(crate) fn project_for_memory(state: &AppState, project_id: &str) -> Result<Project, String> {
    project_by_id(state, project_id)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_item_name_validation_rejects_paths_and_unsafe_names() {
        assert!(validate_project_item_name("renamed.rs").is_ok());
        assert!(validate_project_item_name("../outside").is_err());
        assert!(validate_project_item_name("src\\main.rs").is_err());
        assert!(validate_project_item_name("bad:name").is_err());
        assert!(validate_project_item_name("trailing.").is_err());
        assert!(validate_project_item_name("CON.txt").is_err());
        assert!(validate_project_item_name("COM¹").is_err());
    }

    #[test]
    fn project_tree_hides_root_git_and_sensitive_files() {
        let root = std::env::temp_dir().join(format!("relay-tree-{}", Uuid::new_v4()));
        fs::create_dir_all(root.join(".git")).expect("create git folder");
        fs::create_dir_all(root.join("src")).expect("create source folder");
        fs::write(root.join(".git/config"), "private git data").expect("write git fixture");
        fs::write(root.join(".env"), "API_KEY=secret").expect("write secret fixture");
        fs::write(root.join("src/main.rs"), "fn main() {}\\n").expect("write source fixture");
        let mut entries = Vec::new();
        let result = collect_tree(&root, &root, 1, 4, &mut entries);
        let _ = fs::remove_dir_all(&root);
        result.expect("collect safe project tree");
        let paths: Vec<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
        assert!(paths.contains(&"src"));
        assert!(paths.contains(&"src/main.rs"));
        assert!(!paths.iter().any(|path| path.starts_with(".git")));
        assert!(!paths.contains(&".env"));
    }

    #[test]
    fn output_folders_hide_only_when_git_ignores_them() {
        let root = fs::canonicalize(std::env::temp_dir())
            .expect("canonicalize temp dir")
            .join(format!("relay-output-{}", Uuid::new_v4()));
        fs::create_dir_all(root.join("build")).expect("create ignored output");
        fs::create_dir_all(root.join("src/build")).expect("create source build folder");
        fs::write(root.join(".gitignore"), "/build/\n").expect("write gitignore");
        fs::write(root.join("build/out.js"), "generated").expect("write output");
        fs::write(root.join("src/build/index.ts"), "export {}\n").expect("write source");
        let initialized = git_command_for_project(&root)
            .args(["init", "-q"])
            .status()
            .is_ok_and(|status| status.success());
        let mut entries = Vec::new();
        let result = collect_tree(&root, &root, 1, 4, &mut entries);
        let _ = fs::remove_dir_all(&root);
        if !initialized {
            return;
        }
        result.expect("collect project tree");
        let paths: Vec<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
        assert!(paths.contains(&"src/build/index.ts"));
        assert!(!paths.iter().any(|path| path.starts_with("build")));
    }
}

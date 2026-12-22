use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};
use uuid::Uuid;

use crate::projects::project_for_memory;
use crate::security::verify_registered_root;
use crate::state::AppState;

#[cfg(windows)]
fn shell_working_directory(path: &Path) -> PathBuf {
    let Some(value) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(rest) = value.strip_prefix("\\\\?\\UNC\\") {
        PathBuf::from(format!("\\\\{rest}"))
    } else if let Some(rest) = value.strip_prefix("\\\\?\\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

#[cfg(not(windows))]
fn shell_working_directory(path: &Path) -> PathBuf {
    path.to_path_buf()
}

type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;
type SharedMaster = Arc<Mutex<Box<dyn MasterPty + Send>>>;
type SharedChild = Arc<Mutex<Box<dyn Child + Send>>>;

struct TerminalSession {
    writer: SharedWriter,
    master: SharedMaster,
    child: SharedChild,
}

#[derive(Default)]
pub struct TerminalSessions {
    sessions: Mutex<HashMap<String, TerminalSession>>,
}

impl Drop for TerminalSessions {
    fn drop(&mut self) {
        if let Ok(sessions) = self.sessions.get_mut() {
            for session in sessions.values() {
                if let Ok(mut child) = session.child.lock() {
                    let _ = child.kill();
                }
            }
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TerminalOutput {
    session_id: String,
    data: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TerminalExit {
    session_id: String,
    exit_code: Option<u32>,
}

fn session_map(
    sessions: &TerminalSessions,
) -> Result<std::sync::MutexGuard<'_, HashMap<String, TerminalSession>>, String> {
    sessions
        .sessions
        .lock()
        .map_err(|_| "Terminal session manager is unavailable".to_string())
}

const MAX_TERMINAL_SESSIONS: usize = 8;

/// Split off the longest valid UTF-8 prefix of `pending` and return it as text.
/// An incomplete trailing character stays in `pending`; genuinely invalid bytes
/// become replacement characters.
fn take_complete_utf8(pending: &mut Vec<u8>) -> String {
    let mut output = String::new();
    loop {
        match std::str::from_utf8(pending) {
            Ok(text) => {
                output.push_str(text);
                pending.clear();
                return output;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                output.push_str(std::str::from_utf8(&pending[..valid]).unwrap_or_default());
                match error.error_len() {
                    Some(bad) => {
                        output.push('\u{FFFD}');
                        pending.drain(..valid + bad);
                    }
                    None => {
                        pending.drain(..valid);
                        return output;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::take_complete_utf8;

    #[test]
    fn split_multibyte_characters_are_not_corrupted() {
        let bytes = "aé😀".as_bytes().to_vec();
        let mut pending = bytes[..2].to_vec(); // 'a' + first byte of 'é'
        assert_eq!(take_complete_utf8(&mut pending), "a");
        pending.extend_from_slice(&bytes[2..]);
        assert_eq!(take_complete_utf8(&mut pending), "é😀");
        assert!(pending.is_empty());
        let mut bad = vec![0xFF, b'x'];
        assert_eq!(take_complete_utf8(&mut bad), "\u{FFFD}x");
    }
}

#[tauri::command]
pub fn start_terminal(
    project_id: String,
    cols: Option<u16>,
    rows: Option<u16>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let project = project_for_memory(&state, &project_id)?;
    let root = verify_registered_root(Path::new(&project.path))?;
    if session_map(&state.terminals)?.len() >= MAX_TERMINAL_SESSIONS {
        return Err("Too many terminals are open. Close one before starting another.".into());
    }
    let system = native_pty_system();
    let size = PtySize {
        rows: rows.unwrap_or(24).clamp(5, 200),
        cols: cols.unwrap_or(100).clamp(20, 400),
        pixel_width: 0,
        pixel_height: 0,
    };
    let pair = system
        .openpty(size)
        .map_err(|error| format!("Could not create terminal: {error}"))?;

    // This shell is chosen by the local platform and user environment. The UI
    // supplies only the project ID and terminal size, never an executable.
    let mut command = CommandBuilder::new_default_prog();
    command.cwd(shell_working_directory(&root));
    command.env("TERM", "xterm-256color");
    let child = pair
        .slave
        .spawn_command(command)
        .map_err(|error| format!("Could not start the system shell: {error}"))?;
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|error| format!("Could not read terminal output: {error}"))?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|error| format!("Could not write to terminal: {error}"))?;
    let session_id = Uuid::new_v4().to_string();
    let shared_master: SharedMaster = Arc::new(Mutex::new(pair.master));
    let shared_writer: SharedWriter = Arc::new(Mutex::new(writer));
    let shared_child: SharedChild = Arc::new(Mutex::new(child));

    session_map(&state.terminals)?.insert(
        session_id.clone(),
        TerminalSession {
            writer: Arc::clone(&shared_writer),
            master: Arc::clone(&shared_master),
            child: Arc::clone(&shared_child),
        },
    );

    let event_app = app.clone();
    let event_session_id = session_id.clone();
    thread::spawn(move || {
        let mut reader = reader;
        let mut buffer = [0u8; 8 * 1024];
        // Bytes of a multi-byte character cut off at the end of a read are kept
        // for the next read instead of being turned into replacement characters.
        let mut pending: Vec<u8> = Vec::new();
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    pending.extend_from_slice(&buffer[..count]);
                    let data = take_complete_utf8(&mut pending);
                    if data.is_empty() {
                        continue;
                    }
                    let event = TerminalOutput {
                        session_id: event_session_id.clone(),
                        data,
                    };
                    let _ = event_app.emit_to("main", "terminal://output", event);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let exit_code = shared_child
            .lock()
            .ok()
            .and_then(|mut child| child.wait().ok().map(|status| status.exit_code()));
        let _ = event_app.emit_to(
            "main",
            "terminal://exit",
            TerminalExit {
                session_id: event_session_id,
                exit_code,
            },
        );
    });

    Ok(session_id)
}

#[tauri::command]
pub fn write_terminal(
    session_id: String,
    data: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if data.len() > 8 * 1024 {
        return Err("Terminal input must be under 8 KB per write".into());
    }
    let sessions = session_map(&state.terminals)?;
    let session = sessions
        .get(&session_id)
        .ok_or_else(|| "Terminal session was not found".to_string())?;
    let mut writer = session
        .writer
        .lock()
        .map_err(|_| "Terminal input stream is unavailable".to_string())?;
    writer
        .write_all(data.as_bytes())
        .and_then(|_| writer.flush())
        .map_err(|error| format!("Could not send terminal input: {error}"))
}

#[tauri::command]
pub fn resize_terminal(
    session_id: String,
    cols: u16,
    rows: u16,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let sessions = session_map(&state.terminals)?;
    let session = sessions
        .get(&session_id)
        .ok_or_else(|| "Terminal session was not found".to_string())?;
    let master = session
        .master
        .lock()
        .map_err(|_| "Terminal display is unavailable".to_string())?;
    master
        .resize(PtySize {
            rows: rows.clamp(5, 200),
            cols: cols.clamp(20, 400),
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|error| format!("Could not resize terminal: {error}"))
}

#[tauri::command]
pub fn close_terminal(session_id: String, state: State<'_, AppState>) -> Result<(), String> {
    let session = session_map(&state.terminals)?
        .remove(&session_id)
        .ok_or_else(|| "Terminal session was not found".to_string())?;
    let mut child = session
        .child
        .lock()
        .map_err(|_| "Terminal process is unavailable".to_string())?;
    child
        .kill()
        .map_err(|error| format!("Could not close terminal process: {error}"))
}

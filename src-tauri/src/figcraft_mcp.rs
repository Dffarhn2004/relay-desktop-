//! Project-scoped FigCraft MCP client.
//!
//! `installed` means only that the CLI can be resolved. `connected` is true
//! only after rmcp completes the initialize handshake and bounded `tools/list`
//! and Relay stores the still-running client. The session is closed explicitly
//! by `disconnect_figcraft` or `disconnect_all_figcraft`.

use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rmcp::model::CallToolRequestParams;
use rmcp::service::RunningService;
use rmcp::transport::TokioChildProcess;
use rmcp::{RoleClient, ServiceExt};
use rusqlite::OptionalExtension;
use serde::Serialize;
use serde_json::{Map, Value};
use tauri::State;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;

use crate::projects::project_for_memory;
use crate::security::{is_excluded_root, resolve_project_path, verify_registered_root};
use crate::state::AppState;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TOOL_PAGES: usize = 8;
const MAX_TOOLS: usize = 100;
const MAX_TOOL_SCHEMA_BYTES: usize = 24 * 1024;
const MAX_TOOL_DESCRIPTION_BYTES: usize = 2 * 1024;
const MAX_LIST_RESPONSE_BYTES: usize = 768 * 1024;
const MAX_ARGUMENT_BYTES: usize = 128 * 1024;
// FigCraft documents MCP responses up to 8 MiB; keep margin for JSON/Tauri
// framing while allowing real rendered previews to pass through.
const MAX_RESULT_BYTES: usize = 7 * 1024 * 1024;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FigCraftMcpStatus {
    /// True when a configured executable or the official CLI on PATH resolves.
    /// This alone does not imply a working MCP endpoint.
    pub installed: bool,
    pub executable_name: Option<String>,
    /// True only while a session whose initialize handshake and tool list both
    /// completed successfully remains open in Relay.
    pub handshake_verified: bool,
    /// True only while Relay retains the live MCP client process.
    pub connected: bool,
    pub tools_available: usize,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FigCraftMcpTool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
    pub schema_truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FigCraftMcpToolList {
    pub handshake_verified: bool,
    pub connected: bool,
    pub tools: Vec<FigCraftMcpTool>,
    pub truncated: bool,
    pub message: String,
}

#[derive(Debug, Clone)]
struct ScopedRoots {
    project_root: PathBuf,
    read_root: PathBuf,
    write_root: PathBuf,
}

struct ConnectedSession {
    executable: PathBuf,
    roots: ScopedRoots,
    client: RunningService<RoleClient, ()>,
    tools_available: usize,
}

static FIGCRAFT_SESSIONS: OnceLock<AsyncMutex<HashMap<String, ConnectedSession>>> = OnceLock::new();

fn sessions() -> &'static AsyncMutex<HashMap<String, ConnectedSession>> {
    FIGCRAFT_SESSIONS.get_or_init(|| AsyncMutex::new(HashMap::new()))
}

async fn close_client(client: &mut RunningService<RoleClient, ()>) {
    let _ = timeout(CLOSE_TIMEOUT, client.close()).await;
}

fn session_is_alive(client: &RunningService<RoleClient, ()>) -> bool {
    !client.is_closed() && !client.is_transport_closed()
}

fn resolve_cli_for_state(
    state: &AppState,
    executable_path: Option<&str>,
) -> Result<PathBuf, String> {
    let path = crate::providers::resolve_figcraft_executable(state, executable_path)?
        .canonicalize()
        .map_err(|error| format!("Could not resolve the FigCraft CLI executable: {error}"))?;
    if !path.is_file() {
        return Err("FigCraft CLI path must be a regular file".into());
    }
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    if matches!(extension.as_deref(), Some("cmd" | "bat")) {
        return Err("FigCraft MCP stdio requires the native CLI executable; .cmd and .bat wrappers are not launched through a shell".into());
    }
    Ok(path)
}

fn save_cli_override(state: &AppState, executable: &Path) -> Result<(), String> {
    let canonical_path = executable.to_string_lossy().to_string();
    let db = state.lock_db()?;
    db.execute(
        "INSERT INTO app_settings(key, value) VALUES ('figcraft_executable', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [&canonical_path],
    )
    .map_err(|error| format!("Could not save the FigCraft CLI selection: {error}"))?;
    Ok(())
}

fn executable_name(path: &Path) -> Option<String> {
    path.file_name().map(|name| name.to_string_lossy().to_string())
}

fn safe_relative_root(project_root: &Path, relative: &str) -> Result<PathBuf, String> {
    if relative.len() > 4096 {
        return Err("The saved FigCraft root is too long".into());
    }
    let root = if relative.trim() == "." {
        return Err("FigCraft roots cannot be the whole project. Reconnect to use the design folder.".into());
    } else {
        if is_excluded_root(Path::new(relative)) {
            return Err("FigCraft roots cannot include secret or generated folders".into());
        }
        resolve_project_path(project_root, relative, false)?
    };
    if !root.is_dir() {
        return Err("FigCraft read and write roots must be existing folders".into());
    }
    let canonical = root
        .canonicalize()
        .map_err(|error| format!("Could not resolve FigCraft project root: {error}"))?;
    if !canonical.starts_with(project_root) {
        return Err("FigCraft roots must stay inside the active project".into());
    }
    Ok(canonical)
}

fn scoped_roots(state: &AppState, project_id: &str) -> Result<ScopedRoots, String> {
    let project = project_for_memory(state, project_id)?;
    let project_root = verify_registered_root(Path::new(&project.path))?;
    let configured: Option<(String, String)> = {
        let db = state.lock_db()?;
        db.query_row(
            "SELECT read_root, write_root FROM figcraft_roots WHERE project_id = ?1",
            [project_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("Could not read FigCraft project roots: {error}"))?
    };
    let (read_relative, write_relative) = configured
        .ok_or_else(|| "Configure FigCraft read and write roots for this project first".to_string())?;

    // Resolve again at launch time. Stored settings may have become stale or
    // been edited outside Relay since they were saved.
    let read_root = safe_relative_root(&project_root, &read_relative)?;
    let write_root = safe_relative_root(&project_root, &write_relative)?;
    Ok(ScopedRoots {
        project_root,
        read_root,
        write_root,
    })
}

fn figcraft_mcp_args(roots: &ScopedRoots) -> Vec<std::ffi::OsString> {
    vec![
        "mcp".into(),
        "--headless".into(),
        "--automation-read-root".into(),
        roots.read_root.clone().into_os_string(),
        "--automation-write-root".into(),
        roots.write_root.clone().into_os_string(),
    ]
}

fn command_for_figcraft(executable: &Path, roots: &ScopedRoots) -> Command {
    let mut command = Command::new(executable);
    command
        .args(figcraft_mcp_args(roots))
        .current_dir(&roots.project_root)
        .kill_on_drop(true);

    // The MCP service is local and is not an inference provider. Start from a
    // clean environment so model/API credentials and arbitrary shell settings
    // do not flow into it. Keep only OS, runtime, and GUI-routing basics.
    command.env_clear();
    for (key, value) in figcraft_env() {
        command.env(key, value);
    }
    command
}

fn figcraft_env() -> Vec<(&'static str, std::ffi::OsString)> {
    [
        "PATH",
        "HOME",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "APPDATA",
        "LOCALAPPDATA",
        "PROGRAMDATA",
        "SYSTEMROOT",
        "WINDIR",
        "TEMP",
        "TMP",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "DBUS_SESSION_BUS_ADDRESS",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "LC_MESSAGES",
        "USER",
        "USERNAME",
    ]
    .into_iter()
    .filter_map(|key| env::var_os(key).map(|value| (key, value)))
    .collect()
}

/// FigCraft MCP launch details handed to a provider for an approved Design
/// task, so the agent drives FigCraft's tools itself. FigCraft enforces the
/// same project-scoped read and write roots as Relay's own session.
pub(crate) struct DesignAgentFigcraft {
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub write_root: PathBuf,
    pub document_path: PathBuf,
    pub preview_path: PathBuf,
}

fn design_artifact_stem(item_id: &str) -> Result<String, String> {
    if item_id.is_empty()
        || item_id.len() > 64
        || !item_id.chars().all(|character| character.is_ascii_alphanumeric() || character == '-')
    {
        return Err("This design task has an invalid identifier".into());
    }
    Ok(format!("relay-design-{item_id}"))
}

fn design_document_path(roots: &ScopedRoots, item_id: &str) -> Result<PathBuf, String> {
    Ok(roots.write_root.join(format!("{}.figcraft", design_artifact_stem(item_id)?)))
}

pub(crate) fn design_agent_figcraft(
    state: &AppState,
    project_id: &str,
    item_id: &str,
) -> Result<DesignAgentFigcraft, String> {
    let executable = resolve_cli_for_state(state, None)?;
    crate::providers::ensure_default_figcraft_roots(state, project_id)?;
    let roots = scoped_roots(state, project_id)?;
    verify_registered_root(&roots.project_root)?;
    let document_path = design_document_path(&roots, item_id)?;
    let preview_path = document_path.with_extension("png");
    Ok(DesignAgentFigcraft {
        executable,
        args: figcraft_mcp_args(&roots)
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect(),
        env: figcraft_env()
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string_lossy().into_owned()))
            .collect(),
        write_root: roots.write_root,
        document_path,
        preview_path,
    })
}

async fn start_session(
    executable: &Path,
    roots: &ScopedRoots,
) -> Result<RunningService<RoleClient, ()>, String> {
    let (transport, stderr) = TokioChildProcess::builder(command_for_figcraft(executable, roots))
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("Could not start FigCraft MCP: {error}"))?;
    let captured_stderr = Arc::new(AsyncMutex::new(Vec::new()));
    let stderr_reader = stderr.map(|mut stderr| {
        let captured = Arc::clone(&captured_stderr);
        tokio::spawn(async move {
            let mut chunk = [0u8; 1024];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        let mut output = captured.lock().await;
                        output.extend_from_slice(&chunk[..read]);
                        if output.len() > 8192 {
                            let overflow = output.len() - 8192;
                            output.drain(..overflow);
                        }
                    }
                }
            }
        })
    });

    match timeout(HANDSHAKE_TIMEOUT, ().serve(transport)).await {
        Ok(Ok(service)) => Ok(service),
        Ok(Err(error)) => Err(handshake_error(
            format!("FigCraft MCP handshake failed: {error}"),
            captured_stderr,
            stderr_reader,
        )
        .await),
        Err(_) => Err(handshake_error(
            "FigCraft MCP did not complete its handshake in time".into(),
            captured_stderr,
            stderr_reader,
        )
        .await),
    }
}

async fn handshake_error(
    message: String,
    captured_stderr: Arc<AsyncMutex<Vec<u8>>>,
    stderr_reader: Option<tokio::task::JoinHandle<()>>,
) -> String {
    if let Some(reader) = stderr_reader {
        let _ = timeout(Duration::from_millis(300), reader).await;
    }
    let captured = captured_stderr.lock().await;
    let diagnostic = String::from_utf8_lossy(&captured);
    let diagnostic: String = diagnostic
        .chars()
        .filter(|character| !character.is_control() || matches!(*character, '\n' | '\t'))
        .take(2048)
        .collect();
    let diagnostic = diagnostic.trim();
    if diagnostic.is_empty() {
        message
    } else {
        format!("{message}. FigCraft CLI: {diagnostic}")
    }
}

fn bounded_text(value: Option<&str>, max_bytes: usize) -> Option<String> {
    value.map(|text| {
        if text.len() <= max_bytes {
            return text.to_string();
        }
        let mut end = max_bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text[..end].to_string()
    })
}

fn bounded_tools(tools: Vec<rmcp::model::Tool>) -> Result<(Vec<FigCraftMcpTool>, bool), String> {
    let mut output = Vec::with_capacity(tools.len().min(MAX_TOOLS));
    let mut truncated = tools.len() > MAX_TOOLS;

    for tool in tools.into_iter().take(MAX_TOOLS) {
        let schema = serde_json::to_value(tool.input_schema.as_ref())
            .map_err(|error| format!("Could not read a FigCraft tool schema: {error}"))?;
        let schema_bytes = serde_json::to_vec(&schema)
            .map_err(|error| format!("Could not bound a FigCraft tool schema: {error}"))?;
        let schema_truncated = schema_bytes.len() > MAX_TOOL_SCHEMA_BYTES;
        if schema_truncated {
            truncated = true;
        }
        let input_schema = if schema_truncated { None } else { Some(schema) };
        output.push(FigCraftMcpTool {
            name: tool.name.to_string(),
            description: bounded_text(tool.description.as_deref(), MAX_TOOL_DESCRIPTION_BYTES),
            input_schema,
            schema_truncated,
        });
    }

    let mut serialized = serde_json::to_vec(&output)
        .map_err(|error| format!("Could not encode the FigCraft tool list: {error}"))?;
    while serialized.len() > MAX_LIST_RESPONSE_BYTES && !output.is_empty() {
        output.pop();
        truncated = true;
        serialized = serde_json::to_vec(&output)
            .map_err(|error| format!("Could not encode the FigCraft tool list: {error}"))?;
    }
    Ok((output, truncated))
}

async fn fetch_tools(client: &RunningService<RoleClient, ()>) -> Result<Vec<rmcp::model::Tool>, String> {
    fetch_tools_from_peer(client.peer()).await
}

async fn sessions_lock_remove(project_id: &str) -> Option<ConnectedSession> {
    sessions().lock().await.remove(project_id)
}

async fn fetch_tools_from_peer(
    peer: &rmcp::service::Peer<RoleClient>,
) -> Result<Vec<rmcp::model::Tool>, String> {
    let merged = timeout(
        REQUEST_TIMEOUT,
        peer.list_all_tools_with_max_pages(MAX_TOOL_PAGES),
    )
    .await
    .map_err(|_| "FigCraft MCP tool discovery timed out".to_string())?
    .map_err(|error| format!("FigCraft MCP tool discovery failed: {error}"))?;
    Ok(merged.items)
}

/// Detect the CLI only. `installed` does not mean the MCP endpoint is connected.
#[tauri::command]
pub fn get_figcraft_mcp_status(state: State<'_, AppState>) -> FigCraftMcpStatus {
    let path = resolve_cli_for_state(&state, None).ok();
    let Some(path) = path else {
        return FigCraftMcpStatus {
            installed: false,
            executable_name: None,
            handshake_verified: false,
            connected: false,
            tools_available: 0,
            message: "FigCraft CLI could not be resolved from settings or PATH".into(),
        };
    };
    FigCraftMcpStatus {
        installed: true,
        executable_name: executable_name(&path),
        handshake_verified: false,
        connected: false,
        tools_available: 0,
        message: "CLI detected. Check a project's configured roots to verify the MCP endpoint.".into(),
    }
}

#[tauri::command]
pub async fn connect_figcraft(
    project_id: String,
    executable_path: Option<String>,
    state: State<'_, AppState>,
) -> Result<FigCraftMcpStatus, String> {
    let executable = resolve_cli_for_state(&state, executable_path.as_deref())?;
    crate::providers::ensure_default_figcraft_roots(&state, &project_id)?;
    let roots = scoped_roots(&state, &project_id)?;
    // Recheck the project folder immediately before passing its roots to the
    // child process. The path is still subject to normal filesystem TOCTOU.
    verify_registered_root(&roots.project_root)?;

    let mut sessions = sessions().lock().await;
    if let Some(existing) = sessions.get(&project_id) {
        if session_is_alive(&existing.client)
            && existing.executable == executable
            && roots_equal(&existing.roots, &roots)
        {
            if executable_path.is_some() {
                save_cli_override(&state, &executable)?;
            }
            return Ok(FigCraftMcpStatus {
                installed: true,
                executable_name: executable_name(&executable),
                handshake_verified: true,
                connected: true,
                tools_available: existing.tools_available,
                message: "FigCraft MCP is connected in headless mode for this project's configured read and write roots.".into(),
            });
        }
    }
    if let Some(mut old) = sessions.remove(&project_id) {
        close_client(&mut old.client).await;
    }

    let mut client = start_session(&executable, &roots).await?;
    let tools = match fetch_tools(&client).await {
        Ok(tools) => tools,
        Err(error) => {
            close_client(&mut client).await;
            return Err(error);
        }
    };
    let tools_available = tools.len();
    if executable_path.is_some() {
        if let Err(error) = save_cli_override(&state, &executable) {
            close_client(&mut client).await;
            return Err(error);
        }
    }
    sessions.insert(
        project_id,
        ConnectedSession {
            executable: executable.clone(),
            roots,
            client,
            tools_available,
        },
    );
    Ok(FigCraftMcpStatus {
        installed: true,
        executable_name: executable_name(&executable),
        handshake_verified: true,
        connected: true,
        tools_available,
        message: "FigCraft MCP handshake and tool discovery succeeded in headless mode with this project's configured roots.".into(),
    })
}

fn roots_equal(left: &ScopedRoots, right: &ScopedRoots) -> bool {
    left.project_root == right.project_root
        && left.read_root == right.read_root
        && left.write_root == right.write_root
}

#[tauri::command]
pub async fn disconnect_figcraft(
    project_id: String,
    state: State<'_, AppState>,
) -> Result<FigCraftMcpStatus, String> {
    let mut sessions = sessions().lock().await;
    if let Some(mut session) = sessions.remove(&project_id) {
        close_client(&mut session.client).await;
    }
    let detected = resolve_cli_for_state(&state, None).ok();
    Ok(FigCraftMcpStatus {
        installed: detected.is_some(),
        executable_name: detected.as_deref().and_then(executable_name),
        handshake_verified: false,
        connected: false,
        tools_available: 0,
        message: "FigCraft MCP session closed.".into(),
    })
}

/// Best-effort process cleanup for the application's exit handler.
pub async fn disconnect_all_figcraft() {
    let mut sessions = sessions().lock().await;
    for (_, mut session) in sessions.drain() {
        close_client(&mut session.client).await;
    }
}

#[tauri::command]
pub async fn get_figcraft_project_mcp_status(
    project_id: String,
    state: State<'_, AppState>,
) -> Result<FigCraftMcpStatus, String> {
    let detected = resolve_cli_for_state(&state, None).ok();
    let roots = scoped_roots(&state, &project_id);
    let mut sessions = sessions().lock().await;
    let is_active = sessions.get(&project_id).map(|session| {
        session_is_alive(&session.client)
            && roots
                .as_ref()
                .map(|current| roots_equal(&session.roots, current))
                .unwrap_or(false)
            && detected
                .as_ref()
                .map(|executable| executable == &session.executable)
                .unwrap_or(false)
    }).unwrap_or(false);
    if is_active {
        let session = sessions.get(&project_id).expect("active session exists");
        return Ok(FigCraftMcpStatus {
            installed: detected.is_some(),
            executable_name: detected.as_deref().and_then(executable_name),
            handshake_verified: true,
            connected: true,
            tools_available: session.tools_available,
            message: "FigCraft MCP is connected in headless mode for this project's configured read and write roots.".into(),
        });
    }
    if let Some(mut stale) = sessions.remove(&project_id) {
        close_client(&mut stale.client).await;
    }
    Ok(FigCraftMcpStatus {
        installed: detected.is_some(),
        executable_name: detected.as_deref().and_then(executable_name),
        handshake_verified: false,
        connected: false,
        tools_available: 0,
        message: match (detected.is_some(), roots.is_err()) {
            (false, _) => "FigCraft CLI was not detected. Install it or choose its executable in Settings.".into(),
            (true, true) => "FigCraft CLI detected, but this project has no valid configured MCP roots.".into(),
            (true, false) => "FigCraft CLI detected; this project has no active MCP session.".into(),
        },
    })
}

/// Discover the connected project's tools. Results and schemas are capped
/// before returning them to the renderer.
#[tauri::command]
pub async fn list_figcraft_mcp_tools(
    project_id: String,
    state: State<'_, AppState>,
) -> Result<FigCraftMcpToolList, String> {
    let executable = resolve_cli_for_state(&state, None)?;
    let roots = scoped_roots(&state, &project_id)?;
    verify_registered_root(&roots.project_root)?;
    let mut sessions = sessions().lock().await;
    let is_current = sessions
        .get(&project_id)
        .filter(|session| {
            session_is_alive(&session.client)
                && session.executable == executable
                && roots_equal(&session.roots, &roots)
        })
        .is_some();
    if !is_current {
        if let Some(mut stale) = sessions.remove(&project_id) {
            close_client(&mut stale.client).await;
        }
        return Err("Connect FigCraft MCP for this project before listing its tools".into());
    }
    let session = sessions.get(&project_id).expect("current session exists");
    let raw_tools = fetch_tools(&session.client).await?;
    let (tools, truncated) = bounded_tools(raw_tools)?;
    Ok(FigCraftMcpToolList {
        handshake_verified: true,
        connected: true,
        tools,
        truncated,
        message: "Tool list read from the active project-scoped FigCraft MCP session.".into(),
    })
}

/// A FigCraft tool call needs a design task from the same project. The call
/// itself is authorized separately by a single-use `ToolCallGrant`.
fn require_design_queue_item(
    state: &AppState,
    project_id: &str,
    item_id: &str,
) -> Result<(), String> {
    let db = state.lock_db()?;
    let result: Option<(String, String, String)> = db
        .query_row(
            "SELECT project_id, kind, status FROM queue_items WHERE id = ?1",
            [item_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| format!("Could not validate the design task: {error}"))?;
    let Some((queued_project_id, kind, status)) = result else {
        return Err("Choose a design task before calling a FigCraft tool".into());
    };
    if queued_project_id != project_id || kind != "design" {
        return Err("FigCraft tool calls require a Design task for this project".into());
    }
    if matches!(status.as_str(), "cancelled" | "paused") {
        return Err("This design task is cancelled or paused".into());
    }
    Ok(())
}

const APPROVAL_MAX_AGE_MINUTES: i64 = 15;

/// One approved FigCraft call: this tool, with exactly these arguments, for
/// this project, within 15 minutes. Consumed by the first call attempt.
#[derive(Debug, Clone)]
struct ToolCallGrant {
    project_id: String,
    tool_name: String,
    arguments: Value,
    approved_at: chrono::DateTime<chrono::Utc>,
}

static TOOL_CALL_GRANTS: OnceLock<std::sync::Mutex<HashMap<String, ToolCallGrant>>> = OnceLock::new();

fn tool_call_grants() -> &'static std::sync::Mutex<HashMap<String, ToolCallGrant>> {
    TOOL_CALL_GRANTS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn approval_is_fresh(
    approved_at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let age = now.signed_duration_since(approved_at);
    age >= chrono::Duration::zero() - chrono::Duration::minutes(1)
        && age <= chrono::Duration::minutes(APPROVAL_MAX_AGE_MINUTES)
}

fn grant_permits(
    grant: &ToolCallGrant,
    project_id: &str,
    tool_name: &str,
    arguments: &Value,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    if !approval_is_fresh(grant.approved_at, now) {
        return Err("This FigCraft approval expired. Approve the action again.".into());
    }
    if grant.project_id != project_id || grant.tool_name != tool_name || &grant.arguments != arguments {
        return Err("This FigCraft call does not match the approved tool and arguments. Approve it again.".into());
    }
    Ok(())
}

fn consume_tool_call_grant(
    item_id: &str,
    project_id: &str,
    tool_name: &str,
    arguments: &Value,
) -> Result<(), String> {
    let grant = tool_call_grants()
        .lock()
        .map_err(|_| "FigCraft approvals are unavailable".to_string())?
        .remove(item_id)
        .ok_or_else(|| "Approve this FigCraft action before running it".to_string())?;
    grant_permits(&grant, project_id, tool_name, arguments, chrono::Utc::now())
}

fn validate_tool_request(tool_name: &str, arguments: &Value) -> Result<Map<String, Value>, String> {
    if tool_name.is_empty() || tool_name.len() > 256 || tool_name.contains('\0') {
        return Err("Choose a valid FigCraft tool name".into());
    }
    let argument_bytes = serde_json::to_vec(arguments)
        .map_err(|error| format!("Could not encode FigCraft tool arguments: {error}"))?;
    if argument_bytes.len() > MAX_ARGUMENT_BYTES {
        return Err("FigCraft tool arguments exceed the 128 KB limit".into());
    }
    arguments
        .as_object()
        .cloned()
        .ok_or_else(|| "FigCraft tool arguments must be a JSON object".to_string())
}

/// Record the user's approval of one specific FigCraft tool call. A newer
/// approval for the same design task replaces an unused older one.
#[tauri::command]
pub fn approve_figcraft_tool_call(
    project_id: String,
    queue_item_id: String,
    tool_name: String,
    arguments: Value,
    state: State<'_, AppState>,
) -> Result<(), String> {
    validate_tool_request(&tool_name, &arguments)?;
    project_for_memory(&state, &project_id)?;
    require_design_queue_item(&state, &project_id, &queue_item_id)?;
    tool_call_grants()
        .lock()
        .map_err(|_| "FigCraft approvals are unavailable".to_string())?
        .insert(
            queue_item_id,
            ToolCallGrant {
                project_id,
                tool_name,
                arguments,
                approved_at: chrono::Utc::now(),
            },
        );
    Ok(())
}

#[cfg(test)]
mod approval_tests {
    use super::*;
    use serde_json::json;

    fn grant(minutes_ago: i64, now: chrono::DateTime<chrono::Utc>) -> ToolCallGrant {
        ToolCallGrant {
            project_id: "p1".into(),
            tool_name: "create_node".into(),
            arguments: json!({"type": "frame", "width": 400}),
            approved_at: now - chrono::Duration::minutes(minutes_ago),
        }
    }

    #[test]
    fn approval_expires_after_fifteen_minutes() {
        let now = chrono::Utc::now();
        let args = json!({"type": "frame", "width": 400});
        assert!(grant_permits(&grant(5, now), "p1", "create_node", &args, now).is_ok());
        assert!(grant_permits(&grant(20, now), "p1", "create_node", &args, now).is_err());
    }

    #[test]
    fn approval_is_bound_to_tool_arguments_and_project() {
        let now = chrono::Utc::now();
        let approved = grant(1, now);
        let args = json!({"width": 400, "type": "frame"});
        assert!(grant_permits(&approved, "p1", "create_node", &args, now).is_ok());
        assert!(grant_permits(&approved, "p1", "save_file", &args, now).is_err());
        assert!(grant_permits(&approved, "p1", "create_node", &json!({"type": "frame", "width": 401}), now).is_err());
        assert!(grant_permits(&approved, "p1", "create_node", &json!({"type": "frame"}), now).is_err());
        assert!(grant_permits(&approved, "p2", "create_node", &args, now).is_err());
    }

    #[test]
    fn approval_is_single_use() {
        let args = json!({"type": "frame", "width": 400});
        tool_call_grants().lock().unwrap().insert(
            "single-use-item".into(),
            ToolCallGrant { approved_at: chrono::Utc::now(), ..grant(0, chrono::Utc::now()) },
        );
        assert!(consume_tool_call_grant("single-use-item", "p1", "create_node", &args).is_ok());
        assert!(consume_tool_call_grant("single-use-item", "p1", "create_node", &args).is_err());
    }

    #[test]
    fn design_artifacts_use_the_task_id_only() {
        assert_eq!(
            design_artifact_stem("3f2a-9c").unwrap(),
            "relay-design-3f2a-9c"
        );
        assert!(design_artifact_stem("../escape").is_err());
        assert!(design_artifact_stem("").is_err());
    }
}

/// Return a live peer for the project's current session. The global session
/// lock is released before any tool call so a slow call does not block status
/// checks or other projects.
async fn current_session_peer(
    state: &AppState,
    project_id: &str,
) -> Result<(rmcp::service::Peer<RoleClient>, ScopedRoots), String> {
    let executable = resolve_cli_for_state(state, None)?;
    let roots = scoped_roots(state, project_id)?;
    verify_registered_root(&roots.project_root)?;
    let mut sessions = sessions().lock().await;
    let is_current = sessions
        .get(project_id)
        .filter(|session| {
            session_is_alive(&session.client)
                && session.executable == executable
                && roots_equal(&session.roots, &roots)
        })
        .is_some();
    if !is_current {
        if let Some(mut stale) = sessions.remove(project_id) {
            close_client(&mut stale.client).await;
        }
        return Err("Connect FigCraft MCP for this project before calling a tool".into());
    }
    let peer = sessions
        .get(project_id)
        .expect("current session exists")
        .client
        .peer()
        .clone();
    Ok((peer, roots))
}

async fn call_peer_tool(
    project_id: &str,
    peer: &rmcp::service::Peer<RoleClient>,
    tool_name: String,
    args: Map<String, Value>,
) -> Result<Value, String> {
    let response = match timeout(
        REQUEST_TIMEOUT,
        peer.call_tool(CallToolRequestParams::new(tool_name).with_arguments(args)),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => return Err(format!("FigCraft tool call failed: {error}")),
        Err(_) => {
            if let Some(mut expired) = sessions_lock_remove(project_id).await {
                close_client(&mut expired.client).await;
            }
            return Err("FigCraft tool call timed out; Relay closed its MCP session. The design operation's outcome is unknown, so inspect FigCraft before retrying.".into());
        }
    };
    let result = serde_json::to_value(response)
        .map_err(|error| format!("Could not encode the FigCraft tool result: {error}"))?;
    let result_bytes = serde_json::to_vec(&result)
        .map_err(|error| format!("Could not bound the FigCraft tool result: {error}"))?;
    if result_bytes.len() > MAX_RESULT_BYTES {
        return Err("FigCraft tool result exceeds Relay's 7 MB response limit".into());
    }
    Ok(result)
}

/// Invoke one advertised FigCraft MCP tool. Every call consumes a grant made by
/// `approve_figcraft_tool_call` for exactly this tool and these arguments; MCP
/// read-only annotations are not trusted as an authorization boundary.
#[tauri::command]
pub async fn call_figcraft_mcp_tool(
    project_id: String,
    queue_item_id: String,
    tool_name: String,
    arguments: Value,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let args = validate_tool_request(&tool_name, &arguments)?;
    project_for_memory(&state, &project_id)?;
    require_design_queue_item(&state, &project_id, &queue_item_id)?;
    consume_tool_call_grant(&queue_item_id, &project_id, &tool_name, &arguments)?;
    let (peer, _) = current_session_peer(&state, &project_id).await?;
    let available_tools = fetch_tools_from_peer(&peer).await?;
    if !available_tools.iter().any(|tool| tool.name == tool_name) {
        return Err("The requested tool is not advertised by this project's FigCraft MCP endpoint".into());
    }
    call_peer_tool(&project_id, &peer, tool_name, args).await
}

/// Render the document a provider saved for a Design task. Relay picks the
/// tools (`open_file`, `screenshot`) and the path; neither writes to disk.
#[tauri::command]
pub async fn preview_figcraft_design(
    project_id: String,
    queue_item_id: String,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    project_for_memory(&state, &project_id)?;
    require_design_queue_item(&state, &project_id, &queue_item_id)?;
    let (peer, roots) = current_session_peer(&state, &project_id).await?;
    let document = design_document_path(&roots, &queue_item_id)?;
    let metadata = std::fs::symlink_metadata(&document)
        .map_err(|_| "FigCraft has not saved a design for this task yet".to_string())?;
    if !metadata.is_file() || crate::security::is_link_or_reparse_point(&document)? {
        return Err("The saved FigCraft design must be a regular file".into());
    }

    let mut open_args = Map::new();
    open_args.insert("path".into(), Value::String(document.to_string_lossy().into_owned()));
    let opened = call_peer_tool(&project_id, &peer, "open_file".into(), open_args).await?;
    if opened.get("isError").and_then(Value::as_bool) == Some(true) {
        return Ok(opened);
    }
    let mut result = call_peer_tool(&project_id, &peer, "screenshot".into(), Map::new()).await?;
    let relative = document
        .strip_prefix(&roots.project_root)
        .unwrap_or(&document)
        .to_string_lossy()
        .replace('\\', "/");
    if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
        content.push(serde_json::json!({
            "type": "text",
            "text": format!("FigCraft document: {relative}"),
        }));
    }
    Ok(result)
}

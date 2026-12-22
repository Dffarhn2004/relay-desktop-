mod agents;
mod conversations;
mod figcraft_mcp;
mod memory;
mod models;
mod projects;
mod providers;
mod queue;
mod security;
mod settings;
mod state;
mod terminal;

use tauri::Manager;

pub use figcraft_mcp::{FigCraftMcpStatus, FigCraftMcpTool, FigCraftMcpToolList};
pub use models::{
    AppSettings, EnqueuePromptInput, FigCraftRoots, FileEntry, GitChange, GitStatus,
    ConversationMessage, IntegrationStatus, MemoryBundle, Project, ProviderStatus, QueueItem,
    SaveAppSettingsInput, SaveMemoryInput, SearchMatch, SearchResult,
};

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let state = state::AppState::initialize(app.handle()).map_err(|error| {
                Box::<dyn std::error::Error>::from(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    error,
                ))
            })?;
            app.manage(state);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            agents::start_agent_run,
            agents::respond_agent_permission,
            agents::cancel_agent_run,
            conversations::list_conversation_messages,
            projects::list_projects,
            projects::open_project,
            projects::remove_project,
            projects::read_project_tree,
            projects::read_project_file,
            projects::rename_project_path,
            projects::delete_project_path,
            projects::write_project_file,
            projects::search_project,
            projects::git_status,
            projects::git_diff,
            memory::get_memory,
            memory::save_memory,
            queue::list_queue,
            queue::get_queue_paused,
            queue::enqueue_prompt,
            queue::enqueue_review_batch,
            queue::create_review_batch,
            queue::complete_review_batch_item,
            queue::resume_review_batches,
            queue::prepare_agent_run,
            queue::approve_agent_run,
            queue::update_queue_item,
            queue::delete_queue_item,
            queue::edit_queue_item,
            queue::reorder_queue_item,
            queue::set_queue_paused,
            queue::retry_queue_item,
            providers::discover_providers,
            providers::start_provider_login,
            providers::get_figcraft_roots,
            providers::configure_figcraft_roots,
            figcraft_mcp::get_figcraft_mcp_status,
            figcraft_mcp::get_figcraft_project_mcp_status,
            figcraft_mcp::connect_figcraft,
            figcraft_mcp::disconnect_figcraft,
            figcraft_mcp::list_figcraft_mcp_tools,
            figcraft_mcp::approve_figcraft_tool_call,
            figcraft_mcp::call_figcraft_mcp_tool,
            figcraft_mcp::preview_figcraft_design,
            settings::get_app_settings,
            settings::save_app_settings,
            terminal::start_terminal,
            terminal::write_terminal,
            terminal::resize_terminal,
            terminal::close_terminal,
        ])
        .build(tauri::generate_context!())
        .expect("failed to build Relay desktop runtime")
        .run(|_app_handle, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                tauri::async_runtime::block_on(figcraft_mcp::disconnect_all_figcraft());
            }
        });
}

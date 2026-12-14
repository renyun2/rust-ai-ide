pub mod acp;
pub mod browser_bridge;
pub mod cli_discovery;
pub mod cli_runner;
pub mod handoff;
pub mod http_fallback;
pub mod hub;
pub mod quota;
pub mod router;
pub mod tools;
pub mod types;

pub use acp::AcpProtocol;
pub use browser_bridge::ensure_cursor_persistent_chrome_mcp;
pub use cli_discovery::{
    cli_install_spec, detect_node_and_npm, discover_local_cli_registrations,
    install_agent_cli_blocking, normalize_cursor_base_model, parse_cli_rewind_capabilities,
    probe_cli_rewind_capabilities, resolve_agy_model_and_effort, resolve_cursor_model_id,
    resolve_native_agy_binary, suppress_agy_background_updater_window, CliInstallError,
    CliInstallSpec, NodeEnvironmentStatus, NODEJS_DOWNLOAD_URL,
};
pub use cli_runner::{detect_workspace_file_references, parse_path_and_line_token};
pub use hub::AgentHub;
pub use quota::{detect_cli_channel_kind, now_unix_secs, probe_provider_quota};
pub use router::{
    classify_model_speed_tier, classify_prompt_task_kind, format_provider_speed_badge,
    select_smart_route,
};
pub use tools::{extract_enclosing_block, extract_first_fenced_code_block, load_workspace_agent_rules};
pub use types::{
    AgentAttachedItem, AgentChatMessage, AgentPendingPlan, AgentProviderKind, AgentRegistration,
    AgentSession, AgentSpeedStat, AgentWakeupCallback, AgentWorkbenchMode, AiApiConfig,
    AiApiFormat, CliChannelKind, DispatchTaskKind, HandoffSwitchInfo, IdeCodeContext,
    InlineEditSession, ModelSpeedTier, PastedCodeSnippet, PersistedAgentHistory,
    ProposedFilePatch, ProviderCliSessionState, ProviderQuotaInfo, QueuedAgentPrompt, QuotaWindow,
    QuotaWindowKind, ReasoningEffort, SessionFileChange, SmartRouteDecision,
    StreamingAgentProgress, TurnFileChange, TurnSyncAnchor, WorkspaceCheckpoint,
};

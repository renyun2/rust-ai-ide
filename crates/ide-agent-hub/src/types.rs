use ide_core::LanguageId;
use ide_git::{compute_line_diff, DiffLine};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 思考深度（Reasoning Effort），兼容 Cursor CLI (`effort=...` / `reasoning_effort=...`) 与 Antigravity CLI (`--effort`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    ExtraHigh,
    Max,
}

impl ReasoningEffort {
    pub fn as_cli_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::ExtraHigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn label_zh(&self) -> &'static str {
        match self {
            Self::Low => "思考:低",
            Self::Medium => "思考:中",
            Self::High => "思考:高",
            Self::ExtraHigh => "思考:超高",
            Self::Max => "思考:Max",
        }
    }

    pub fn label_en(&self) -> &'static str {
        match self {
            Self::Low => "Think:Low",
            Self::Medium => "Think:Med",
            Self::High => "Think:High",
            Self::ExtraHigh => "Think:XHigh",
            Self::Max => "Think:Max",
        }
    }

    pub fn next(&self) -> Self {
        match self {
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::ExtraHigh,
            Self::ExtraHigh => Self::Max,
            Self::Max => Self::Low,
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Self::Low,
            "high" => Self::High,
            "xhigh" | "extra_high" | "extra-high" => Self::ExtraHigh,
            "max" => Self::Max,
            _ => Self::Medium,
        }
    }
}

/// 支持的本地 AI Coding Agent CLI 后端
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AgentProviderKind {
    CursorCli,
    GoogleAntigravityAcp,
    ClaudeCodeCli,
    OpenAiCodexCli,
    CustomLlmApi,
    CursorInlineEngine,
}

impl AgentProviderKind {
    pub fn all() -> &'static [Self] {
        &[
            Self::CursorCli,
            Self::GoogleAntigravityAcp,
            Self::ClaudeCodeCli,
            Self::OpenAiCodexCli,
        ]
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::CursorCli | Self::CursorInlineEngine => "Cursor Agent (CLI)",
            Self::GoogleAntigravityAcp => "Antigravity (agy CLI)",
            Self::ClaudeCodeCli => "Claude Code (CLI)",
            Self::OpenAiCodexCli => "OpenAI Codex (CLI)",
            Self::CustomLlmApi => "本地 CLI 网关",
        }
    }

    pub fn short_name(&self) -> &'static str {
        match self {
            Self::CursorCli | Self::CursorInlineEngine => "Cursor CLI",
            Self::GoogleAntigravityAcp => "Antigravity CLI",
            Self::ClaudeCodeCli => "Claude CLI",
            Self::OpenAiCodexCli => "Codex CLI",
            Self::CustomLlmApi => "Local CLI",
        }
    }

    pub fn compact_name(&self) -> &'static str {
        match self {
            Self::CursorCli | Self::CursorInlineEngine => "Cursor",
            Self::GoogleAntigravityAcp => "Antigravity",
            Self::ClaudeCodeCli => "Claude",
            Self::OpenAiCodexCli => "Codex",
            Self::CustomLlmApi => "Local",
        }
    }

    pub fn protocol_badge(&self) -> &'static str {
        match self {
            Self::CursorCli | Self::CursorInlineEngine => "cursor-agent -p --model",
            Self::GoogleAntigravityAcp => "agy -p --model --effort",
            Self::ClaudeCodeCli => "claude -p --model",
            Self::OpenAiCodexCli => "codex exec -m",
            Self::CustomLlmApi => "Local CLI Auto",
        }
    }

    pub fn supports_fast_mode(&self) -> bool {
        matches!(self, Self::CursorCli | Self::CursorInlineEngine)
    }

    pub fn supports_reasoning_effort(&self) -> bool {
        matches!(
            self,
            Self::CursorCli
                | Self::CursorInlineEngine
                | Self::GoogleAntigravityAcp
                | Self::ClaudeCodeCli
                | Self::OpenAiCodexCli
        )
    }

    /// 不同本地 CLI 真实支持的工作模式列表（按常用优先级排序）
    pub fn supported_modes(&self) -> &'static [AgentWorkbenchMode] {
        match self {
            // Cursor CLI 仅提供全能 Agent (`-f`) 与只读问答 (`--mode ask`)，无独立 Edit-only 模式
            Self::CursorCli | Self::CursorInlineEngine => {
                &[AgentWorkbenchMode::Agent, AgentWorkbenchMode::Ask]
            }
            // Codex CLI exec 仅区分读写沙箱 (`-s workspace-write`) 与只读 (`-s read-only`)
            Self::OpenAiCodexCli => &[AgentWorkbenchMode::Agent, AgentWorkbenchMode::Ask],
            // Antigravity (`auto` / `accept-edits` / `plan`)、Claude (`bypassPermissions` / `acceptEdits` / `plan`) 与内置网关完整支持三种模式
            Self::GoogleAntigravityAcp
            | Self::ClaudeCodeCli
            | Self::CustomLlmApi => &[
                AgentWorkbenchMode::Agent,
                AgentWorkbenchMode::Edit,
                AgentWorkbenchMode::Ask,
            ],
        }
    }

    pub fn supports_mode(&self, mode: AgentWorkbenchMode) -> bool {
        self.supported_modes().contains(&mode)
    }

    pub fn normalize_mode(&self, mode: AgentWorkbenchMode) -> AgentWorkbenchMode {
        if self.supports_mode(mode) {
            mode
        } else {
            self.supported_modes()
                .first()
                .copied()
                .unwrap_or(AgentWorkbenchMode::Agent)
        }
    }

    pub fn next_supported_mode(&self, current: AgentWorkbenchMode) -> AgentWorkbenchMode {
        let modes = self.supported_modes();
        if let Some(pos) = modes.iter().position(|&m| m == current) {
            modes[(pos + 1) % modes.len()]
        } else {
            modes.first().copied().unwrap_or(AgentWorkbenchMode::Agent)
        }
    }

    /// 返回当前 CLI 对该模式实际透传的底层命令行参数标签
    pub fn mode_cli_flag(&self, mode: AgentWorkbenchMode) -> &'static str {
        match self {
            Self::CursorCli | Self::CursorInlineEngine => match mode {
                AgentWorkbenchMode::Ask => "--mode ask",
                AgentWorkbenchMode::Edit | AgentWorkbenchMode::Agent => "-f",
            },
            Self::GoogleAntigravityAcp => match mode {
                AgentWorkbenchMode::Ask => "--mode plan",
                AgentWorkbenchMode::Edit => "--mode accept-edits",
                AgentWorkbenchMode::Agent => "--mode auto",
            },
            Self::ClaudeCodeCli => match mode {
                AgentWorkbenchMode::Ask => "--permission-mode plan",
                AgentWorkbenchMode::Edit => "--permission-mode acceptEdits",
                AgentWorkbenchMode::Agent => "bypassPermissions",
            },
            Self::OpenAiCodexCli => match mode {
                AgentWorkbenchMode::Ask => "-s read-only",
                AgentWorkbenchMode::Edit | AgentWorkbenchMode::Agent => "-s workspace-write",
            },
            Self::CustomLlmApi => match mode {
                AgentWorkbenchMode::Ask => "chat-qa",
                AgentWorkbenchMode::Edit => "patch-diff",
                AgentWorkbenchMode::Agent => "tool-loop",
            },
        }
    }

    pub fn mode_description(&self, mode: AgentWorkbenchMode, zh: bool) -> &'static str {
        match (self, mode, zh) {
            (_, AgentWorkbenchMode::Agent, true) => "自主读写工作区文件、执行命令与工具",
            (_, AgentWorkbenchMode::Agent, false) => "Autonomous workspace edits & tools",
            (Self::GoogleAntigravityAcp | Self::ClaudeCodeCli, AgentWorkbenchMode::Edit, true) => {
                "自动应用文件编辑，高风险操作受限"
            }
            (Self::GoogleAntigravityAcp | Self::ClaudeCodeCli, AgentWorkbenchMode::Edit, false) => {
                "Auto-accept file edits with guarded tools"
            }
            (_, AgentWorkbenchMode::Edit, true) => "生成可一键应用的代码补丁卡片",
            (_, AgentWorkbenchMode::Edit, false) => "Propose one-click code diff patches",
            (Self::GoogleAntigravityAcp | Self::ClaudeCodeCli, AgentWorkbenchMode::Ask, true) => {
                "只读规划与代码问答，不修改工作区文件"
            }
            (Self::GoogleAntigravityAcp | Self::ClaudeCodeCli, AgentWorkbenchMode::Ask, false) => {
                "Read-only planning & Q&A without edits"
            }
            (_, AgentWorkbenchMode::Ask, true) => "纯只读问答分析，禁止写入文件",
            (_, AgentWorkbenchMode::Ask, false) => "Read-only Q&A without modifying files",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiApiFormat {
    OpenAiCompatible,
    Anthropic,
    Gemini,
}

impl AiApiFormat {
    pub fn label(&self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "OpenAI 兼容 (/chat/completions)",
            Self::Anthropic => "Anthropic (/v1/messages)",
            Self::Gemini => "Google Gemini REST",
        }
    }

    pub fn next(&self) -> Self {
        match self {
            Self::OpenAiCompatible => Self::Anthropic,
            Self::Anthropic => Self::Gemini,
            Self::Gemini => Self::OpenAiCompatible,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiApiConfig {
    pub format: AiApiFormat,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

impl Default for AiApiConfig {
    fn default() -> Self {
        Self {
            format: AiApiFormat::OpenAiCompatible,
            base_url: "https://api.openai.com/v1".to_string(),
            api_key: String::new(),
            model: "gpt-4o-mini".to_string(),
        }
    }
}

impl AiApiConfig {
    pub fn config_file_path(workspace_root: &Path) -> PathBuf {
        workspace_root.join(".openidea").join("ai_config.json")
    }

    pub fn load_for_workspace(workspace_root: &Path) -> Self {
        let mut cfg = Self::default();
        let path = Self::config_file_path(workspace_root);
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<Self>(&raw) {
                cfg = parsed;
            }
        }
        cfg
    }

    pub fn save_for_workspace(&self, workspace_root: &Path) -> anyhow::Result<()> {
        let dir = workspace_root.join(".openidea");
        if !dir.exists() {
            fs::create_dir_all(&dir)?;
        }
        let path = Self::config_file_path(workspace_root);
        let json = serde_json::to_string_pretty(self)?;
        fs::write(path, json)?;
        Ok(())
    }

    pub fn is_configured(&self) -> bool {
        let url_low = self.base_url.to_ascii_lowercase();
        let is_local_endpoint = url_low.contains("localhost") || url_low.contains("127.0.0.1");
        (!self.api_key.trim().is_empty() || is_local_endpoint) && !self.base_url.trim().is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentWorkbenchMode {
    Ask,
    Edit,
    Agent,
}

impl AgentWorkbenchMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::Edit => "Edit",
            Self::Agent => "Agent",
        }
    }

    pub fn next(&self) -> Self {
        match self {
            Self::Ask => Self::Edit,
            Self::Edit => Self::Agent,
            Self::Agent => Self::Ask,
        }
    }
}

/// CLI 引擎连接的渠道类型（用于区分官方订阅渠道与第三方 API/代理）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CliChannelKind {
    /// 官方订阅 / 官方账号渠道（支持并展示剩余额度）
    Official,
    /// 第三方 API / 自定义网关 / 云厂商通道（不展示额度）
    ThirdPartyApi,
    /// 未知或未登录
    #[default]
    Unknown,
}

/// 额度重置窗口类型（如 5 小时滚动窗口、周重置、月重置）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum QuotaWindowKind {
    /// 小时级滚动重置窗口（如 5 小时重置）
    Hourly(u32),
    /// 日重置
    Daily,
    /// 周重置（7 天）
    Weekly,
    /// 月度 / 账单周期重置
    Monthly,
    /// 其他周期
    Other,
}

impl QuotaWindowKind {
    pub fn sort_rank(&self) -> u8 {
        match self {
            Self::Hourly(_) => 0,
            Self::Daily => 1,
            Self::Weekly => 2,
            Self::Monthly => 3,
            Self::Other => 4,
        }
    }

    pub fn short_label(&self, zh: bool) -> String {
        match self {
            Self::Hourly(h) => format!("{h}h"),
            Self::Daily => {
                if zh {
                    "日".to_string()
                } else {
                    "1d".to_string()
                }
            }
            Self::Weekly => {
                if zh {
                    "周".to_string()
                } else {
                    "7d".to_string()
                }
            }
            Self::Monthly => {
                if zh {
                    "月".to_string()
                } else {
                    "30d".to_string()
                }
            }
            Self::Other => {
                if zh {
                    "额".to_string()
                } else {
                    "Quota".to_string()
                }
            }
        }
    }

    pub fn reset_label(&self, zh: bool) -> String {
        match self {
            Self::Hourly(h) => {
                if zh {
                    format!("{h}小时重置")
                } else {
                    format!("{h}h reset")
                }
            }
            Self::Daily => {
                if zh {
                    "日重置".to_string()
                } else {
                    "Daily reset".to_string()
                }
            }
            Self::Weekly => {
                if zh {
                    "周重置".to_string()
                } else {
                    "Weekly reset".to_string()
                }
            }
            Self::Monthly => {
                if zh {
                    "月重置".to_string()
                } else {
                    "Monthly reset".to_string()
                }
            }
            Self::Other => {
                if zh {
                    "周期重置".to_string()
                } else {
                    "Cycle reset".to_string()
                }
            }
        }
    }
}

/// 单个重置周期内的剩余额度快照
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    /// 可选模型分组名（如 Antigravity 的 "Gemini Models" / "Claude and GPT models"）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    /// 该分组包含的模型说明（用于匹配当前选中模型）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_models_hint: Option<String>,
    pub kind: QuotaWindowKind,
    /// 剩余百分比 (0.0 ..= 100.0)
    pub remaining_percent: f32,
    /// 下次重置时间戳（Unix 秒，UTC）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_unix_secs: Option<i64>,
}

impl QuotaWindow {
    pub fn remaining_pct_rounded(&self) -> u8 {
        self.remaining_percent.clamp(0.0, 100.0).round() as u8
    }

    /// 格式化紧凑重置倒计时（如 `4h58m` / `3d6h` / `42m`）
    pub fn format_reset_countdown(&self, now_unix_secs: i64, zh: bool) -> Option<String> {
        let reset_at = self.reset_at_unix_secs?;
        let delta = reset_at - now_unix_secs;
        if delta <= 0 {
            return Some(if zh {
                "即将重置".to_string()
            } else {
                "soon".to_string()
            });
        }
        let days = delta / 86_400;
        let hours = (delta % 86_400) / 3_600;
        let mins = (delta % 3_600) / 60;
        if days > 0 {
            if hours > 0 {
                Some(format!("{days}d{hours}h"))
            } else {
                Some(format!("{days}d"))
            }
        } else if hours > 0 {
            if mins > 0 {
                Some(format!("{hours}h{mins:02}m"))
            } else {
                Some(format!("{hours}h"))
            }
        } else {
            Some(format!("{}m", mins.max(1)))
        }
    }
}

/// 单个 CLI Provider 的官方渠道剩余额度信息
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ProviderQuotaInfo {
    #[serde(default)]
    pub channel: CliChannelKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_label: Option<String>,
    #[serde(default)]
    pub windows: Vec<QuotaWindow>,
    #[serde(default)]
    pub updated_at_unix_secs: i64,
}

impl ProviderQuotaInfo {
    pub fn is_official(&self) -> bool {
        self.channel == CliChannelKind::Official
    }

    /// 仅当确认走官方渠道且存在有效额度窗口时返回 true（第三方 API 绝不展示）
    pub fn should_display(&self) -> bool {
        self.is_official() && !self.windows.is_empty()
    }

    /// 针对当前选中模型筛选最相关的额度窗口（如 Antigravity 区分 Gemini 组与 Claude/GPT 组），按短周期优先排序
    pub fn windows_for_model(&self, active_model: &str) -> Vec<&QuotaWindow> {
        if !self.should_display() {
            return Vec::new();
        }
        let has_groups = self.windows.iter().any(|w| w.group_name.is_some());
        let mut selected: Vec<&QuotaWindow> = if has_groups {
            let model_low = active_model.trim().to_ascii_lowercase();
            let wants_3p = model_low.contains("claude")
                || model_low.contains("opus")
                || model_low.contains("sonnet")
                || model_low.contains("haiku")
                || model_low.contains("gpt")
                || model_low.contains("codex")
                || model_low.contains("openai");
            let wants_gemini = model_low.contains("gemini") || model_low.contains("orchestrator");

            // 1. 先按组描述或模型名直接匹配
            let mut matched: Vec<&QuotaWindow> = self
                .windows
                .iter()
                .filter(|w| {
                    let gname = w
                        .group_name
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let hint = w
                        .group_models_hint
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if wants_3p {
                        gname.contains("claude")
                            || gname.contains("gpt")
                            || hint.contains("claude")
                            || hint.contains("gpt")
                    } else if wants_gemini {
                        gname.contains("gemini") || hint.contains("gemini")
                    } else {
                        !model_low.is_empty() && (hint.contains(&model_low) || gname.contains(&model_low))
                    }
                })
                .collect();

            // 2. 若未能精确命中，取第一个分组
            if matched.is_empty() {
                let first_group = self.windows.first().and_then(|w| w.group_name.as_deref());
                matched = self
                    .windows
                    .iter()
                    .filter(|w| w.group_name.as_deref() == first_group)
                    .collect();
            }
            matched
        } else {
            self.windows.iter().collect()
        };

        selected.sort_by_key(|w| w.kind.sort_rank());
        selected
    }

    /// 返回所有分组及其窗口（用于总览弹窗展示全部额度分组）
    pub fn grouped_windows(&self) -> Vec<(Option<&str>, Vec<&QuotaWindow>)> {
        if !self.should_display() {
            return Vec::new();
        }
        let mut groups: Vec<(Option<&str>, Vec<&QuotaWindow>)> = Vec::new();
        for w in &self.windows {
            let gname = w.group_name.as_deref();
            if let Some((_, list)) = groups.iter_mut().find(|(g, _)| *g == gname) {
                list.push(w);
            } else {
                groups.push((gname, vec![w]));
            }
        }
        for (_, list) in &mut groups {
            list.sort_by_key(|w| w.kind.sort_rank());
        }
        groups
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRegistration {
    pub kind: AgentProviderKind,
    pub binary_path: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub available: bool,
    pub active_model: String,
    pub discovered_models: Vec<String>,
    pub exact_model_catalog: Vec<String>,
    pub fast_mode: bool,
    pub reasoning_effort: ReasoningEffort,
    pub status_text: String,
    #[serde(default)]
    pub supports_session_resume: bool,
    #[serde(default)]
    pub supports_checkpoint_rewind: bool,
    #[serde(default)]
    pub channel_kind: CliChannelKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<ProviderQuotaInfo>,
}

/// AI 编辑台在聊天流中直接产出的可执行代码补丁卡片
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProposedFilePatch {
    pub id: String,
    pub file_path: PathBuf,
    pub language: LanguageId,
    pub start_line: usize,
    pub end_line: usize,
    pub summary: String,
    pub original_code: String,
    pub proposed_code: String,
    pub diff_lines: Vec<DiffLine>,
    pub applied: bool,
    pub dismissed: bool,
}

/// 附加到对话或随消息发送的文件/图片项（支持拖拽文件、拖拽图片直接预览）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAttachedItem {
    pub path: PathBuf,
    pub display_name: String,
    pub is_image: bool,
    pub is_dir: bool,
    pub width: u32,
    pub height: u32,
}

/// 粘贴进 Composer 的多行代码片段（支持折叠芯片与发送后可折叠代码块展示）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PastedCodeSnippet {
    pub id: String,
    pub title: String,
    pub language: String,
    pub content: String,
    pub line_count: usize,
}

/// 单轮 AI 对话产生的文件变更统计与基线快照（供每次回复下方小字折叠展示及点击查看 Diff 详情）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnFileChange {
    pub path: PathBuf,
    pub added_lines: usize,
    pub removed_lines: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_content: Option<String>,
}

/// 智能体对话消息（支持携带改动文件列表、单轮精确 Diff 统计、附件/图片预览、代码补丁卡片与可点击文件链接）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentChatMessage {
    pub role: String,
    pub agent: AgentProviderKind,
    pub content: String,
    pub thought: Option<String>,
    pub checkpoint_id: Option<String>,
    pub patch: Option<ProposedFilePatch>,
    #[serde(default)]
    pub modified_files: Vec<PathBuf>,
    #[serde(default)]
    pub file_changes: Vec<TurnFileChange>,
    #[serde(default)]
    pub attachments: Vec<AgentAttachedItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_summary: Option<String>,
    #[serde(default)]
    pub is_plan: bool,
}

impl Default for AgentChatMessage {
    fn default() -> Self {
        Self {
            role: "assistant".to_string(),
            agent: AgentProviderKind::CursorCli,
            content: String::new(),
            thought: None,
            checkpoint_id: None,
            patch: None,
            modified_files: Vec::new(),
            file_changes: Vec::new(),
            attachments: Vec::new(),
            model: None,
            duration_ms: None,
            route_summary: None,
            is_plan: false,
        }
    }
}

/// 实时流式处理阶段快照（在 AI 处理过程中同时展示思考过程、执行步骤与流式回复）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamingAgentProgress {
    pub phase: String,
    pub thought_text: String,
    pub execution_steps: Vec<String>,
    pub reply_text: String,
}

impl StreamingAgentProgress {
    pub fn with_phase(phase: impl Into<String>) -> Self {
        Self {
            phase: phase.into(),
            ..Self::default()
        }
    }

    pub fn update_slot(
        slot: &Arc<parking_lot::Mutex<Option<Self>>>,
        f: impl FnOnce(&mut Self),
    ) {
        let mut guard = slot.lock();
        let prog = guard.get_or_insert_with(Self::default);
        f(prog);
    }

    pub fn push_execution_step(&mut self, step: impl Into<String>) {
        let s = step.into();
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.execution_steps.last().map(|last| last.as_str()) == Some(trimmed) {
            return;
        }
        if self.execution_steps.len() >= 32 {
            self.execution_steps.remove(0);
        }
        self.execution_steps.push(trimmed.to_string());
    }

    pub fn format_thought_summary(&self) -> Option<String> {
        let mut sections = Vec::new();
        if !self.thought_text.trim().is_empty() {
            sections.push(self.thought_text.trim().to_string());
        }
        if !self.execution_steps.is_empty() {
            sections.push(self.execution_steps.join("\n"));
        }
        if sections.is_empty() {
            None
        } else {
            Some(sections.join("\n\n"))
        }
    }

    pub fn to_preview_string(&self) -> String {
        if !self.reply_text.is_empty() {
            return self.reply_text.clone();
        }
        let mut parts = Vec::new();
        if !self.thought_text.trim().is_empty() {
            parts.push(self.thought_text.trim().to_string());
        }
        if !self.execution_steps.is_empty() {
            parts.push(self.execution_steps.join("\n"));
        }
        if !parts.is_empty() {
            return parts.join("\n\n");
        }
        self.phase.clone()
    }
}

/// 会话维度聚合的文件变更统计（供输入框上方折叠展示及一键回退/保留）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionFileChange {
    pub path: PathBuf,
    pub added_lines: usize,
    pub removed_lines: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_content: Option<String>,
    pub first_turn_msg_idx: usize,
}

/// 每次用户输入轮次前的 CLI 会话与工作区快照锚点（用于编辑历史消息后与 CLI 客户端同步回退）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnSyncAnchor {
    pub user_msg_idx: usize,
    pub pre_turn_cli_session_id: Option<String>,
    pub checkpoint_id: Option<String>,
}

/// 当前会话仍在生成时，用户继续发送的消息先进入等待区。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueuedAgentPrompt {
    pub id: String,
    pub text: String,
    pub mode: AgentWorkbenchMode,
    #[serde(default)]
    pub queued_at_ms: u64,
}

/// 单个 CLI Provider 在会话中的独立原生续接状态，支持多 Agent 交替切换后无缝续接与增量注入。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderCliSessionState {
    pub cli_session_id: String,
    pub mode: AgentWorkbenchMode,
    /// 该 Provider 上一次执行完毕时 `session.messages.len()`，用于切回时计算遗漏消息增量。
    #[serde(default)]
    pub last_synced_msg_idx: usize,
}

/// Plan-First 阶段生成的待执行/已执行方案快照。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentPendingPlan {
    pub requirement: String,
    pub plan_text: String,
    pub planner_agent: AgentProviderKind,
    pub planner_model: String,
    pub plan_msg_idx: usize,
    #[serde(default)]
    pub executed: bool,
}

/// 智能调度任务类型分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DispatchTaskKind {
    /// Stage 1：只读快速生成方案（Plan-First）
    PlanFirst,
    /// 快速问答/解释
    QuickQa,
    /// 小范围编辑/单点修复
    SimpleEdit,
    /// Stage 2：复杂实现/按方案执行/多文件重构与排错
    ComplexImpl,
}

/// 模型速度档位分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelSpeedTier {
    UltraFast,
    Balanced,
    DeepReasoning,
}

/// 实测延迟与健康度统计（按 Agent / 模型维度 EMA 更新）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentSpeedStat {
    #[serde(default)]
    pub sample_count: u32,
    #[serde(default)]
    pub ema_latency_ms: f64,
    #[serde(default)]
    pub last_latency_ms: u64,
    #[serde(default)]
    pub consecutive_failures: u32,
}

impl Default for AgentSpeedStat {
    fn default() -> Self {
        Self {
            sample_count: 0,
            ema_latency_ms: 0.0,
            last_latency_ms: 0,
            consecutive_failures: 0,
        }
    }
}

/// 智能路由单次分配决策。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartRouteDecision {
    pub provider: AgentProviderKind,
    pub model: String,
    pub fast_mode: bool,
    pub effort: ReasoningEffort,
    pub mode: AgentWorkbenchMode,
    pub task_kind: DispatchTaskKind,
    pub score: i32,
    pub reason: String,
    pub is_plan_first: bool,
}

/// 手动或自动切换 Agent 时的上下文衔接摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffSwitchInfo {
    pub prev_provider: AgentProviderKind,
    pub new_provider: AgentProviderKind,
    pub history_turns: usize,
    pub changed_files_count: usize,
    pub has_pending_plan: bool,
    pub will_resume_native: bool,
    pub missed_turns_for_target: usize,
}

/// 独立的 AI 多会话状态容器
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSession {
    pub id: String,
    pub title: String,
    pub custom_title: bool,
    pub provider: AgentProviderKind,
    pub active_model: String,
    pub fast_mode: bool,
    pub reasoning_effort: ReasoningEffort,
    pub messages: Vec<AgentChatMessage>,
    pub checkpoints: Vec<WorkspaceCheckpoint>,
    pub attached_items: Vec<AgentAttachedItem>,
    pub pasted_snippets: Vec<PastedCodeSnippet>,
    pub draft_prompt: String,
    pub is_busy: bool,
    pub created_order: usize,
    /// 最近一次用户发出消息的时间（Unix 毫秒）。会话条按此升序排列，最新的在最后。
    #[serde(default)]
    pub last_user_sent_ms: u64,
    /// 是否已在顶部 Tab 栏关闭（关闭 Tab 后仍保留在全部对话列表中，除非用户手动删除）。
    #[serde(default)]
    pub tab_closed: bool,
    #[serde(default)]
    pub queued_prompts: Vec<QueuedAgentPrompt>,
    #[serde(default)]
    pub cli_session_id: Option<String>,
    #[serde(default)]
    pub cli_session_mode: Option<AgentWorkbenchMode>,
    #[serde(default)]
    pub cli_session_provider: Option<AgentProviderKind>,
    #[serde(default)]
    pub pending_fork_session: bool,
    #[serde(default)]
    pub cli_sessions_by_provider: HashMap<AgentProviderKind, ProviderCliSessionState>,
    #[serde(default)]
    pub pending_plan: Option<AgentPendingPlan>,
    #[serde(default)]
    pub changed_files: Vec<SessionFileChange>,
    #[serde(default)]
    pub turn_anchors: Vec<TurnSyncAnchor>,
}

/// 按工作区持久化保存的 AI 多会话历史与配置状态
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedAgentHistory {
    pub active_provider: AgentProviderKind,
    pub sessions: Vec<AgentSession>,
    pub active_session_idx: usize,
    pub next_session_seq: usize,
    #[serde(default)]
    pub smart_dispatch_enabled: bool,
    #[serde(default)]
    pub speed_stats: HashMap<String, AgentSpeedStat>,
}

/// 传入 AI 编辑台的真实 IDE 编辑器与工程上下文
#[derive(Debug, Clone)]
pub struct IdeCodeContext {
    pub file_path: PathBuf,
    pub language: LanguageId,
    pub file_text: String,
    pub cursor_line: usize,
    pub diagnostics_summary: String,
    pub git_changed_count: usize,
}

/// Cursor 风格 `Ctrl+K` 行内编辑与 Diff Apply 会话状态机
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InlineEditSession {
    pub file_path: PathBuf,
    pub language: LanguageId,
    pub start_line: usize,
    pub end_line: usize,
    pub prompt: String,
    pub original_code: String,
    pub proposed_code: String,
    pub diff_lines: Vec<DiffLine>,
    pub active: bool,
    pub loading: bool,
    pub error: Option<String>,
}

impl InlineEditSession {
    pub fn create(
        file_path: PathBuf,
        language: LanguageId,
        start_line: usize,
        end_line: usize,
        prompt: String,
        original_code: String,
        proposed_code: String,
    ) -> Self {
        let diff_lines = compute_line_diff(&original_code, &proposed_code);
        Self {
            file_path,
            language,
            start_line,
            end_line,
            prompt,
            original_code,
            proposed_code,
            diff_lines,
            active: true,
            loading: false,
            error: None,
        }
    }

    pub fn pending(
        file_path: PathBuf,
        language: LanguageId,
        start_line: usize,
        end_line: usize,
        prompt: String,
        original_code: String,
    ) -> Self {
        Self {
            file_path,
            language,
            start_line,
            end_line,
            prompt,
            original_code,
            proposed_code: String::new(),
            diff_lines: Vec::new(),
            active: true,
            loading: true,
            error: None,
        }
    }
}

/// 工作区原子快照（用于在 Agent 修改文件前自动保存状态，支持一键 Revert to Checkpoint）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceCheckpoint {
    pub id: String,
    pub label: String,
    pub file_backups: HashMap<PathBuf, Option<String>>,
}

pub type AgentWakeupCallback = Arc<dyn Fn() + Send + Sync>;

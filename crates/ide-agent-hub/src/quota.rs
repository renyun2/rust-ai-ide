use crate::cli_discovery::{
    resolve_native_agy_binary, strip_json_trailing_commas, suppress_agy_background_updater_window,
    user_home_dir,
};
use crate::types::{
    AgentProviderKind, CliChannelKind, ProviderQuotaInfo, QuotaWindow, QuotaWindowKind,
};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000 | 0x0000_0400;

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 判断给定 URL 是否指向允许的官方域名（严格校验 host，防止子串欺骗如 `api.openai.com.evil.com`）
pub fn is_official_endpoint_url(raw_url: &str, allowed_domains: &[&str]) -> bool {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return true;
    }
    let after_scheme = if let Some(idx) = trimmed.find("://") {
        &trimmed[idx + 3..]
    } else {
        trimmed
    };
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim();
    // 去掉可选 userinfo@
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    }
    .trim()
    .trim_end_matches('.')
    .to_ascii_lowercase();

    if host.is_empty() {
        return false;
    }
    allowed_domains.iter().any(|dom| {
        let d = dom.to_ascii_lowercase();
        host == d || host.ends_with(&format!(".{d}"))
    })
}

fn is_truthy_flag(val: Option<&str>) -> bool {
    matches!(
        val.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// 检测 Claude Code CLI 当前是官方订阅渠道还是第三方 API/云通道
pub fn detect_claude_channel_from_inputs(
    settings_raw: Option<&str>,
    credentials_raw: Option<&str>,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> CliChannelKind {
    // 1. 解析 settings.json 中的 env 覆盖项
    let settings_json = settings_raw
        .map(strip_json_trailing_commas)
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let settings_env = |key: &str| -> Option<String> {
        settings_json
            .as_ref()
            .and_then(|v| v.get("env"))
            .and_then(|e| e.get(key))
            .and_then(|v| match v {
                Value::String(s) => Some(s.trim().to_string()),
                Value::Bool(b) => Some(if *b { "true" } else { "false" }.to_string()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
    };
    let effective_var = |key: &str| -> Option<String> {
        // settings.json 中的 env 由 Claude Code 启动时直接注入，优先级高；进程 env 也一并检查
        settings_env(key).or_else(|| env_lookup(key))
    };

    // 2. Bedrock / Vertex / Foundry 属于云厂商/企业自管 API，非官方订阅额度
    for flag_key in [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ] {
        if is_truthy_flag(effective_var(flag_key).as_deref()) {
            return CliChannelKind::ThirdPartyApi;
        }
    }

    // 3. 自定义 Base URL（只要非 Anthropic 官方域名，即判定为第三方 API / 代理）
    for url_key in [
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_API_BASE_URL",
        "CLAUDE_AGENT_API_BASE_URL",
    ] {
        if let Some(url) = effective_var(url_key) {
            if !is_official_endpoint_url(&url, &["anthropic.com", "claude.ai"]) {
                return CliChannelKind::ThirdPartyApi;
            }
        }
    }

    // 4. 若在 settings.json 中配置了 ANTHROPIC_AUTH_TOKEN / ANTHROPIC_API_KEY 且没有官方 OAuth，则属于第三方/API Key 模式
    let has_oauth_token = credentials_raw
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|v| {
            v.get("claudeAiOauth")
                .and_then(|o| o.get("accessToken"))
                .and_then(|t| t.as_str())
                .map(|s| !s.trim().is_empty())
        })
        .unwrap_or(false);

    if has_oauth_token {
        return CliChannelKind::Official;
    }

    if effective_var("ANTHROPIC_API_KEY").is_some()
        || effective_var("ANTHROPIC_AUTH_TOKEN").is_some()
    {
        return CliChannelKind::ThirdPartyApi;
    }

    CliChannelKind::Unknown
}

/// 从 `~/.codex/config.toml` 提取顶层 `model_provider`、`openai_base_url` 以及对应 `[model_providers.<name>]` 的配置
fn parse_codex_config_channel_hints(raw: &str) -> (Option<String>, Option<String>, Option<bool>, Option<String>) {
    let mut top_model_provider: Option<String> = None;
    let mut top_base_url: Option<String> = None;
    let mut current_section = String::new();
    let mut provider_sections: Vec<(String, Option<String>, Option<bool>, Option<String>)> =
        Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            current_section = trimmed[1..trimmed.len() - 1].trim().to_string();
            if let Some(pname) = current_section.strip_prefix("model_providers.") {
                let pname = pname.trim().trim_matches('"').trim_matches('\'').to_string();
                if !provider_sections.iter().any(|(n, _, _, _)| n == &pname) {
                    provider_sections.push((pname, None, None, None));
                }
            }
            continue;
        }
        let Some((k_raw, v_raw)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k_raw.trim();
        // 去掉行尾注释（在非引号范围内）
        let val_no_comment = strip_toml_inline_comment(v_raw).trim();
        let val_str = val_no_comment
            .trim_matches('"')
            .trim_matches('\'')
            .trim()
            .to_string();

        if current_section.is_empty() {
            if key == "model_provider" && !val_str.is_empty() {
                top_model_provider = Some(val_str);
            } else if matches!(key, "openai_base_url" | "base_url") && !val_str.is_empty() {
                top_base_url = Some(val_str);
            }
        } else if let Some(pname) = current_section.strip_prefix("model_providers.") {
            let pname = pname.trim().trim_matches('"').trim_matches('\'');
            if let Some(entry) = provider_sections.iter_mut().find(|(n, _, _, _)| n == pname) {
                if key == "base_url" && !val_str.is_empty() {
                    entry.1 = Some(val_str);
                } else if key == "requires_openai_auth" {
                    entry.2 = Some(val_no_comment.eq_ignore_ascii_case("true"));
                } else if key == "env_key" && !val_str.is_empty() {
                    entry.3 = Some(val_str);
                }
            }
        }
    }

    let mut chosen_base = top_base_url;
    let mut chosen_req_auth = None;
    let mut chosen_env_key = None;
    if let Some(ref mp) = top_model_provider {
        if let Some((_, burl, req_auth, env_key)) =
            provider_sections.iter().find(|(n, _, _, _)| n == mp)
        {
            if burl.is_some() {
                chosen_base = burl.clone();
            }
            chosen_req_auth = *req_auth;
            chosen_env_key = env_key.clone();
        }
    }

    (top_model_provider, chosen_base, chosen_req_auth, chosen_env_key)
}

fn strip_toml_inline_comment(s: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else if ch == '"' {
            in_double = true;
        } else if ch == '\'' {
            in_single = true;
        } else if ch == '#' {
            return &s[..idx];
        }
    }
    s
}

/// 检测 OpenAI Codex CLI 当前是官方 ChatGPT/Codex 订阅渠道还是第三方 API
pub fn detect_codex_channel_from_inputs(
    config_toml_raw: Option<&str>,
    auth_json_raw: Option<&str>,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> CliChannelKind {
    // 1. 环境变量覆盖了非官方 OpenAI Base URL
    for url_key in ["OPENAI_BASE_URL", "OPENAI_API_BASE", "CODEX_BASE_URL"] {
        if let Some(url) = env_lookup(url_key) {
            if !is_official_endpoint_url(&url, &["openai.com", "chatgpt.com"]) {
                return CliChannelKind::ThirdPartyApi;
            }
        }
    }

    // 2. 检查 config.toml 的 model_provider / base_url / requires_openai_auth / env_key
    if let Some(cfg) = config_toml_raw {
        let (provider_name, base_url, requires_openai_auth, env_key) =
            parse_codex_config_channel_hints(cfg);
        if let Some(url) = base_url {
            if !is_official_endpoint_url(&url, &["openai.com", "chatgpt.com"]) {
                return CliChannelKind::ThirdPartyApi;
            }
        }
        if requires_openai_auth == Some(false) {
            return CliChannelKind::ThirdPartyApi;
        }
        if let Some(ek) = env_key {
            if !ek.eq_ignore_ascii_case("OPENAI_API_KEY") {
                return CliChannelKind::ThirdPartyApi;
            }
        }
        if let Some(ref pn) = provider_name {
            let low = pn.to_ascii_lowercase();
            // 明确命名了非 OpenAI 第三方 provider 且未标明 requires_openai_auth = true
            if low != "openai" && low != "chatgpt" && requires_openai_auth != Some(true) {
                if low != "custom" || requires_openai_auth.is_some() {
                    return CliChannelKind::ThirdPartyApi;
                }
            }
        }
    }

    // 3. 检查 auth.json：ChatGPT OAuth 登录属于官方订阅渠道；纯 API Key 不存在 5h/周订阅额度
    if let Some(raw) = auth_json_raw {
        if let Ok(v) = serde_json::from_str::<Value>(raw) {
            let auth_mode = v
                .get("auth_mode")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let has_oauth = v
                .get("tokens")
                .and_then(|t| t.get("access_token"))
                .and_then(|s| s.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            let has_api_key = v
                .get("OPENAI_API_KEY")
                .and_then(|s| s.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);

            if auth_mode == "chatgpt" || (has_oauth && auth_mode != "apikey") {
                return CliChannelKind::Official;
            }
            if auth_mode == "apikey" || has_api_key {
                return CliChannelKind::ThirdPartyApi;
            }
        }
    }

    CliChannelKind::Unknown
}

/// 检测 Antigravity (`agy`) CLI 当前是否为官方渠道
pub fn detect_agy_channel_from_inputs(
    settings_raw: Option<&str>,
    has_oauth_token_file: bool,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> CliChannelKind {
    for url_key in [
        "ANTIGRAVITY_API_BASE_URL",
        "GOOGLE_GEMINI_BASE_URL",
        "GEMINI_API_BASE_URL",
        "CODE_ASSIST_ENDPOINT",
    ] {
        if let Some(url) = env_lookup(url_key) {
            if !is_official_endpoint_url(
                &url,
                &["google.com", "googleapis.com", "antigravity.google"],
            ) {
                return CliChannelKind::ThirdPartyApi;
            }
        }
    }

    if let Some(raw) = settings_raw {
        let cleaned = strip_json_trailing_commas(raw);
        if let Ok(v) = serde_json::from_str::<Value>(&cleaned) {
            for key in ["apiBaseUrl", "baseUrl", "base_url", "endpoint"] {
                if let Some(url) = v.get(key).and_then(|x| x.as_str()) {
                    if !url.trim().is_empty()
                        && !is_official_endpoint_url(
                            url,
                            &["google.com", "googleapis.com", "antigravity.google"],
                        )
                    {
                        return CliChannelKind::ThirdPartyApi;
                    }
                }
            }
            if let Some(sel) = v
                .get("security")
                .and_then(|s| s.get("auth"))
                .and_then(|a| a.get("selectedType"))
                .and_then(|x| x.as_str())
            {
                let low = sel.to_ascii_lowercase();
                if low.contains("api-key") || low.contains("apikey") || low.contains("custom") {
                    return CliChannelKind::ThirdPartyApi;
                }
                if low.contains("oauth") {
                    return CliChannelKind::Official;
                }
            }
        }
    }

    if has_oauth_token_file {
        CliChannelKind::Official
    } else {
        CliChannelKind::Unknown
    }
}

/// 检测 Cursor CLI 当前是否为官方渠道
pub fn detect_cursor_channel_from_inputs(
    cli_config_raw: Option<&str>,
    has_local_cursor_auth: bool,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> CliChannelKind {
    if let Some(url) = env_lookup("CURSOR_API_ENDPOINT") {
        if !is_official_endpoint_url(&url, &["cursor.sh", "cursor.com"]) {
            return CliChannelKind::ThirdPartyApi;
        }
    }

    let mut has_auth_info = false;
    if let Some(raw) = cli_config_raw {
        let cleaned = strip_json_trailing_commas(raw);
        if let Ok(v) = serde_json::from_str::<Value>(&cleaned) {
            for key in ["endpoint", "apiEndpoint", "baseUrl", "apiBaseUrl"] {
                if let Some(url) = v.get(key).and_then(|x| x.as_str()) {
                    if !url.trim().is_empty()
                        && !is_official_endpoint_url(url, &["cursor.sh", "cursor.com"])
                    {
                        return CliChannelKind::ThirdPartyApi;
                    }
                }
            }
            if let Some(url) = v
                .get("serverConfigCache")
                .and_then(|s| s.get("backendUrl"))
                .and_then(|x| x.as_str())
            {
                if !url.trim().is_empty()
                    && !is_official_endpoint_url(url, &["cursor.sh", "cursor.com"])
                {
                    return CliChannelKind::ThirdPartyApi;
                }
            }
            has_auth_info = v
                .get("authInfo")
                .and_then(|a| a.get("email").or_else(|| a.get("authId")))
                .and_then(|x| x.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
        }
    }

    if has_local_cursor_auth || has_auth_info || env_lookup("CURSOR_API_KEY").is_some() {
        CliChannelKind::Official
    } else {
        CliChannelKind::Unknown
    }
}

/// 综合本机配置文件与环境变量，检测指定 CLI Provider 是否走官方渠道
pub fn detect_cli_channel_kind(kind: AgentProviderKind, home: Option<&Path>) -> CliChannelKind {
    let env_fn = |k: &str| non_empty_env(k);
    match kind {
        AgentProviderKind::ClaudeCodeCli => {
            let settings_raw = home
                .map(|h| h.join(".claude").join("settings.json"))
                .and_then(|p| fs::read_to_string(p).ok());
            let creds_raw = home
                .map(|h| h.join(".claude").join(".credentials.json"))
                .and_then(|p| fs::read_to_string(p).ok());
            detect_claude_channel_from_inputs(
                settings_raw.as_deref(),
                creds_raw.as_deref(),
                &env_fn,
            )
        }
        AgentProviderKind::OpenAiCodexCli => {
            let cfg_raw = home
                .map(|h| h.join(".codex").join("config.toml"))
                .and_then(|p| fs::read_to_string(p).ok());
            let auth_raw = home
                .map(|h| h.join(".codex").join("auth.json"))
                .and_then(|p| fs::read_to_string(p).ok());
            detect_codex_channel_from_inputs(cfg_raw.as_deref(), auth_raw.as_deref(), &env_fn)
        }
        AgentProviderKind::GoogleAntigravityAcp => {
            let agy_dir = home.map(|h| h.join(".gemini").join("antigravity-cli"));
            let settings_raw = agy_dir
                .as_ref()
                .map(|d| d.join("settings.json"))
                .and_then(|p| fs::read_to_string(p).ok());
            let has_oauth = agy_dir
                .as_ref()
                .map(|d| d.join("antigravity-oauth-token").is_file())
                .unwrap_or(false);
            detect_agy_channel_from_inputs(settings_raw.as_deref(), has_oauth, &env_fn)
        }
        AgentProviderKind::CursorCli | AgentProviderKind::CursorInlineEngine => {
            let cli_cfg_raw = home
                .map(|h| h.join(".cursor").join("cli-config.json"))
                .and_then(|p| fs::read_to_string(p).ok());
            let has_local_auth = has_cursor_local_auth_files(home);
            detect_cursor_channel_from_inputs(cli_cfg_raw.as_deref(), has_local_auth, &env_fn)
        }
        AgentProviderKind::CustomLlmApi => CliChannelKind::ThirdPartyApi,
    }
}

fn cursor_auth_candidate_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            dirs.push(PathBuf::from(appdata).join("Cursor"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local).join("cursor-agent"));
        }
    }
    if let Some(h) = home {
        dirs.push(h.join(".config").join("cursor"));
        dirs.push(h.join(".cursor"));
        #[cfg(target_os = "macos")]
        dirs.push(
            h.join("Library")
                .join("Application Support")
                .join("Cursor"),
        );
    }
    dirs
}

fn has_cursor_local_auth_files(home: Option<&Path>) -> bool {
    for dir in cursor_auth_candidate_dirs(home) {
        if dir.join("auth.dpapi").is_file() || dir.join("auth.json").is_file() {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// ISO-8601 / RFC-3339 时间戳解析（零外部依赖，精确处理闰年与时区偏移）
// ---------------------------------------------------------------------------

/// 将 ISO-8601 / RFC-3339 字符串（如 `"2026-12-13T10:40:07Z"`、`"2026-12-13T18:40:07.123+08:00"`）解析为 Unix 秒（UTC）
pub fn parse_iso8601_utc_to_unix_secs(input: &str) -> Option<i64> {
    let s = input.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let minute: i64 = s[14..16].parse().ok()?;
    let second: i64 = s[17..19].parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let mut rest = &s[19..];
    // 跳过可选小数秒（如 `.123456`）
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        rest = &after_dot[digits..];
    }

    let tz_offset_secs: i64 = if rest.is_empty() || rest.eq_ignore_ascii_case("z") {
        0
    } else if rest.len() >= 6 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign: i64 = if rest.starts_with('+') { 1 } else { -1 };
        let tzh: i64 = rest[1..3].parse().ok()?;
        let tzm: i64 = if rest.as_bytes()[3] == b':' {
            rest[4..6].parse().ok()?
        } else {
            rest[3..5].parse().ok()?
        };
        sign * (tzh * 3600 + tzm * 60)
    } else {
        0
    };

    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3_600 + minute * 60 + second - tz_offset_secs;
    Some(secs)
}

/// Howard Hinnant `days_from_civil`：返回自 1970-01-01 起的天数
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

// ---------------------------------------------------------------------------
// 各官方渠道 JSON 响应解析器
// ---------------------------------------------------------------------------

/// 解析 `agy usage --json` 输出
pub fn parse_agy_usage_json(raw: &str, now_secs: i64) -> Option<ProviderQuotaInfo> {
    let v: Value = serde_json::from_str(raw.trim()).ok()?;
    let groups = v
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(|g| g.as_array())?;

    let mut windows = Vec::new();
    for group in groups {
        let gname = group
            .get("name")
            .and_then(|s| s.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let gdesc = group
            .get("description")
            .and_then(|s| s.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let Some(buckets) = group.get("buckets").and_then(|b| b.as_array()) else {
            continue;
        };
        for bucket in buckets {
            let Some(frac) = bucket.get("remaining_fraction").and_then(|f| f.as_f64()) else {
                continue;
            };
            let remaining_percent = (frac * 100.0).clamp(0.0, 100.0) as f32;
            let win_str = bucket
                .get("window")
                .and_then(|w| w.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let kind = parse_window_kind_tag(&win_str, bucket.get("name").and_then(|n| n.as_str()));
            let reset_at_unix_secs = bucket
                .get("reset_time")
                .and_then(|r| r.as_str())
                .and_then(parse_iso8601_utc_to_unix_secs);
            windows.push(QuotaWindow {
                group_name: gname.clone(),
                group_models_hint: gdesc.clone(),
                kind,
                remaining_percent,
                reset_at_unix_secs,
            });
        }
    }

    if windows.is_empty() {
        return None;
    }

    Some(ProviderQuotaInfo {
        channel: CliChannelKind::Official,
        plan_label: None,
        windows,
        updated_at_unix_secs: now_secs,
    })
}

fn parse_window_kind_tag(win_tag: &str, name_opt: Option<&str>) -> QuotaWindowKind {
    if let Some(hours_str) = win_tag.strip_suffix('h') {
        if let Ok(h) = hours_str.parse::<u32>() {
            if h > 0 {
                return QuotaWindowKind::Hourly(h);
            }
        }
    }
    if win_tag.contains("week") || win_tag == "7d" {
        return QuotaWindowKind::Weekly;
    }
    if win_tag.contains("month") || win_tag == "30d" {
        return QuotaWindowKind::Monthly;
    }
    if win_tag.contains("day") || win_tag == "1d" || win_tag == "24h" {
        return QuotaWindowKind::Daily;
    }
    if let Some(name) = name_opt {
        let low = name.to_ascii_lowercase();
        if low.contains("five hour") || low.contains("5-hour") || low.contains("5 hour") {
            return QuotaWindowKind::Hourly(5);
        }
        if low.contains("week") {
            return QuotaWindowKind::Weekly;
        }
        if low.contains("month") {
            return QuotaWindowKind::Monthly;
        }
        if low.contains("day") || low.contains("daily") {
            return QuotaWindowKind::Daily;
        }
    }
    QuotaWindowKind::Other
}

fn window_kind_from_duration_secs(secs: i64) -> QuotaWindowKind {
    if secs <= 0 {
        return QuotaWindowKind::Other;
    }
    if secs < 86_400 {
        let hours = ((secs + 1800) / 3600).max(1) as u32;
        QuotaWindowKind::Hourly(hours)
    } else if secs <= 172_800 {
        QuotaWindowKind::Daily
    } else if secs <= 10 * 86_400 {
        QuotaWindowKind::Weekly
    } else {
        QuotaWindowKind::Monthly
    }
}

/// 解析 OpenAI Codex 官方 `https://chatgpt.com/backend-api/wham/usage` 响应
pub fn parse_codex_wham_usage_json(raw: &str, now_secs: i64) -> Option<ProviderQuotaInfo> {
    let v: Value = serde_json::from_str(raw.trim()).ok()?;
    let rl = v.get("rate_limit")?;
    let plan_label = v
        .get("plan_type")
        .and_then(|p| p.as_str())
        .map(capitalize_plan_name)
        .filter(|s| !s.is_empty());

    let mut windows = Vec::new();
    for key in ["primary_window", "secondary_window"] {
        let Some(w) = rl.get(key) else {
            continue;
        };
        if w.is_null() {
            continue;
        }
        let Some(used_pct) = w.get("used_percent").and_then(|u| u.as_f64()) else {
            continue;
        };
        let remaining_percent = (100.0 - used_pct).clamp(0.0, 100.0) as f32;
        let window_secs = w
            .get("limit_window_seconds")
            .and_then(|s| s.as_i64())
            .unwrap_or(if key == "primary_window" {
                18_000
            } else {
                604_800
            });
        let kind = window_kind_from_duration_secs(window_secs);
        let reset_at_unix_secs = w.get("reset_at").and_then(|r| r.as_i64()).or_else(|| {
            w.get("reset_after_seconds")
                .and_then(|s| s.as_i64())
                .map(|after| now_secs + after)
        });
        windows.push(QuotaWindow {
            group_name: None,
            group_models_hint: None,
            kind,
            remaining_percent,
            reset_at_unix_secs,
        });
    }

    if windows.is_empty() {
        return None;
    }

    Some(ProviderQuotaInfo {
        channel: CliChannelKind::Official,
        plan_label,
        windows,
        updated_at_unix_secs: now_secs,
    })
}

/// 解析 Codex 本地会话 JSONL 中最后一条 `rate_limits` 快照（离线/API 超时兜底）
pub fn parse_codex_session_rate_limits_line(line: &str, now_secs: i64) -> Option<ProviderQuotaInfo> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    let rl = v
        .get("payload")
        .and_then(|p| p.get("rate_limits"))
        .or_else(|| v.get("rate_limits"))?;
    if rl.is_null() {
        return None;
    }
    let plan_label = rl
        .get("plan_type")
        .and_then(|p| p.as_str())
        .map(capitalize_plan_name)
        .filter(|s| !s.is_empty());

    let mut windows = Vec::new();
    for (key, default_mins) in [("primary", 300i64), ("secondary", 10_080i64)] {
        let Some(w) = rl.get(key) else {
            continue;
        };
        if w.is_null() {
            continue;
        }
        let Some(used_pct) = w.get("used_percent").and_then(|u| u.as_f64()) else {
            continue;
        };
        let remaining_percent = (100.0 - used_pct).clamp(0.0, 100.0) as f32;
        let mins = w
            .get("window_minutes")
            .and_then(|m| m.as_i64())
            .unwrap_or(default_mins);
        let kind = window_kind_from_duration_secs(mins * 60);
        let reset_at_unix_secs = w.get("resets_at").and_then(|r| r.as_i64());
        windows.push(QuotaWindow {
            group_name: None,
            group_models_hint: None,
            kind,
            remaining_percent,
            reset_at_unix_secs,
        });
    }

    if windows.is_empty() {
        return None;
    }

    Some(ProviderQuotaInfo {
        channel: CliChannelKind::Official,
        plan_label,
        windows,
        updated_at_unix_secs: now_secs,
    })
}

/// 解析 Claude Code 官方 `https://api.anthropic.com/api/oauth/usage` 响应
pub fn parse_claude_oauth_usage_json(raw: &str, now_secs: i64) -> Option<ProviderQuotaInfo> {
    let v: Value = serde_json::from_str(raw.trim()).ok()?;
    let mut windows = Vec::new();

    for (field, kind) in [
        ("five_hour", QuotaWindowKind::Hourly(5)),
        ("seven_day", QuotaWindowKind::Weekly),
    ] {
        let Some(obj) = v.get(field) else {
            continue;
        };
        if obj.is_null() {
            continue;
        }
        let Some(util) = obj.get("utilization").and_then(|u| u.as_f64()) else {
            continue;
        };
        let remaining_percent = (100.0 - util).clamp(0.0, 100.0) as f32;
        let reset_at_unix_secs = obj
            .get("resets_at")
            .and_then(|r| r.as_str())
            .and_then(parse_iso8601_utc_to_unix_secs);
        windows.push(QuotaWindow {
            group_name: None,
            group_models_hint: None,
            kind,
            remaining_percent,
            reset_at_unix_secs,
        });
    }

    if windows.is_empty() {
        return None;
    }

    Some(ProviderQuotaInfo {
        channel: CliChannelKind::Official,
        plan_label: None,
        windows,
        updated_at_unix_secs: now_secs,
    })
}

/// 解析 Cursor 官方 `GetCurrentPeriodUsage` Connect-JSON 响应
pub fn parse_cursor_usage_json(raw: &str, now_secs: i64) -> Option<ProviderQuotaInfo> {
    let v: Value = serde_json::from_str(raw.trim()).ok()?;
    if v.get("enabled").and_then(|b| b.as_bool()) == Some(false) {
        return None;
    }
    let plan = v.get("planUsage")?;
    let used_pct = plan
        .get("totalPercentUsed")
        .and_then(|x| x.as_f64())
        .or_else(|| plan.get("apiPercentUsed").and_then(|x| x.as_f64()))
        .or_else(|| plan.get("autoPercentUsed").and_then(|x| x.as_f64()))?;
    let remaining_percent = (100.0 - used_pct).clamp(0.0, 100.0) as f32;

    let parse_ms = |key: &str| -> Option<i64> {
        v.get(key).and_then(|val| {
            val.as_i64()
                .or_else(|| val.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
    };
    let start_ms = parse_ms("billingCycleStart");
    let end_ms = parse_ms("billingCycleEnd");
    let cycle_secs = match (start_ms, end_ms) {
        (Some(s), Some(e)) if e > s => (e - s) / 1000,
        _ => 30 * 86_400,
    };
    let kind = window_kind_from_duration_secs(cycle_secs);
    let reset_at_unix_secs = end_ms.map(|e| e / 1000);

    Some(ProviderQuotaInfo {
        channel: CliChannelKind::Official,
        plan_label: None,
        windows: vec![QuotaWindow {
            group_name: None,
            group_models_hint: None,
            kind,
            remaining_percent,
            reset_at_unix_secs,
        }],
        updated_at_unix_secs: now_secs,
    })
}

fn capitalize_plan_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    format!("{}{}", first.to_ascii_uppercase(), chars.as_str().to_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// 后台网络/CLI 额度探测执行器
// ---------------------------------------------------------------------------

/// 探测单个 CLI Provider 的渠道类型及官方剩余额度。
/// 若判定为第三方 API，则不发起任何额度请求，直接返回 `ThirdPartyApi` 状态（windows 为空）。
pub fn probe_provider_quota(
    kind: AgentProviderKind,
    bin: Option<&Path>,
) -> Option<ProviderQuotaInfo> {
    let home = user_home_dir();
    let now_secs = now_unix_secs();
    let channel = detect_cli_channel_kind(kind, home.as_deref());
    if channel != CliChannelKind::Official {
        return Some(ProviderQuotaInfo {
            channel,
            plan_label: None,
            windows: Vec::new(),
            updated_at_unix_secs: now_secs,
        });
    }

    let fetched = match kind {
        AgentProviderKind::GoogleAntigravityAcp => {
            bin.and_then(|b| fetch_agy_official_quota(b, now_secs))
        }
        AgentProviderKind::OpenAiCodexCli => {
            home.as_deref()
                .and_then(|h| fetch_codex_official_quota(h, now_secs))
        }
        AgentProviderKind::ClaudeCodeCli => {
            home.as_deref()
                .and_then(|h| fetch_claude_official_quota(h, now_secs))
        }
        AgentProviderKind::CursorCli | AgentProviderKind::CursorInlineEngine => {
            fetch_cursor_official_quota(home.as_deref(), now_secs)
        }
        AgentProviderKind::CustomLlmApi => None,
    };

    Some(fetched.unwrap_or(ProviderQuotaInfo {
        channel: CliChannelKind::Official,
        plan_label: None,
        windows: Vec::new(),
        updated_at_unix_secs: now_secs,
    }))
}

fn fetch_agy_official_quota(bin: &Path, now_secs: i64) -> Option<ProviderQuotaInfo> {
    suppress_agy_background_updater_window();
    let native_bin = resolve_native_agy_binary(bin);
    let output = run_quiet_cli(&native_bin, &["usage", "--json"])?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_agy_usage_json(&stdout, now_secs)
}

fn fetch_codex_official_quota(home: &Path, now_secs: i64) -> Option<ProviderQuotaInfo> {
    let auth_path = home.join(".codex").join("auth.json");
    if let Ok(raw) = fs::read_to_string(&auth_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            let access_token = v
                .get("tokens")
                .and_then(|t| t.get("access_token"))
                .and_then(|s| s.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            let account_id = v
                .get("tokens")
                .and_then(|t| t.get("account_id"))
                .and_then(|s| s.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());

            if let Some(token) = access_token {
                let mut headers = vec![
                    ("Authorization".to_string(), format!("Bearer {token}")),
                    ("Accept".to_string(), "application/json".to_string()),
                ];
                if let Some(acct) = account_id {
                    headers.push(("ChatGPT-Account-Id".to_string(), acct.to_string()));
                }
                if let Some(body) =
                    run_curl_request("GET", "https://chatgpt.com/backend-api/wham/usage", &headers, None)
                {
                    if let Some(parsed) = parse_codex_wham_usage_json(&body, now_secs) {
                        return Some(parsed);
                    }
                }
            }
        }
    }

    // 离线或网络超时兜底：从最近会话 JSONL 中读取最新一条 rate_limits
    read_latest_codex_session_quota(home, now_secs)
}

fn read_latest_codex_session_quota(home: &Path, now_secs: i64) -> Option<ProviderQuotaInfo> {
    let sessions_root = home.join(".codex").join("sessions");
    if !sessions_root.is_dir() {
        return None;
    }
    let mut jsonl_files: Vec<(SystemTime, PathBuf)> = Vec::new();
    collect_recent_jsonl(&sessions_root, 0, &mut jsonl_files);
    jsonl_files.sort_by(|a, b| b.0.cmp(&a.0));

    for (_, path) in jsonl_files.into_iter().take(4) {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        for line in raw.lines().rev() {
            if !line.contains("\"rate_limits\"") {
                continue;
            }
            if let Some(parsed) = parse_codex_session_rate_limits_line(line, now_secs) {
                return Some(parsed);
            }
        }
    }
    None
}

fn collect_recent_jsonl(dir: &Path, depth: usize, out: &mut Vec<(SystemTime, PathBuf)>) {
    if depth > 4 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            let name = entry.file_name().to_string_lossy().to_string();
            subdirs.push((name, p));
        } else if ft.is_file() && p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            out.push((mtime, p));
        }
    }
    // 年/月/日目录按名称降序仅遍历最近的几个目录，避免全盘扫描历史会话
    subdirs.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, sub) in subdirs.into_iter().take(3) {
        collect_recent_jsonl(&sub, depth + 1, out);
    }
}

fn fetch_claude_official_quota(home: &Path, now_secs: i64) -> Option<ProviderQuotaInfo> {
    let creds_path = home.join(".claude").join(".credentials.json");
    let raw = fs::read_to_string(&creds_path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let token = v
        .get("claudeAiOauth")
        .and_then(|o| o.get("accessToken"))
        .and_then(|s| s.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())?;

    let headers = vec![
        ("Authorization".to_string(), format!("Bearer {token}")),
        ("anthropic-beta".to_string(), "oauth-2025-04-20".to_string()),
        ("Accept".to_string(), "application/json".to_string()),
        ("User-Agent".to_string(), "claude-code/2.1.0".to_string()),
    ];
    let body = run_curl_request(
        "GET",
        "https://api.anthropic.com/api/oauth/usage",
        &headers,
        None,
    )?;
    parse_claude_oauth_usage_json(&body, now_secs)
}

fn fetch_cursor_official_quota(home: Option<&Path>, now_secs: i64) -> Option<ProviderQuotaInfo> {
    let token = read_cursor_access_token(home)?;
    let headers = vec![
        ("Authorization".to_string(), format!("Bearer {token}")),
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Connect-Protocol-Version".to_string(), "1".to_string()),
    ];
    let body = run_curl_request(
        "POST",
        "https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage",
        &headers,
        Some("{}"),
    )?;
    parse_cursor_usage_json(&body, now_secs)
}

fn read_cursor_access_token(home: Option<&Path>) -> Option<String> {
    // 1. 优先读取明文 auth.json
    for dir in cursor_auth_candidate_dirs(home) {
        let plain_path = dir.join("auth.json");
        if let Ok(raw) = fs::read_to_string(&plain_path) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(tok) = v
                    .get("accessToken")
                    .and_then(|x| x.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    return Some(tok.to_string());
                }
            }
        }
    }

    // 2. Windows 上 Cursor CLI 默认使用当前用户 DPAPI 保存 auth.dpapi (`{"version":1,"dpapi":"<b64>"}`)
    #[cfg(target_os = "windows")]
    for dir in cursor_auth_candidate_dirs(home) {
        let dpapi_path = dir.join("auth.dpapi");
        if let Ok(raw) = fs::read_to_string(&dpapi_path) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(b64) = v.get("dpapi").and_then(|x| x.as_str()) {
                    if let Some(cipher) = decode_base64(b64) {
                        if let Some(plain_bytes) = dpapi_unprotect_current_user(&cipher) {
                            if let Ok(plain_str) = String::from_utf8(plain_bytes) {
                                if let Ok(inner) = serde_json::from_str::<Value>(&plain_str) {
                                    if let Some(tok) = inner
                                        .get("accessToken")
                                        .and_then(|x| x.as_str())
                                        .map(|s| s.trim())
                                        .filter(|s| !s.is_empty())
                                    {
                                        return Some(tok.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. 回退到环境变量 CURSOR_API_KEY
    non_empty_env("CURSOR_API_KEY")
}

#[cfg(target_os = "windows")]
fn dpapi_unprotect_current_user(data: &[u8]) -> Option<Vec<u8>> {
    use std::ffi::c_void;
    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }
    #[link(name = "crypt32")]
    extern "system" {
        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(hmem: *mut c_void) -> *mut c_void;
    }

    if data.is_empty() {
        return None;
    }
    let mut in_buf = data.to_vec();
    let in_blob = DataBlob {
        cb_data: in_buf.len() as u32,
        pb_data: in_buf.as_mut_ptr(),
    };
    let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: std::ptr::null_mut(),
    };
    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 || out_blob.pb_data.is_null() {
        return None;
    }
    let bytes = unsafe {
        let slice = std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize);
        let vec = slice.to_vec();
        LocalFree(out_blob.pb_data as *mut c_void);
        vec
    };
    Some(bytes)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\r' | b'\n' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

fn run_curl_request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&str>,
) -> Option<String> {
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "--max-time", "6", "-X", method, url]);
    for (k, v) in headers {
        cmd.arg("-H").arg(format!("{k}: {v}"));
    }
    if let Some(b) = body {
        cmd.arg("-d").arg(b);
    }
    cmd.stdin(Stdio::null());
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn run_quiet_cli(bin: &Path, args: &[&str]) -> Option<std::process::Output> {
    #[cfg(target_os = "windows")]
    {
        let ext = bin
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "cmd" || ext == "bat" {
            return Command::new("cmd")
                .arg("/C")
                .arg(bin)
                .args(args)
                .stdin(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .ok();
        }
        Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_endpoint_host_validation_blocks_third_party_and_spoofing() {
        assert!(is_official_endpoint_url("", &["anthropic.com"]));
        assert!(is_official_endpoint_url(
            "https://api.anthropic.com/v1",
            &["anthropic.com"]
        ));
        assert!(is_official_endpoint_url(
            "https://chatgpt.com/backend-api",
            &["openai.com", "chatgpt.com"]
        ));
        assert!(is_official_endpoint_url(
            "https://api2.cursor.sh",
            &["cursor.sh", "cursor.com"]
        ));

        // 第三方代理与本地中转
        assert!(!is_official_endpoint_url(
            "http://127.0.0.1:15721",
            &["anthropic.com"]
        ));
        assert!(!is_official_endpoint_url(
            "http://localhost:3456/v1",
            &["openai.com"]
        ));
        assert!(!is_official_endpoint_url(
            "https://openrouter.ai/api/v1",
            &["openai.com", "chatgpt.com"]
        ));
        // 子串域名欺骗
        assert!(!is_official_endpoint_url(
            "https://api.openai.com.evil.example/v1",
            &["openai.com"]
        ));
    }

    #[test]
    fn claude_channel_detects_third_party_base_url_and_official_oauth() {
        let no_env = |_: &str| None;

        // 第三方中转配置（如 127.0.0.1:15721）
        let third_party_settings = r#"{
            "env": {
                "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721",
                "ANTHROPIC_AUTH_TOKEN": "sk-test"
            }
        }"#;
        assert_eq!(
            detect_claude_channel_from_inputs(Some(third_party_settings), None, &no_env),
            CliChannelKind::ThirdPartyApi
        );

        // Bedrock / Vertex 也归类为非官方订阅渠道
        let bedrock_settings = r#"{"env": {"CLAUDE_CODE_USE_BEDROCK": "1"}}"#;
        let oauth_creds = r#"{"claudeAiOauth": {"accessToken": "tok-123"}}"#;
        assert_eq!(
            detect_claude_channel_from_inputs(Some(bedrock_settings), Some(oauth_creds), &no_env),
            CliChannelKind::ThirdPartyApi
        );

        // 纯官方 OAuth（无第三方 base_url）
        let official_settings = r#"{"env": {"API_TIMEOUT_MS": "600000"}}"#;
        assert_eq!(
            detect_claude_channel_from_inputs(Some(official_settings), Some(oauth_creds), &no_env),
            CliChannelKind::Official
        );
    }

    #[test]
    fn codex_channel_distinguishes_official_chatgpt_from_third_party_provider() {
        let no_env = |_: &str| None;
        let chatgpt_auth = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"abc","account_id":"acc1"}}"#;

        // 本机常见的 custom + requires_openai_auth=true 且无第三方 base_url -> 官方渠道
        let official_toml = r#"
model_provider = "custom"
[model_providers.custom]
name = "OpenAI"
requires_openai_auth = true
wire_api = "responses"
"#;
        assert_eq!(
            detect_codex_channel_from_inputs(Some(official_toml), Some(chatgpt_auth), &no_env),
            CliChannelKind::Official
        );

        // 自定义第三方 base_url -> 第三方 API
        let proxy_toml = r#"
model_provider = "custom"
[model_providers.custom]
name = "Relay"
base_url = "https://relay.example.com/v1"
requires_openai_auth = true
"#;
        assert_eq!(
            detect_codex_channel_from_inputs(Some(proxy_toml), Some(chatgpt_auth), &no_env),
            CliChannelKind::ThirdPartyApi
        );

        // 纯 API Key 模式 -> 非官方订阅额度
        let apikey_auth = r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-xxx"}"#;
        assert_eq!(
            detect_codex_channel_from_inputs(None, Some(apikey_auth), &no_env),
            CliChannelKind::ThirdPartyApi
        );
    }

    #[test]
    fn parse_iso8601_utc_and_offsets_accurately() {
        assert_eq!(
            parse_iso8601_utc_to_unix_secs("1970-01-01T00:00:00Z"),
            Some(0)
        );
        assert_eq!(
            parse_iso8601_utc_to_unix_secs("2026-12-13T10:40:07Z"),
            parse_iso8601_utc_to_unix_secs("2026-12-13T18:40:07+08:00")
        );
        assert_eq!(
            parse_iso8601_utc_to_unix_secs("2026-12-13T10:40:07.987654Z"),
            parse_iso8601_utc_to_unix_secs("2026-12-13T10:40:07Z")
        );
    }

    #[test]
    fn parse_agy_usage_json_and_filter_by_active_model() {
        let raw = r#"{
            "status":"SUCCESS",
            "command":{
                "name":"usage",
                "data":{
                    "groups":[
                        {
                            "name":"Gemini Models",
                            "description":"Models within this group: Gemini 4 Neon, Gemini 4 Hydrogen",
                            "buckets":[
                                {"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.24,"reset_time":"2026-12-13T10:40:07Z"},
                                {"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.98,"reset_time":"2026-12-13T12:47:40Z"}
                            ]
                        },
                        {
                            "name":"Claude and GPT models",
                            "description":"Models within this group: Claude Opus 5.5, Claude Sonnet 5.5",
                            "buckets":[
                                {"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1.0,"reset_time":"2026-12-16T14:33:54Z"},
                                {"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1.0}
                            ]
                        }
                    ]
                }
            }
        }"#;
        let info = parse_agy_usage_json(raw, 1_797_148_000).expect("should parse agy usage");
        assert!(info.should_display());
        assert_eq!(info.windows.len(), 4);

        let gem = info.windows_for_model("Gemini 4 Hydrogen (High)");
        assert_eq!(gem.len(), 2);
        assert_eq!(gem[0].kind, QuotaWindowKind::Hourly(5));
        assert_eq!(gem[0].remaining_pct_rounded(), 98);
        assert_eq!(gem[1].kind, QuotaWindowKind::Weekly);
        assert_eq!(gem[1].remaining_pct_rounded(), 24);

        let claude = info.windows_for_model("Claude Opus 5.5 (High)");
        assert_eq!(claude.len(), 2);
        assert_eq!(claude[0].remaining_pct_rounded(), 100);
        assert_eq!(claude[1].remaining_pct_rounded(), 100);
    }

    #[test]
    fn parse_codex_wham_and_session_fallback() {
        let wham = r#"{
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {"used_percent": 15, "limit_window_seconds": 18000, "reset_at": 1797166182},
                "secondary_window": {"used_percent": 40, "limit_window_seconds": 604800, "reset_at": 1797709340}
            }
        }"#;
        let info = parse_codex_wham_usage_json(wham, 1_797_150_000).expect("parse wham");
        assert_eq!(info.plan_label.as_deref(), Some("Plus"));
        let wins = info.windows_for_model("gpt-5-codex");
        assert_eq!(wins.len(), 2);
        assert_eq!(wins[0].kind, QuotaWindowKind::Hourly(5));
        assert_eq!(wins[0].remaining_pct_rounded(), 85);
        assert_eq!(wins[1].kind, QuotaWindowKind::Weekly);
        assert_eq!(wins[1].remaining_pct_rounded(), 60);

        let line = r#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":25.0,"window_minutes":300,"resets_at":1797122538},"secondary":{"used_percent":10.0,"window_minutes":10080,"resets_at":1797709338},"plan_type":"pro"}}}"#;
        let fb = parse_codex_session_rate_limits_line(line, 1_797_100_000).expect("parse fallback");
        assert_eq!(fb.plan_label.as_deref(), Some("Pro"));
        assert_eq!(fb.windows[0].remaining_pct_rounded(), 75);
        assert_eq!(fb.windows[1].remaining_pct_rounded(), 90);
    }

    #[test]
    fn parse_claude_and_cursor_usage_payloads() {
        let claude = r#"{
            "five_hour": {"utilization": 22.5, "resets_at": "2026-12-13T12:00:00Z"},
            "seven_day": {"utilization": 61.0, "resets_at": "2026-12-18T00:00:00Z"}
        }"#;
        let ci = parse_claude_oauth_usage_json(claude, 1_797_148_000).expect("parse claude");
        let cw = ci.windows_for_model("sonnet");
        assert_eq!(cw.len(), 2);
        assert_eq!(cw[0].kind, QuotaWindowKind::Hourly(5));
        assert_eq!(cw[0].remaining_pct_rounded(), 78);
        assert_eq!(cw[1].kind, QuotaWindowKind::Weekly);
        assert_eq!(cw[1].remaining_pct_rounded(), 39);

        let cursor = r#"{
            "billingCycleStart": "1797088096503",
            "billingCycleEnd": "1797692896503",
            "planUsage": {"totalPercentUsed": 1.16},
            "enabled": true
        }"#;
        let cui = parse_cursor_usage_json(cursor, 1_797_148_000).expect("parse cursor");
        assert_eq!(cui.windows.len(), 1);
        assert_eq!(cui.windows[0].kind, QuotaWindowKind::Weekly);
        assert_eq!(cui.windows[0].remaining_pct_rounded(), 99);
    }

    #[test]
    fn third_party_quota_never_displays_even_if_windows_exist() {
        let q = ProviderQuotaInfo {
            channel: CliChannelKind::ThirdPartyApi,
            plan_label: None,
            windows: vec![QuotaWindow {
                group_name: None,
                group_models_hint: None,
                kind: QuotaWindowKind::Weekly,
                remaining_percent: 50.0,
                reset_at_unix_secs: None,
            }],
            updated_at_unix_secs: 0,
        };
        assert!(!q.should_display());
        assert!(q.windows_for_model("any").is_empty());
        assert!(q.grouped_windows().is_empty());
    }

    #[test]
    fn countdown_formatting_covers_days_hours_minutes_and_expired() {
        let w = QuotaWindow {
            group_name: None,
            group_models_hint: None,
            kind: QuotaWindowKind::Hourly(5),
            remaining_percent: 80.0,
            reset_at_unix_secs: Some(1_000_000 + 3 * 86_400 + 6 * 3_600),
        };
        assert_eq!(w.format_reset_countdown(1_000_000, true).as_deref(), Some("3d6h"));

        let w2 = QuotaWindow {
            reset_at_unix_secs: Some(1_000_000 + 4 * 3_600 + 5 * 60),
            ..w.clone()
        };
        assert_eq!(w2.format_reset_countdown(1_000_000, true).as_deref(), Some("4h05m"));

        let w3 = QuotaWindow {
            reset_at_unix_secs: Some(1_000_000 - 10),
            ..w
        };
        assert_eq!(w3.format_reset_countdown(1_000_000, true).as_deref(), Some("即将重置"));
        assert_eq!(w3.format_reset_countdown(1_000_000, false).as_deref(), Some("soon"));
    }

    #[test]
    #[ignore]
    fn live_probe_local_machine_quotas_smoke() {
        let regs = crate::cli_discovery::discover_local_cli_registrations();
        let now = now_unix_secs();
        for reg in regs {
            let probed = probe_provider_quota(reg.kind, reg.binary_path.as_deref());
            eprintln!(
                "{:?}: avail={} channel={:?} probed={:?}",
                reg.kind, reg.available, reg.channel_kind, probed
            );
            if let Some(info) = probed {
                if info.should_display() {
                    for w in info.windows_for_model(&reg.active_model) {
                        eprintln!(
                            "   window={:?} rem={}% reset={:?}",
                            w.kind,
                            w.remaining_pct_rounded(),
                            w.format_reset_countdown(now, true)
                        );
                    }
                }
            }
        }
    }
}

use crate::cli_discovery::{resolve_agy_model_and_effort, resolve_cursor_model_id};
use crate::types::{
    AgentProviderKind, AgentRegistration, AgentSpeedStat, AgentWorkbenchMode, DispatchTaskKind,
    ModelSpeedTier, ReasoningEffort, SmartRouteDecision,
};
use std::collections::HashMap;

/// 生成按 `(Provider, Model)` 索引的速度统计键。
pub fn speed_stat_key(kind: AgentProviderKind, model: &str) -> String {
    let prov = format!("{kind:?}");
    let clean_model = model.trim().to_ascii_lowercase();
    if clean_model.is_empty() {
        prov
    } else {
        format!("{prov}::{clean_model}")
    }
}

/// 生成仅按 `Provider` 汇总的速度统计键（作为未观测模型的回退基准）。
pub fn provider_stat_key(kind: AgentProviderKind) -> String {
    format!("{kind:?}")
}

/// 记录一次成功调用的耗时（毫秒），使用指数移动平均（EMA）平滑抖动并清零连续失败计数。
pub fn record_latency_sample(
    stats: &mut HashMap<String, AgentSpeedStat>,
    kind: AgentProviderKind,
    model: &str,
    duration_ms: u64,
) {
    let ms = duration_ms.max(100) as f64;
    for key in [speed_stat_key(kind, model), provider_stat_key(kind)] {
        let entry = stats.entry(key).or_default();
        if entry.sample_count == 0 {
            entry.ema_latency_ms = ms;
        } else {
            entry.ema_latency_ms = entry.ema_latency_ms * 0.65 + ms * 0.35;
        }
        entry.sample_count = entry.sample_count.saturating_add(1);
        entry.last_latency_ms = duration_ms;
        entry.consecutive_failures = 0;
    }
}

/// 记录一次调用失败/异常，使调度器短期自动降权，避免反复把任务派发到报错 CLI。
pub fn record_failure_sample(
    stats: &mut HashMap<String, AgentSpeedStat>,
    kind: AgentProviderKind,
    model: &str,
) {
    for key in [speed_stat_key(kind, model), provider_stat_key(kind)] {
        let entry = stats.entry(key).or_default();
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
    }
}

/// 查询某 Agent 的展示用实测均速文案（如 `"2.1s"`）。
pub fn format_provider_speed_badge(
    stats: &HashMap<String, AgentSpeedStat>,
    kind: AgentProviderKind,
    model: &str,
) -> Option<String> {
    let stat = stats
        .get(&speed_stat_key(kind, model))
        .filter(|s| s.sample_count > 0)
        .or_else(|| stats.get(&provider_stat_key(kind)).filter(|s| s.sample_count > 0))?;
    if stat.consecutive_failures > 0 {
        return Some(format!("异常×{}", stat.consecutive_failures));
    }
    let secs = stat.ema_latency_ms / 1000.0;
    if secs < 10.0 {
        Some(format!("{secs:.1}s"))
    } else {
        Some(format!("{secs:.0}s"))
    }
}

/// 根据模型名称识别其速度/推理档位（按词元边界匹配，避免 `gemini` 误命中 `mini`）。
pub fn classify_model_speed_tier(_kind: AgentProviderKind, model: &str) -> ModelSpeedTier {
    let low = model.trim().to_ascii_lowercase();
    if low.is_empty() || low == "auto" || low == "default" {
        return ModelSpeedTier::Balanced;
    }
    let tokens: Vec<&str> = low
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let has_tok = |needle: &str| tokens.iter().any(|t| *t == needle);

    let is_ultra_fast_family = ["flash", "haiku", "mini", "argon", "lite", "nano", "composer"]
        .iter()
        .any(|m| has_tok(m));
    if is_ultra_fast_family {
        return ModelSpeedTier::UltraFast;
    }

    let is_deep = ["opus", "o3", "codex", "thinking", "xhigh", "max", "hydrogen"]
        .iter()
        .any(|m| has_tok(m));
    if is_deep {
        // Hydrogen Medium/Low 归为 Balanced；带 `-fast` 的重型推理模型也提升至 Balanced
        if (has_tok("hydrogen") && (has_tok("medium") || has_tok("low"))) || has_tok("fast") {
            return ModelSpeedTier::Balanced;
        }
        return ModelSpeedTier::DeepReasoning;
    }

    if has_tok("fast") || has_tok("low") {
        return ModelSpeedTier::UltraFast;
    }
    if has_tok("high") {
        return ModelSpeedTier::DeepReasoning;
    }
    ModelSpeedTier::Balanced
}

/// 判断用户输入是否属于明确的方案执行确认或指令。
pub fn is_explicit_plan_exec_command(prompt: &str) -> bool {
    let t = prompt.trim();
    let low = t.to_ascii_lowercase();
    if low == "/exec" || low.starts_with("/exec ") || low == "/implement" || low.starts_with("/apply ")
    {
        return true;
    }
    matches!(
        t,
        "执行" | "执行方案" | "按方案执行" | "开始执行" | "开始实施" | "确认执行" | "同意" | "就按这个做"
    ) || matches!(
        low.as_str(),
        "execute" | "execute plan" | "implement" | "go ahead" | "proceed" | "lgtm"
    )
}

/// 剥离 `/plan `、`/auto `、`/exec ` 前缀，提取真实需求文本。
pub fn strip_dispatch_command_prefix(prompt: &str) -> (&str, Option<DispatchTaskKind>) {
    let trimmed = prompt.trim();
    for prefix in ["/plan ", "/plan\n"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return (rest.trim(), Some(DispatchTaskKind::PlanFirst));
        }
    }
    for prefix in ["/exec ", "/exec\n"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return (rest.trim(), Some(DispatchTaskKind::ComplexImpl));
        }
    }
    for prefix in ["/auto ", "/auto\n"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return (rest.trim(), None);
        }
    }
    (trimmed, None)
}

/// 自动识别当前请求的调度任务类型（决定先出方案还是直接问答/编辑/复杂实现）。
pub fn classify_prompt_task_kind(
    prompt: &str,
    requested_mode: AgentWorkbenchMode,
    smart_dispatch_enabled: bool,
    has_pending_plan: bool,
) -> DispatchTaskKind {
    let (clean, explicit) = strip_dispatch_command_prefix(prompt);
    if let Some(kind) = explicit {
        return kind;
    }
    if has_pending_plan && is_explicit_plan_exec_command(clean) {
        return DispatchTaskKind::ComplexImpl;
    }

    let low = clean.to_ascii_lowercase();
    let asks_for_plan = clean.contains("方案")
        || clean.contains("规划")
        || clean.contains("设计")
        || clean.contains("架构")
        || clean.contains("拆解")
        || low.contains("plan")
        || low.contains("design")
        || low.contains("architecture")
        || low.contains("propose");

    if asks_for_plan {
        return DispatchTaskKind::PlanFirst;
    }

    let looks_like_qa = clean.contains("解释")
        || clean.contains("什么意思")
        || clean.contains("为什么")
        || clean.contains("怎么用")
        || clean.contains("哪里")
        || clean.ends_with('?')
        || clean.ends_with('？')
        || low.starts_with("what ")
        || low.starts_with("why ")
        || low.starts_with("how ")
        || low.starts_with("explain ");

    let looks_complex = clean.chars().count() > 140
        || clean.contains("重构")
        || clean.contains("多文件")
        || clean.contains("新增")
        || clean.contains("实现")
        || clean.contains("调度")
        || clean.contains("系统")
        || clean.contains("模块")
        || clean.contains("修复")
        || low.contains("refactor")
        || low.contains("implement")
        || low.contains("multi-file")
        || low.contains("migrate")
        || low.contains("build");

    if smart_dispatch_enabled {
        // 开启智能调度时：除非在 Ask 模式问纯解释类问题，否则需求类请求默认走 Plan-First（先出方案）。
        if requested_mode == AgentWorkbenchMode::Ask && looks_like_qa && !looks_complex {
            return DispatchTaskKind::QuickQa;
        }
        return DispatchTaskKind::PlanFirst;
    }

    if requested_mode == AgentWorkbenchMode::Ask {
        DispatchTaskKind::QuickQa
    } else if requested_mode == AgentWorkbenchMode::Edit || !looks_complex {
        DispatchTaskKind::SimpleEdit
    } else {
        DispatchTaskKind::ComplexImpl
    }
}

/// 各本地 CLI 引擎的冷启动与通信先验速度分（0..100）。
fn provider_prior_speed_score(kind: AgentProviderKind, reg: &AgentRegistration) -> i32 {
    match kind {
        // 原生可执行文件 agy.exe 无 Node 包装层开销，首包响应通常最快
        AgentProviderKind::GoogleAntigravityAcp => {
            let is_exe = reg
                .binary_path
                .as_ref()
                .and_then(|p| p.extension())
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
            if is_exe { 88 } else { 78 }
        }
        // Cursor CLI 可直连 node.exe + index.js，且支持 -fast / composer
        AgentProviderKind::CursorCli | AgentProviderKind::CursorInlineEngine => 84,
        // Claude Code CLI 稳定但冷启动略重
        AgentProviderKind::ClaudeCodeCli => 74,
        // Codex CLI exec 沙箱初始化略重
        AgentProviderKind::OpenAiCodexCli => 70,
        AgentProviderKind::CustomLlmApi => 80,
    }
}

/// 各 CLI 引擎在复杂多文件工程/Tool-loop 下的工程能力先验分（0..100）。
fn provider_capability_prior_score(kind: AgentProviderKind) -> i32 {
    match kind {
        AgentProviderKind::ClaudeCodeCli => 92,
        AgentProviderKind::CursorCli | AgentProviderKind::CursorInlineEngine => 90,
        AgentProviderKind::GoogleAntigravityAcp => 88,
        AgentProviderKind::OpenAiCodexCli => 86,
        AgentProviderKind::CustomLlmApi => 72,
    }
}

fn telemetry_adjustment(
    stats: &HashMap<String, AgentSpeedStat>,
    kind: AgentProviderKind,
    model: &str,
) -> (i32, Option<u64>) {
    let stat = stats
        .get(&speed_stat_key(kind, model))
        .filter(|s| s.sample_count > 0 || s.consecutive_failures > 0)
        .or_else(|| {
            stats
                .get(&provider_stat_key(kind))
                .filter(|s| s.sample_count > 0 || s.consecutive_failures > 0)
        });
    let Some(s) = stat else {
        return (0, None);
    };
    let mut adj = 0i32;
    let avg_ms = if s.sample_count > 0 {
        let ms = s.ema_latency_ms.round() as u64;
        if ms <= 2_500 {
            adj += 18;
        } else if ms <= 5_500 {
            adj += 12;
        } else if ms <= 10_000 {
            adj += 5;
        } else if ms >= 25_000 {
            adj -= 14;
        } else if ms >= 16_000 {
            adj -= 6;
        }
        Some(ms)
    } else {
        None
    };
    if s.consecutive_failures > 0 {
        adj -= (s.consecutive_failures.min(4) as i32) * 28;
    }
    (adj, avg_ms)
}

fn model_speed_and_capability_scores(
    tier: ModelSpeedTier,
    fast_mode: bool,
    effort: ReasoningEffort,
) -> (i32, i32) {
    let (mut spd, mut cap) = match tier {
        ModelSpeedTier::UltraFast => (96, 74),
        ModelSpeedTier::Balanced => (80, 86),
        ModelSpeedTier::DeepReasoning => (58, 97),
    };
    if fast_mode {
        spd = (spd + 10).min(100);
    }
    match effort {
        ReasoningEffort::Low => {
            spd = (spd + 8).min(100);
            cap -= 6;
        }
        ReasoningEffort::Medium => {
            spd = (spd + 2).min(100);
        }
        ReasoningEffort::High => {
            spd -= 6;
            cap = (cap + 4).min(100);
        }
        ReasoningEffort::ExtraHigh | ReasoningEffort::Max => {
            spd -= 14;
            cap = (cap + 7).min(100);
        }
    }
    (spd.clamp(10, 100), cap.clamp(10, 100))
}

fn collect_candidate_models(reg: &AgentRegistration) -> Vec<String> {
    let mut out = Vec::new();
    let push = |out: &mut Vec<String>, m: &str| {
        let t = m.trim();
        if !t.is_empty() && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(t)) {
            out.push(t.to_string());
        }
    };
    push(&mut out, &reg.active_model);
    for m in &reg.exact_model_catalog {
        push(&mut out, m);
        if out.len() >= 18 {
            break;
        }
    }
    for m in &reg.discovered_models {
        push(&mut out, m);
        if out.len() >= 24 {
            break;
        }
    }
    if out.is_empty() {
        out.push("auto".to_string());
    }
    out
}

/// 联合评估「可用 Agent 速度 + 实测延迟健康度 + 模型速度档位 + 任务复杂度」，返回最优路由决策。
pub fn select_smart_route(
    providers: &[AgentRegistration],
    stats: &HashMap<String, AgentSpeedStat>,
    task_kind: DispatchTaskKind,
    preferred_provider: AgentProviderKind,
) -> Option<SmartRouteDecision> {
    let available: Vec<&AgentRegistration> = providers
        .iter()
        .filter(|p| p.available && p.kind != AgentProviderKind::CustomLlmApi)
        .collect();
    if available.is_empty() {
        return None;
    }

    let (w_speed, w_cap, desired_effort, want_fast) = match task_kind {
        DispatchTaskKind::PlanFirst => (0.70_f64, 0.30_f64, ReasoningEffort::Low, true),
        DispatchTaskKind::QuickQa => (0.75_f64, 0.25_f64, ReasoningEffort::Low, true),
        DispatchTaskKind::SimpleEdit => (0.50_f64, 0.50_f64, ReasoningEffort::Medium, true),
        DispatchTaskKind::ComplexImpl => (0.35_f64, 0.65_f64, ReasoningEffort::High, false),
    };

    let mut best: Option<SmartRouteDecision> = None;

    for reg in available {
        let candidates = collect_candidate_models(reg);
        let fast_mode = reg.kind.supports_fast_mode() && (want_fast || reg.fast_mode);
        let effort = if reg.kind.supports_reasoning_effort() {
            desired_effort
        } else {
            reg.reasoning_effort
        };

        for raw_model in candidates {
            let tier = classify_model_speed_tier(reg.kind, &raw_model);
            let resolved_model = match reg.kind {
                AgentProviderKind::CursorCli | AgentProviderKind::CursorInlineEngine => {
                    resolve_cursor_model_id(&raw_model, effort, fast_mode, &reg.exact_model_catalog)
                }
                AgentProviderKind::GoogleAntigravityAcp => {
                    resolve_agy_model_and_effort(&raw_model, effort, &reg.exact_model_catalog).0
                }
                _ => raw_model.clone(),
            };

            let (telem_adj, avg_ms) = telemetry_adjustment(stats, reg.kind, &resolved_model);
            let agent_spd = (provider_prior_speed_score(reg.kind, reg) + telem_adj).clamp(5, 100);
            let agent_cap = provider_capability_prior_score(reg.kind);
            let (model_spd, model_cap) =
                model_speed_and_capability_scores(tier, fast_mode, effort);

            // Agent 速度与模型速度各占速度侧的 45% / 55%
            let combined_speed = (agent_spd as f64) * 0.45 + (model_spd as f64) * 0.55;
            let combined_cap = (agent_cap as f64) * 0.45 + (model_cap as f64) * 0.55;
            let mut total = (combined_speed * w_speed + combined_cap * w_cap).round() as i32;

            // 同分时略微偏好当前已选中的 Agent，避免无谓切换；以及偏好当前已激活的模型
            if reg.kind == preferred_provider {
                total += 1;
            }
            if raw_model.eq_ignore_ascii_case(&reg.active_model) {
                total += 1;
            }

            let target_mode = match task_kind {
                DispatchTaskKind::PlanFirst | DispatchTaskKind::QuickQa => AgentWorkbenchMode::Ask,
                DispatchTaskKind::SimpleEdit => {
                    if reg.kind.supports_mode(AgentWorkbenchMode::Edit) {
                        AgentWorkbenchMode::Edit
                    } else {
                        AgentWorkbenchMode::Agent
                    }
                }
                DispatchTaskKind::ComplexImpl => AgentWorkbenchMode::Agent,
            };

            let tier_label = match tier {
                ModelSpeedTier::UltraFast => "极速模型",
                ModelSpeedTier::Balanced => "均衡模型",
                ModelSpeedTier::DeepReasoning => "深度推理模型",
            };
            let stage_label = match task_kind {
                DispatchTaskKind::PlanFirst => "Stage 1 只读方案",
                DispatchTaskKind::QuickQa => "快速只读问答",
                DispatchTaskKind::SimpleEdit => "轻量编辑",
                DispatchTaskKind::ComplexImpl => "Stage 2 工程实施",
            };
            let latency_note = match avg_ms {
                Some(ms) => format!(" · 实测均值 {:.1}s", (ms as f64) / 1000.0),
                None => String::new(),
            };
            let reason = format!(
                "⚡ 智能调度 · {stage_label} -> {} / {resolved_model} ({tier_label} · 综合分 {total}{latency_note})",
                reg.kind.compact_name(),
            );

            let replace = match &best {
                None => true,
                Some(cur) => total > cur.score,
            };
            if replace {
                best = Some(SmartRouteDecision {
                    provider: reg.kind,
                    model: raw_model,
                    fast_mode,
                    effort,
                    mode: target_mode,
                    task_kind,
                    score: total,
                    reason,
                    is_plan_first: task_kind == DispatchTaskKind::PlanFirst,
                });
            }
        }
    }

    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn mock_reg(kind: AgentProviderKind, models: &[&str]) -> AgentRegistration {
        AgentRegistration {
            kind,
            binary_path: Some(PathBuf::from(match kind {
                AgentProviderKind::GoogleAntigravityAcp => "agy.exe",
                AgentProviderKind::CursorCli => "cursor-agent.cmd",
                AgentProviderKind::ClaudeCodeCli => "claude.cmd",
                _ => "codex.cmd",
            })),
            config_path: None,
            available: true,
            active_model: models[0].to_string(),
            discovered_models: models.iter().map(|s| (*s).to_string()).collect(),
            exact_model_catalog: models.iter().map(|s| (*s).to_string()).collect(),
            fast_mode: false,
            reasoning_effort: ReasoningEffort::Medium,
            status_text: String::new(),
            supports_session_resume: true,
            supports_checkpoint_rewind: false,
            channel_kind: crate::types::CliChannelKind::Unknown,
            quota: None,
        }
    }

    #[test]
    fn plan_first_routes_to_fastest_available_agent_and_fast_model_in_ask_mode() {
        let providers = vec![
            mock_reg(
                AgentProviderKind::ClaudeCodeCli,
                &["claude-opus-5-5", "sonnet", "haiku"],
            ),
            mock_reg(
                AgentProviderKind::GoogleAntigravityAcp,
                &["Gemini 4 Hydrogen (High)", "Gemini 3.8 Flash (High)"],
            ),
        ];
        let stats = HashMap::new();
        let decision = select_smart_route(
            &providers,
            &stats,
            DispatchTaskKind::PlanFirst,
            AgentProviderKind::ClaudeCodeCli,
        )
        .expect("should select a route");
        assert_eq!(decision.provider, AgentProviderKind::GoogleAntigravityAcp);
        assert_eq!(decision.model, "Gemini 3.8 Flash (High)");
        assert_eq!(decision.mode, AgentWorkbenchMode::Ask);
        assert!(decision.is_plan_first);
    }

    #[test]
    fn complex_impl_routes_to_capable_model_and_avoids_failing_provider() {
        let providers = vec![
            mock_reg(
                AgentProviderKind::ClaudeCodeCli,
                &["claude-opus-5-5", "haiku"],
            ),
            mock_reg(
                AgentProviderKind::CursorCli,
                &["composer-2.5", "claude-opus-5-thinking-high"],
            ),
        ];
        let mut stats = HashMap::new();
        // 模拟 Claude 连续失败 2 次，路由应自动避开 Claude 转向健康的 Cursor
        record_failure_sample(&mut stats, AgentProviderKind::ClaudeCodeCli, "claude-opus-5-5");
        record_failure_sample(&mut stats, AgentProviderKind::ClaudeCodeCli, "claude-opus-5-5");

        let decision = select_smart_route(
            &providers,
            &stats,
            DispatchTaskKind::ComplexImpl,
            AgentProviderKind::ClaudeCodeCli,
        )
        .expect("should route away from failing provider");
        assert_eq!(decision.provider, AgentProviderKind::CursorCli);
        assert_eq!(decision.mode, AgentWorkbenchMode::Agent);
        assert!(!decision.is_plan_first);
    }

    #[test]
    fn latency_telemetry_updates_ema_and_formats_badge() {
        let mut stats = HashMap::new();
        record_latency_sample(&mut stats, AgentProviderKind::CursorCli, "composer-2.5", 2000);
        record_latency_sample(&mut stats, AgentProviderKind::CursorCli, "composer-2.5", 4000);
        let badge = format_provider_speed_badge(
            &stats,
            AgentProviderKind::CursorCli,
            "composer-2.5",
        )
        .unwrap();
        assert_eq!(badge, "2.7s");
    }

    #[test]
    fn model_speed_tier_token_matching_does_not_confuse_gemini_with_mini() {
        assert_eq!(
            classify_model_speed_tier(AgentProviderKind::GoogleAntigravityAcp, "Gemini 4 Hydrogen (High)"),
            ModelSpeedTier::DeepReasoning
        );
        assert_eq!(
            classify_model_speed_tier(AgentProviderKind::GoogleAntigravityAcp, "Gemini 3.8 Flash (High)"),
            ModelSpeedTier::UltraFast
        );
        assert_eq!(
            classify_model_speed_tier(AgentProviderKind::OpenAiCodexCli, "o4-mini"),
            ModelSpeedTier::UltraFast
        );
    }
}

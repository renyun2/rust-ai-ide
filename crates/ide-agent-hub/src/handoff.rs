use crate::types::{AgentChatMessage, AgentPendingPlan, AgentProviderKind, SessionFileChange};
use std::path::Path;

const HANDOFF_TOTAL_BUDGET_CHARS: usize = 20_000;
const HANDOFF_RECENT_MSG_LIMIT_CHARS: usize = 6_000;
const HANDOFF_OLDER_MSG_LIMIT_CHARS: usize = 1_200;
const HANDOFF_MAX_MESSAGES: usize = 18;
const NATIVE_RESUME_ANCHOR_CHARS: usize = 1_200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffMode {
    /// 同一 CLI 原生会话连续恢复，未插入其他 Agent 的回合
    NativeResumeContinuous,
    /// 切回曾执行过的 CLI 原生会话，但中间穿插了其他 Agent 的消息（从 `missed_start_idx` 起增量补全）
    NativeResumeDelta { missed_start_idx: usize },
    /// 跨 Agent 新会话交接（或无原生 `--resume`）：按优先级预算完整注入上下文
    FullCrossAgentHandoff,
}

fn clip_with_notice(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let total = trimmed.chars().count();
    if total <= max_chars {
        return trimmed.to_string();
    }
    let head_keep = (max_chars * 3) / 4;
    let tail_keep = max_chars.saturating_sub(head_keep).saturating_sub(48);
    let head: String = trimmed.chars().take(head_keep).collect();
    if tail_keep >= 120 {
        let tail: String = trimmed
            .chars()
            .skip(total.saturating_sub(tail_keep))
            .collect();
        format!("{head}\n... [省略中间 {} 字符] ...\n{tail}", total - head_keep - tail_keep)
    } else {
        format!("{head}\n... [截断 {total} -> {head_keep} 字符]")
    }
}

fn format_message_entry(
    m: &AgentChatMessage,
    workspace_root: &Path,
    char_limit: usize,
) -> String {
    let tag = if m.role == "user" {
        "User".to_string()
    } else {
        match m.model.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(model) => format!("Assistant [{} · {}]", m.agent.compact_name(), model),
            None => format!("Assistant [{}]", m.agent.compact_name()),
        }
    };
    let body = clip_with_notice(&m.content, char_limit);
    let mut out = format!("{tag}: {body}");
    if !m.modified_files.is_empty() {
        let files: Vec<String> = m
            .modified_files
            .iter()
            .take(8)
            .map(|p| {
                p.strip_prefix(workspace_root)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        out.push_str(&format!("\n  [Turn Modified Files: {}]", files.join(", ")));
    }
    out
}

/// 根据当前会话是否原生续接、是否切回并产生增量、或全新跨 Agent 接力，构造无断层的对话上下文片段。
pub fn build_handoff_conversation_section(
    prior_messages: &[AgentChatMessage],
    target_provider: AgentProviderKind,
    target_model: &str,
    mode: HandoffMode,
    changed_files: &[SessionFileChange],
    pending_plan: Option<&AgentPendingPlan>,
    workspace_root: &Path,
) -> String {
    let chat_msgs: Vec<(usize, &AgentChatMessage)> = prior_messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == "user" || m.role == "assistant")
        .collect();
    if chat_msgs.is_empty() && changed_files.is_empty() && pending_plan.is_none() {
        return String::new();
    }

    let mut out = String::new();
    match mode {
        HandoffMode::NativeResumeContinuous => {
            let tail: Vec<&AgentChatMessage> = chat_msgs
                .iter()
                .rev()
                .take(2)
                .map(|(_, m)| *m)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if !tail.is_empty() {
                out.push_str("## Recent Conversation\n");
                for m in tail {
                    out.push_str(&format_message_entry(
                        m,
                        workspace_root,
                        NATIVE_RESUME_ANCHOR_CHARS,
                    ));
                    out.push('\n');
                }
                out.push('\n');
            }
            return out;
        }
        HandoffMode::NativeResumeDelta { missed_start_idx } => {
            let missed: Vec<&AgentChatMessage> = chat_msgs
                .iter()
                .filter(|(idx, _)| *idx >= missed_start_idx)
                .map(|(_, m)| *m)
                .collect();
            if !missed.is_empty() {
                out.push_str(&format!(
                    "## Cross-Agent Delta Handoff (Turns since {}'s last turn)\n",
                    target_provider.compact_name()
                ));
                out.push_str(
                    "Note: While your native session paused, another Agent continued this conversation. Incorporate the missed turns below seamlessly:\n",
                );
                let mut used = 0usize;
                let mut rendered = Vec::new();
                for (rev_i, m) in missed.iter().rev().enumerate() {
                    let limit = if rev_i < 4 {
                        HANDOFF_RECENT_MSG_LIMIT_CHARS
                    } else {
                        HANDOFF_OLDER_MSG_LIMIT_CHARS
                    };
                    let entry = format_message_entry(m, workspace_root, limit);
                    let len = entry.chars().count();
                    if !rendered.is_empty() && used + len > HANDOFF_TOTAL_BUDGET_CHARS {
                        break;
                    }
                    used += len;
                    rendered.push(entry);
                }
                rendered.reverse();
                for entry in rendered {
                    out.push_str(&entry);
                    out.push('\n');
                }
                out.push('\n');
            }
        }
        HandoffMode::FullCrossAgentHandoff => {
            let last_assistant = chat_msgs
                .iter()
                .rev()
                .find(|(_, m)| m.role == "assistant")
                .map(|(_, m)| *m);
            let is_cross_agent = last_assistant.is_some_and(|m| m.agent != target_provider)
                || chat_msgs
                    .iter()
                    .any(|(_, m)| m.role == "assistant" && m.agent != target_provider);

            if is_cross_agent {
                let prev_label = last_assistant
                    .map(|m| match m.model.as_deref() {
                        Some(mod_name) if !mod_name.trim().is_empty() => {
                            format!("{} ({mod_name})", m.agent.compact_name())
                        }
                        _ => m.agent.compact_name().to_string(),
                    })
                    .unwrap_or_else(|| "Previous Agent".to_string());
                out.push_str("## Cross-Agent Handoff Context\n");
                out.push_str(&format!(
                    "Handoff: Continuing session from {prev_label} -> {} ({target_model}). Maintain full continuity with all prior conclusions, code references, and plans below without asking the user to repeat themselves.\n\n",
                    target_provider.compact_name(),
                ));
            } else if !chat_msgs.is_empty() {
                out.push_str("## Recent Conversation\n");
            }

            if !chat_msgs.is_empty() {
                let window_start = chat_msgs.len().saturating_sub(HANDOFF_MAX_MESSAGES);
                let omitted = window_start;
                let window = &chat_msgs[window_start..];
                let mut used = 0usize;
                let mut entries = Vec::new();
                for (rev_i, (_, m)) in window.iter().rev().enumerate() {
                    let limit = if rev_i < 4 {
                        HANDOFF_RECENT_MSG_LIMIT_CHARS
                    } else {
                        HANDOFF_OLDER_MSG_LIMIT_CHARS
                    };
                    let entry = format_message_entry(m, workspace_root, limit);
                    let len = entry.chars().count();
                    if !entries.is_empty() && used + len > HANDOFF_TOTAL_BUDGET_CHARS {
                        break;
                    }
                    used += len;
                    entries.push(entry);
                }
                entries.reverse();
                let skipped_by_budget = omitted + window.len().saturating_sub(entries.len());
                if skipped_by_budget > 0 {
                    out.push_str(&format!(
                        "[Earlier context note: {skipped_by_budget} older message(s) omitted due to prompt budget]\n"
                    ));
                }
                for entry in entries {
                    out.push_str(&entry);
                    out.push('\n');
                }
                out.push('\n');
            }
        }
    }

    if let Some(plan) = pending_plan {
        // 若待执行方案已被截断或距今较远，额外附带完整方案摘要，确保实施阶段不会漏掉任何步骤
        let plan_already_verbatim = chat_msgs
            .iter()
            .rev()
            .take(3)
            .any(|(_, m)| m.role == "assistant" && m.content == plan.plan_text);
        if !plan_already_verbatim && !plan.plan_text.trim().is_empty() {
            out.push_str(&format!(
                "## Active Implementation Plan (by {} / {})\nRequirement: {}\n{}\n\n",
                plan.planner_agent.compact_name(),
                plan.planner_model,
                plan.requirement,
                clip_with_notice(&plan.plan_text, HANDOFF_RECENT_MSG_LIMIT_CHARS),
            ));
        }
    }

    if !changed_files.is_empty() {
        out.push_str("## Workspace Files Already Modified In This Session\n");
        for ch in changed_files.iter().take(20) {
            let rel = ch
                .path
                .strip_prefix(workspace_root)
                .unwrap_or(&ch.path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push_str(&format!("- `{rel}` (+{}/-{})\n", ch.added_lines, ch.removed_lines));
        }
        out.push('\n');
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn make_msg(role: &str, agent: AgentProviderKind, model: Option<&str>, content: &str) -> AgentChatMessage {
        AgentChatMessage {
            role: role.to_string(),
            agent,
            content: content.to_string(),
            model: model.map(|s| s.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn cross_agent_handoff_preserves_long_recent_plans_without_600_char_truncation() {
        let long_plan = format!(
            "### 实施方案\n1. 第一步修改 router.rs\n{}\n9. 最后一步跑 cargo test --workspace",
            "详细设计说明与边界条件分析。".repeat(150)
        );
        assert!(long_plan.chars().count() > 1500);
        let msgs = vec![
            make_msg("user", AgentProviderKind::GoogleAntigravityAcp, None, "给我出个智能调度方案"),
            make_msg(
                "assistant",
                AgentProviderKind::GoogleAntigravityAcp,
                Some("Gemini 3.8 Flash (High)"),
                &long_plan,
            ),
        ];
        let section = build_handoff_conversation_section(
            &msgs,
            AgentProviderKind::ClaudeCodeCli,
            "sonnet",
            HandoffMode::FullCrossAgentHandoff,
            &[],
            None,
            Path::new("."),
        );
        assert!(section.contains("Cross-Agent Handoff Context"));
        assert!(section.contains("Antigravity (Gemini 3.8 Flash (High)) -> Claude (sonnet)"));
        assert!(section.contains("9. 最后一步跑 cargo test --workspace"));
    }

    #[test]
    fn delta_handoff_only_injects_missed_turns_when_returning_to_previous_agent() {
        let msgs = vec![
            make_msg("user", AgentProviderKind::CursorCli, None, "turn 0"),
            make_msg("assistant", AgentProviderKind::CursorCli, Some("composer-2.5"), "cursor reply 0"),
            make_msg("user", AgentProviderKind::ClaudeCodeCli, None, "turn 1"),
            make_msg("assistant", AgentProviderKind::ClaudeCodeCli, Some("sonnet"), "claude reply 1"),
        ];
        let changed = vec![SessionFileChange {
            path: PathBuf::from("src/main.rs"),
            added_lines: 12,
            removed_lines: 3,
            original_content: None,
            first_turn_msg_idx: 2,
        }];
        let section = build_handoff_conversation_section(
            &msgs,
            AgentProviderKind::CursorCli,
            "composer-2.5",
            HandoffMode::NativeResumeDelta { missed_start_idx: 2 },
            &changed,
            None,
            Path::new("."),
        );
        assert!(!section.contains("cursor reply 0"));
        assert!(section.contains("Cross-Agent Delta Handoff"));
        assert!(section.contains("claude reply 1"));
        assert!(section.contains("`src/main.rs` (+12/-3)"));
    }
}

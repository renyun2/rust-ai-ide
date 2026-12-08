use anyhow::{anyhow, Result};
use ide_core::LanguageId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod transport;
pub use transport::{
    BreakpointConditionSpec, DapAdapterSpec, DapClientSession, DapLaunchTarget, DapSessionEvent,
    DapThreadInfo, DapTransportMode,
};

const MAX_CONSOLE_OUTPUT_LINES: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DebugSessionState {
    Inactive,
    Running,
    PausedAtBreakpoint { file: PathBuf, line: usize },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StackFrameItem {
    pub id: u64,
    pub name: String,
    pub file: PathBuf,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DebugVariable {
    pub name: String,
    pub type_name: String,
    pub value: String,
}

pub struct DapDebugEngine {
    pub state: DebugSessionState,
    pub active_adapter: String,
    pub breakpoints: Vec<(PathBuf, BTreeSet<usize>)>,
    pub call_stack: Vec<StackFrameItem>,
    pub selected_frame: usize,
    pub variables: Vec<DebugVariable>,
    pub watches: Vec<String>,
    active_language: LanguageId,
    cached_source_lines: Vec<String>,
    breakpoint_specs: BTreeMap<(PathBuf, usize), BreakpointConditionSpec>,
    transport_mode: DapTransportMode,
    console_output: Vec<String>,
    threads: Vec<DapThreadInfo>,
    eval_results: HashMap<String, String>,
    live_session: Option<DapClientSession>,
}

impl std::fmt::Debug for DapDebugEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DapDebugEngine")
            .field("state", &self.state)
            .field("active_adapter", &self.active_adapter)
            .field("breakpoints", &self.breakpoints)
            .field("call_stack", &self.call_stack)
            .field("selected_frame", &self.selected_frame)
            .field("variables", &self.variables)
            .field("watches", &self.watches)
            .field("active_language", &self.active_language)
            .field("transport_mode", &self.transport_mode)
            .field("threads", &self.threads)
            .field("has_live_session", &self.live_session.is_some())
            .finish()
    }
}

impl Clone for DapDebugEngine {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            active_adapter: self.active_adapter.clone(),
            breakpoints: self.breakpoints.clone(),
            call_stack: self.call_stack.clone(),
            selected_frame: self.selected_frame,
            variables: self.variables.clone(),
            watches: self.watches.clone(),
            active_language: self.active_language,
            cached_source_lines: self.cached_source_lines.clone(),
            breakpoint_specs: self.breakpoint_specs.clone(),
            transport_mode: self.transport_mode.clone(),
            console_output: self.console_output.clone(),
            threads: self.threads.clone(),
            eval_results: self.eval_results.clone(),
            live_session: None,
        }
    }
}

impl Default for DapDebugEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl DapDebugEngine {
    pub fn new() -> Self {
        Self {
            state: DebugSessionState::Inactive,
            active_adapter: "codelldb (Rust) / js-debug (TS) / debugpy (Python) / java-debug (Java)"
                .to_string(),
            breakpoints: Vec::new(),
            call_stack: Vec::new(),
            selected_frame: 0,
            variables: Vec::new(),
            watches: vec![
                "self.active_agent".to_string(),
                "workspace.dirty_buffers()".to_string(),
            ],
            active_language: LanguageId::Rust,
            cached_source_lines: Vec::new(),
            breakpoint_specs: BTreeMap::new(),
            transport_mode: DapTransportMode::Simulated,
            console_output: Vec::new(),
            threads: Vec::new(),
            eval_results: HashMap::new(),
            live_session: None,
        }
    }

    fn push_console_line(&mut self, line: impl Into<String>) {
        let line = line.into();
        if line.is_empty() {
            return;
        }
        self.console_output.push(line);
        if self.console_output.len() > MAX_CONSOLE_OUTPUT_LINES {
            let excess = self.console_output.len() - MAX_CONSOLE_OUTPUT_LINES;
            self.console_output.drain(0..excess);
        }
    }

    fn specs_for_file(&self, file: &Path) -> Vec<BreakpointConditionSpec> {
        let mut out = Vec::new();
        if let Some((_, lines)) = self.breakpoints.iter().find(|(p, _)| p == file) {
            for &line in lines {
                if let Some(spec) = self.breakpoint_specs.get(&(file.to_path_buf(), line)) {
                    out.push(spec.clone());
                } else {
                    out.push(BreakpointConditionSpec {
                        file: file.to_path_buf(),
                        line,
                        condition: None,
                        hit_condition: None,
                        log_message: None,
                        enabled: true,
                    });
                }
            }
        }
        out
    }

    fn grouped_breakpoint_specs(&self) -> Vec<(PathBuf, Vec<BreakpointConditionSpec>)> {
        let mut grouped: BTreeMap<PathBuf, Vec<BreakpointConditionSpec>> = BTreeMap::new();
        for spec in self.all_breakpoint_specs() {
            grouped.entry(spec.file.clone()).or_default().push(spec);
        }
        grouped.into_iter().collect()
    }

    fn sync_file_breakpoints_to_live_session(&self, file: &Path) {
        if let Some(session) = &self.live_session {
            let specs = self.specs_for_file(file);
            session.set_breakpoints(file, &specs);
        }
    }

    pub fn toggle_breakpoint(&mut self, file: &Path, line: usize) -> bool {
        let added = if let Some((_, lines)) = self.breakpoints.iter_mut().find(|(p, _)| p == file) {
            if lines.contains(&line) {
                lines.remove(&line);
                false
            } else {
                lines.insert(line);
                true
            }
        } else {
            let mut set = BTreeSet::new();
            set.insert(line);
            self.breakpoints.push((file.to_path_buf(), set));
            true
        };

        let key = (file.to_path_buf(), line);
        if added {
            self.breakpoint_specs
                .entry(key)
                .or_insert_with(|| BreakpointConditionSpec {
                    file: file.to_path_buf(),
                    line,
                    condition: None,
                    hit_condition: None,
                    log_message: None,
                    enabled: true,
                });
        } else {
            self.breakpoint_specs.remove(&key);
        }

        self.sync_file_breakpoints_to_live_session(file);
        added
    }

    pub fn set_breakpoint_condition(
        &mut self,
        file: &Path,
        line: usize,
        condition: Option<String>,
        log_message: Option<String>,
    ) {
        if let Some((_, lines)) = self.breakpoints.iter_mut().find(|(p, _)| p == file) {
            lines.insert(line);
        } else {
            let mut set = BTreeSet::new();
            set.insert(line);
            self.breakpoints.push((file.to_path_buf(), set));
        }

        let norm_cond = condition.and_then(|s| {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        });
        let norm_log = log_message.and_then(|s| {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        });

        let key = (file.to_path_buf(), line);
        let entry = self
            .breakpoint_specs
            .entry(key)
            .or_insert_with(|| BreakpointConditionSpec {
                file: file.to_path_buf(),
                line,
                condition: None,
                hit_condition: None,
                log_message: None,
                enabled: true,
            });
        entry.condition = norm_cond;
        entry.log_message = norm_log;

        self.sync_file_breakpoints_to_live_session(file);
    }

    pub fn breakpoint_spec(&self, file: &Path, line: usize) -> Option<&BreakpointConditionSpec> {
        self.breakpoint_specs.get(&(file.to_path_buf(), line))
    }

    pub fn all_breakpoint_specs(&self) -> Vec<BreakpointConditionSpec> {
        let mut out = Vec::new();
        for (path, lines) in &self.breakpoints {
            for &line in lines {
                if let Some(spec) = self.breakpoint_specs.get(&(path.clone(), line)) {
                    out.push(spec.clone());
                } else {
                    out.push(BreakpointConditionSpec {
                        file: path.clone(),
                        line,
                        condition: None,
                        hit_condition: None,
                        log_message: None,
                        enabled: true,
                    });
                }
            }
        }
        out
    }

    pub fn has_breakpoint(&self, file: &Path, line: usize) -> bool {
        self.breakpoints
            .iter()
            .find(|(p, _)| p == file)
            .map(|(_, set)| set.contains(&line))
            .unwrap_or(false)
    }

    pub fn all_breakpoints(&self) -> Vec<(PathBuf, usize)> {
        let mut out = Vec::new();
        for (path, lines) in &self.breakpoints {
            for &line in lines {
                out.push((path.clone(), line));
            }
        }
        out
    }

    pub fn transport_mode(&self) -> &DapTransportMode {
        &self.transport_mode
    }

    pub fn mode_label(&self) -> String {
        match &self.transport_mode {
            DapTransportMode::Simulated => "Simulated".to_string(),
            DapTransportMode::LiveStdio { adapter } => format!("Live Stdio ({adapter})"),
            DapTransportMode::LiveTcp { adapter, addr } => format!("Live TCP ({adapter} @ {addr})"),
        }
    }

    pub fn console_output(&self) -> &[String] {
        &self.console_output
    }

    pub fn threads(&self) -> &[DapThreadInfo] {
        &self.threads
    }

    pub fn discover_installed_adapters() -> Vec<(DapAdapterSpec, Option<PathBuf>)> {
        transport::discover_installed_adapters()
    }

    pub fn start_live_or_simulated_session(
        &mut self,
        target: DapLaunchTarget,
        source_text: &str,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        if let Some(mut existing) = self.live_session.take() {
            existing.disconnect(true);
        }
        self.console_output.clear();
        self.eval_results.clear();
        self.threads.clear();
        self.call_stack.clear();
        self.variables.clear();
        self.selected_frame = 0;

        let discovered = Self::discover_installed_adapters();
        let matched = discovered.into_iter().find_map(|(spec, bin)| {
            if transport::adapter_matches_language(&spec, target.language) {
                bin.map(|path| (spec, path))
            } else {
                None
            }
        });

        if !target.program.exists() {
            self.push_console_line(format!(
                "[DAP] Launch target '{}' not found; falling back to simulated debugger",
                target.program.display()
            ));
            self.start_debug_session_with_source(
                target.language,
                &target.source_file,
                target.cursor_line,
                source_text,
            );
            return;
        }

        let Some((spec, binary_path)) = matched else {
            self.push_console_line(format!(
                "[DAP] No installed DAP adapter found for {}; falling back to simulated debugger",
                target.language.display_name()
            ));
            self.start_debug_session_with_source(
                target.language,
                &target.source_file,
                target.cursor_line,
                source_text,
            );
            return;
        };

        let initial_bps = self.grouped_breakpoint_specs();
        let start_res: Result<(DapClientSession, DapTransportMode)> = if spec.use_tcp {
            DapClientSession::spawn_tcp_adapter(
                &spec.id,
                &binary_path,
                &spec.args,
                spec.port_flag.as_deref(),
                target.clone(),
                initial_bps,
                wakeup,
            )
            .map(|(sess, addr)| {
                (
                    sess,
                    DapTransportMode::LiveTcp {
                        adapter: spec.id.clone(),
                        addr,
                    },
                )
            })
        } else {
            DapClientSession::spawn_stdio(
                &spec.id,
                &binary_path,
                &spec.args,
                target.clone(),
                initial_bps,
                wakeup,
            )
            .map(|sess| {
                (
                    sess,
                    DapTransportMode::LiveStdio {
                        adapter: spec.id.clone(),
                    },
                )
            })
        };

        match start_res {
            Ok((session, mode)) => {
                self.live_session = Some(session);
                self.transport_mode = mode;
                self.active_adapter = spec.id.clone();
                self.active_language = target.language;
                self.cached_source_lines = source_text.lines().map(ToOwned::to_owned).collect();
                self.state = DebugSessionState::Running;
                self.push_console_line(format!(
                    "[DAP] Started {} session for {}",
                    self.mode_label(),
                    target.program.display()
                ));
            }
            Err(err) => {
                self.push_console_line(format!(
                    "[DAP] Failed to start live adapter '{}' ({err}); falling back to simulated debugger",
                    spec.id
                ));
                self.start_debug_session_with_source(
                    target.language,
                    &target.source_file,
                    target.cursor_line,
                    source_text,
                );
            }
        }
    }

    pub fn connect_tcp_adapter(
        &mut self,
        adapter_name: &str,
        addr: &str,
        target: &DapLaunchTarget,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<()> {
        if let Some(mut existing) = self.live_session.take() {
            existing.disconnect(true);
        }
        self.call_stack.clear();
        self.variables.clear();
        self.threads.clear();
        self.eval_results.clear();
        self.console_output.clear();
        self.selected_frame = 0;

        let initial_bps = self.grouped_breakpoint_specs();
        let session = DapClientSession::connect_tcp(
            adapter_name,
            addr,
            target.clone(),
            initial_bps,
            wakeup,
        )?;

        self.live_session = Some(session);
        self.transport_mode = DapTransportMode::LiveTcp {
            adapter: adapter_name.to_string(),
            addr: addr.to_string(),
        };
        self.active_adapter = adapter_name.to_string();
        self.active_language = target.language;
        self.state = DebugSessionState::Running;
        self.push_console_line(format!(
            "[DAP] Connected to {adapter_name} at {addr} for {}",
            target.program.display()
        ));
        Ok(())
    }

    pub fn poll_updates(&mut self) -> bool {
        let events = match &self.live_session {
            Some(session) => session.try_recv_events(),
            None => return false,
        };
        if events.is_empty() {
            return false;
        }

        let mut should_drop_session = false;
        let mut watches_to_eval_frame: Option<u64> = None;

        for event in events {
            match event {
                DapSessionEvent::Initialized => {
                    self.push_console_line(format!(
                        "[DAP] Adapter '{}' initialized",
                        self.active_adapter
                    ));
                }
                DapSessionEvent::Stopped {
                    thread_id,
                    reason,
                    description,
                } => {
                    let detail = description
                        .map(|d| format!(" ({d})"))
                        .unwrap_or_default();
                    self.push_console_line(format!(
                        "[DAP] Stopped on thread #{thread_id}: {reason}{detail}"
                    ));
                    if !matches!(self.state, DebugSessionState::PausedAtBreakpoint { .. }) {
                        let fallback_file = self
                            .call_stack
                            .first()
                            .map(|f| f.file.clone())
                            .unwrap_or_default();
                        let fallback_line = self
                            .call_stack
                            .first()
                            .map(|f| f.line.saturating_sub(1))
                            .unwrap_or(0);
                        self.state = DebugSessionState::PausedAtBreakpoint {
                            file: fallback_file,
                            line: fallback_line,
                        };
                    }
                }
                DapSessionEvent::Continued { thread_id } => {
                    self.state = DebugSessionState::Running;
                    self.push_console_line(format!("[DAP] Thread #{thread_id} continued"));
                }
                DapSessionEvent::Threads(threads) => {
                    self.threads = threads;
                }
                DapSessionEvent::StackTrace { frames, .. } => {
                    self.call_stack = frames;
                    self.selected_frame = 0;
                    if let Some(top) = self.call_stack.first() {
                        self.state = DebugSessionState::PausedAtBreakpoint {
                            file: top.file.clone(),
                            line: top.line.saturating_sub(1),
                        };
                        watches_to_eval_frame = Some(top.id);
                    }
                }
                DapSessionEvent::Variables(vars) => {
                    self.variables = vars;
                }
                DapSessionEvent::Output { category, text } => {
                    for line in text.lines() {
                        let trimmed = line.trim_end();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if category == "stderr" {
                            self.push_console_line(format!("[stderr] {trimmed}"));
                        } else {
                            self.push_console_line(trimmed.to_string());
                        }
                    }
                }
                DapSessionEvent::EvaluateResult {
                    expression,
                    result,
                    type_name,
                } => {
                    let formatted = match type_name {
                        Some(ty) if !ty.is_empty() => format!("{result} ({ty})"),
                        _ => result,
                    };
                    self.eval_results.insert(expression, formatted);
                }
                DapSessionEvent::Terminated => {
                    self.push_console_line("[DAP] Debug session terminated");
                    self.state = DebugSessionState::Inactive;
                    should_drop_session = true;
                }
                DapSessionEvent::Exited { exit_code } => {
                    let code_str = exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    self.push_console_line(format!("[DAP] Target exited with code {code_str}"));
                }
                DapSessionEvent::Error(err) => {
                    self.push_console_line(format!("[DAP Error] {err}"));
                }
                DapSessionEvent::Disconnected { reason } => {
                    self.push_console_line(format!("[DAP] Disconnected: {reason}"));
                    self.state = DebugSessionState::Inactive;
                    should_drop_session = true;
                }
            }
        }

        if let Some(frame_id) = watches_to_eval_frame {
            if let Some(session) = &self.live_session {
                for watch in &self.watches {
                    session.evaluate(watch, Some(frame_id));
                }
            }
        }

        if should_drop_session {
            self.live_session = None;
            self.transport_mode = DapTransportMode::Simulated;
        }

        true
    }

    pub fn evaluate_expression_live(&mut self, expr: &str) -> String {
        let clean = expr.trim();
        if clean.is_empty() {
            return String::new();
        }
        if let Some(session) = &self.live_session {
            let frame_id = self
                .call_stack
                .get(self.selected_frame)
                .map(|f| f.id)
                .or_else(|| session.active_frame_id());
            session.evaluate(clean, frame_id);
            if let Some(cached) = self.eval_results.get(clean) {
                return cached.clone();
            }
            if let Some(var) = self.variables.iter().find(|v| v.name == clean) {
                return format!("{} ({})", var.value, var.type_name);
            }
            return format!("<evaluating: {clean}>");
        }

        if self.state == DebugSessionState::Inactive {
            return "<not running>".to_string();
        }
        if let Some(val) = eval_simulated_expression(clean, &self.variables) {
            return val;
        }
        self.evaluate_watch(clean)
    }

    pub fn start_debug_session(&mut self, lang: LanguageId, file: &Path, cursor_line: usize) {
        let source = std::fs::read_to_string(file).unwrap_or_default();
        self.start_debug_session_with_source(lang, file, cursor_line, &source);
    }

    pub fn start_debug_session_with_source(
        &mut self,
        lang: LanguageId,
        file: &Path,
        cursor_line: usize,
        source_text: &str,
    ) {
        if let Some(mut existing) = self.live_session.take() {
            existing.disconnect(true);
        }
        self.transport_mode = DapTransportMode::Simulated;
        self.eval_results.clear();
        self.active_language = lang;
        self.active_adapter = lang
            .default_dap_adapter()
            .unwrap_or("codelldb")
            .to_string();
        self.cached_source_lines = source_text.lines().map(ToOwned::to_owned).collect();

        let hit_line = self
            .breakpoints
            .iter()
            .find(|(p, _)| p == file)
            .and_then(|(_, set)| set.iter().next().copied())
            .unwrap_or(cursor_line);

        self.state = DebugSessionState::PausedAtBreakpoint {
            file: file.to_path_buf(),
            line: hit_line,
        };
        self.threads = vec![DapThreadInfo {
            id: 1,
            name: "main".to_string(),
        }];
        self.selected_frame = 0;
        self.rebuild_frame_and_variables(file, hit_line);
    }

    fn rebuild_frame_and_variables(&mut self, file: &Path, hit_line: usize) {
        let lang = self.active_language;
        let enclosing_fn = find_enclosing_function_name(&self.cached_source_lines, hit_line, lang)
            .unwrap_or_else(|| format!("{}::active_frame()", lang.display_name()));

        self.call_stack = vec![
            StackFrameItem {
                id: 1,
                name: enclosing_fn,
                file: file.to_path_buf(),
                line: hit_line + 1,
            },
            StackFrameItem {
                id: 2,
                name: "ide_app::main_event_loop()".to_string(),
                file: file.to_path_buf(),
                line: 1,
            },
        ];

        let mut vars = extract_local_variables_near_line(&self.cached_source_lines, hit_line, lang);
        vars.push(DebugVariable {
            name: "language".to_string(),
            type_name: "LanguageId".to_string(),
            value: format!("{:?}", lang),
        });
        vars.push(DebugVariable {
            name: "adapter".to_string(),
            type_name: "&str".to_string(),
            value: format!("\"{}\"", self.active_adapter),
        });
        vars.push(DebugVariable {
            name: "breakpoint_line".to_string(),
            type_name: "usize".to_string(),
            value: (hit_line + 1).to_string(),
        });
        self.variables = vars;
    }

    pub fn step_over(&mut self) {
        if let Some(session) = &self.live_session {
            session.step_over();
            self.state = DebugSessionState::Running;
            return;
        }
        if let DebugSessionState::PausedAtBreakpoint { file, line } = self.state.clone() {
            let max_line = self.cached_source_lines.len().saturating_sub(1);
            let next_line = if max_line > 0 {
                (line + 1).min(max_line)
            } else {
                line + 1
            };
            self.state = DebugSessionState::PausedAtBreakpoint {
                file: file.clone(),
                line: next_line,
            };
            self.rebuild_frame_and_variables(&file, next_line);
        }
    }

    pub fn step_into(&mut self) {
        if let Some(session) = &self.live_session {
            session.step_into();
            self.state = DebugSessionState::Running;
            return;
        }
        if let DebugSessionState::PausedAtBreakpoint { file, line } = self.state.clone() {
            let next_line = line + 1;
            self.state = DebugSessionState::PausedAtBreakpoint {
                file: file.clone(),
                line: next_line,
            };
            self.rebuild_frame_and_variables(&file, next_line);
            if let Some(cur_line_str) = self.cached_source_lines.get(line) {
                if let Some(callee) = extract_called_function(cur_line_str) {
                    self.call_stack.insert(
                        0,
                        StackFrameItem {
                            id: (self.call_stack.len() as u64) + 1,
                            name: format!("{callee}()"),
                            file,
                            line: next_line + 1,
                        },
                    );
                    self.selected_frame = 0;
                }
            }
        }
    }

    pub fn step_out(&mut self) {
        if let Some(session) = &self.live_session {
            session.step_out();
            self.state = DebugSessionState::Running;
            return;
        }
        if let DebugSessionState::PausedAtBreakpoint { file, line } = self.state.clone() {
            if self.call_stack.len() > 2 {
                self.call_stack.remove(0);
            }
            let next_line = line.saturating_add(1);
            self.state = DebugSessionState::PausedAtBreakpoint {
                file: file.clone(),
                line: next_line,
            };
            if let Some(top) = self.call_stack.first_mut() {
                top.line = next_line + 1;
            }
            self.selected_frame = 0;
        }
    }

    /// 继续执行至当前文件的下一个断点；若后续无断点则回到首个断点或保持就绪
    pub fn continue_execution(&mut self) {
        if let Some(session) = &self.live_session {
            session.continue_execution();
            self.state = DebugSessionState::Running;
            return;
        }
        if let DebugSessionState::PausedAtBreakpoint { file, line } = self.state.clone() {
            let next_bp = self
                .breakpoints
                .iter()
                .find(|(p, _)| p == &file)
                .and_then(|(_, set)| {
                    set.iter()
                        .copied()
                        .find(|&bp| bp > line)
                        .or_else(|| set.iter().next().copied())
                });
            if let Some(hit) = next_bp {
                self.state = DebugSessionState::PausedAtBreakpoint {
                    file: file.clone(),
                    line: hit,
                };
                self.rebuild_frame_and_variables(&file, hit);
            } else {
                self.stop();
            }
        }
    }

    pub fn select_frame(&mut self, idx: usize) -> Option<(PathBuf, usize)> {
        let frame = self.call_stack.get(idx)?.clone();
        self.selected_frame = idx;
        if let Some(session) = &self.live_session {
            session.request_scopes(frame.id);
        }
        Some((frame.file, frame.line))
    }

    pub fn add_watch(&mut self, expr: impl Into<String>) {
        let trimmed = expr.into().trim().to_string();
        if !trimmed.is_empty() && !self.watches.contains(&trimmed) {
            if let Some(session) = &self.live_session {
                let frame_id = self
                    .call_stack
                    .get(self.selected_frame)
                    .map(|f| f.id)
                    .or_else(|| session.active_frame_id());
                session.evaluate(&trimmed, frame_id);
            }
            self.watches.push(trimmed);
        }
    }

    pub fn remove_watch(&mut self, idx: usize) {
        if idx < self.watches.len() {
            let removed = self.watches.remove(idx);
            self.eval_results.remove(&removed);
        }
    }

    pub fn evaluate_watch(&self, expr: &str) -> String {
        let clean = expr.trim();
        if let Some(cached) = self.eval_results.get(clean) {
            return cached.clone();
        }
        if let Some(var) = self.variables.iter().find(|v| v.name == clean) {
            return format!("{} ({})", var.value, var.type_name);
        }
        if self.state == DebugSessionState::Inactive {
            return "<not running>".to_string();
        }
        match clean {
            "self.active_agent" => "\"GoogleAntigravityAcp\"".to_string(),
            "workspace.dirty_buffers()" => "0".to_string(),
            _ => {
                if let Some(var) = self
                    .variables
                    .iter()
                    .find(|v| clean.starts_with(&format!("{}.", v.name)))
                {
                    format!("<field of {}: {}>", var.name, var.value)
                } else {
                    format!("<evaluated: {clean}>")
                }
            }
        }
    }

    pub fn stop(&mut self) {
        if let Some(mut session) = self.live_session.take() {
            session.disconnect(true);
        }
        self.transport_mode = DapTransportMode::Simulated;
        self.state = DebugSessionState::Inactive;
        self.call_stack.clear();
        self.variables.clear();
        self.threads.clear();
        self.eval_results.clear();
        self.selected_frame = 0;
    }

    /// 导出当前断点栈与局部变量，一键发送给 Claude / Codex / Antigravity 进行 AI 调试分析
    pub fn export_ai_debug_context(&self) -> String {
        let mut out = format!("### DAP Debugger Snapshot ({})\n", self.active_adapter);
        out.push_str(&format!("- Transport: `{}`\n", self.mode_label()));
        out.push_str(&format!("- State: `{:?}`\n", self.state));
        out.push_str("- Call Stack:\n");
        for frame in &self.call_stack {
            out.push_str(&format!(
                "  - #{}: `{}` at `{}:{}`\n",
                frame.id,
                frame.name,
                frame.file.display(),
                frame.line
            ));
        }
        out.push_str("- Local Variables:\n");
        for var in &self.variables {
            out.push_str(&format!(
                "  - `{}` ({}) = `{}`\n",
                var.name, var.type_name, var.value
            ));
        }
        if !self.watches.is_empty() {
            out.push_str("- Watches:\n");
            for w in &self.watches {
                out.push_str(&format!("  - `{w}` = `{}`\n", self.evaluate_watch(w)));
            }
        }
        out
    }

    /// 构造标准 DAP `initialize` 请求包
    pub fn build_initialize_request(seq: u64, adapter_id: &str) -> Value {
        json!({
            "seq": seq,
            "type": "request",
            "command": "initialize",
            "arguments": {
                "clientID": "rust-ai-ide",
                "clientName": "Rust AI IDE",
                "adapterID": adapter_id,
                "linesStartAt1": true,
                "columnsStartAt1": true,
                "pathFormat": "path",
                "supportsVariableType": true,
                "supportsRunInTerminalRequest": false
            }
        })
    }

    /// 构造标准 DAP `setBreakpoints` 请求包
    pub fn build_set_breakpoints_request(seq: u64, file: &Path, lines: &[usize]) -> Value {
        let bps: Vec<Value> = lines.iter().map(|l| json!({ "line": l + 1 })).collect();
        json!({
            "seq": seq,
            "type": "request",
            "command": "setBreakpoints",
            "arguments": {
                "source": { "path": file.to_string_lossy() },
                "breakpoints": bps
            }
        })
    }

    /// 构造支持条件断点、命中次数与日志点的 DAP `setBreakpoints` 请求包
    pub fn build_set_breakpoints_with_specs_request(
        seq: u64,
        file: &Path,
        specs: &[BreakpointConditionSpec],
    ) -> Value {
        let bps: Vec<Value> = specs
            .iter()
            .filter(|s| s.enabled)
            .map(|spec| {
                let mut obj = serde_json::Map::new();
                obj.insert("line".to_string(), json!(spec.line + 1));
                if let Some(cond) = &spec.condition {
                    if !cond.trim().is_empty() {
                        obj.insert("condition".to_string(), json!(cond));
                    }
                }
                if let Some(hit) = &spec.hit_condition {
                    if !hit.trim().is_empty() {
                        obj.insert("hitCondition".to_string(), json!(hit));
                    }
                }
                if let Some(log) = &spec.log_message {
                    if !log.trim().is_empty() {
                        obj.insert("logMessage".to_string(), json!(log));
                    }
                }
                Value::Object(obj)
            })
            .collect();

        json!({
            "seq": seq,
            "type": "request",
            "command": "setBreakpoints",
            "arguments": {
                "source": { "path": file.to_string_lossy() },
                "breakpoints": bps
            }
        })
    }

    /// 构造标准 DAP `launch` 请求包
    pub fn build_launch_request(seq: u64, adapter_id: &str, target: &DapLaunchTarget) -> Value {
        let name = target
            .program
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("target");
        let mut args = serde_json::Map::new();
        args.insert("type".to_string(), json!(adapter_id));
        args.insert("request".to_string(), json!("launch"));
        args.insert("name".to_string(), json!(format!("Debug {name}")));
        args.insert("program".to_string(), json!(target.program.to_string_lossy()));
        args.insert("cwd".to_string(), json!(target.cwd.to_string_lossy()));
        args.insert("args".to_string(), json!(target.args));
        args.insert("stopOnEntry".to_string(), json!(false));

        match adapter_id {
            "codelldb" | "lldb-dap" => {
                if target.language == LanguageId::Rust {
                    args.insert("sourceLanguages".to_string(), json!(["rust"]));
                }
            }
            "debugpy" => {
                args.insert("console".to_string(), json!("internalConsole"));
                args.insert("justMyCode".to_string(), json!(true));
            }
            "js-debug" => {
                args.insert("console".to_string(), json!("internalConsole"));
            }
            "dlv" => {
                args.insert("mode".to_string(), json!("debug"));
            }
            _ => {}
        }

        json!({
            "seq": seq,
            "type": "request",
            "command": "launch",
            "arguments": Value::Object(args)
        })
    }

    /// 构造标准 DAP `attach` 请求包
    pub fn build_attach_request(seq: u64, adapter_id: &str, port_or_pid: u64) -> Value {
        let arguments = match adapter_id {
            "codelldb" | "lldb-dap" => json!({
                "type": adapter_id,
                "request": "attach",
                "pid": port_or_pid
            }),
            _ => json!({
                "type": adapter_id,
                "request": "attach",
                "host": "127.0.0.1",
                "port": port_or_pid
            }),
        };
        json!({
            "seq": seq,
            "type": "request",
            "command": "attach",
            "arguments": arguments
        })
    }

    /// 构造标准 DAP `configurationDone` 请求包
    pub fn build_configuration_done_request(seq: u64) -> Value {
        json!({
            "seq": seq,
            "type": "request",
            "command": "configurationDone",
            "arguments": {}
        })
    }

    /// 构造标准 DAP `threads` 请求包
    pub fn build_threads_request(seq: u64) -> Value {
        json!({
            "seq": seq,
            "type": "request",
            "command": "threads"
        })
    }

    /// 构造标准 DAP `stackTrace` 请求包
    pub fn build_stack_trace_request(seq: u64, thread_id: u64) -> Value {
        json!({
            "seq": seq,
            "type": "request",
            "command": "stackTrace",
            "arguments": {
                "threadId": thread_id,
                "startFrame": 0,
                "levels": 40
            }
        })
    }

    /// 构造标准 DAP `scopes` 请求包
    pub fn build_scopes_request(seq: u64, frame_id: u64) -> Value {
        json!({
            "seq": seq,
            "type": "request",
            "command": "scopes",
            "arguments": {
                "frameId": frame_id
            }
        })
    }

    /// 构造标准 DAP `variables` 请求包
    pub fn build_variables_request(seq: u64, variables_reference: u64) -> Value {
        json!({
            "seq": seq,
            "type": "request",
            "command": "variables",
            "arguments": {
                "variablesReference": variables_reference
            }
        })
    }

    /// 构造标准 DAP `evaluate` 请求包
    pub fn build_evaluate_request(seq: u64, expression: &str, frame_id: Option<u64>) -> Value {
        let mut args = serde_json::Map::new();
        args.insert("expression".to_string(), json!(expression));
        args.insert("context".to_string(), json!("watch"));
        if let Some(fid) = frame_id {
            args.insert("frameId".to_string(), json!(fid));
        }
        json!({
            "seq": seq,
            "type": "request",
            "command": "evaluate",
            "arguments": Value::Object(args)
        })
    }

    /// 构造标准 DAP `pause` 请求包
    pub fn build_pause_request(seq: u64, thread_id: u64) -> Value {
        json!({
            "seq": seq,
            "type": "request",
            "command": "pause",
            "arguments": { "threadId": thread_id }
        })
    }

    /// 构造标准 DAP `disconnect` 请求包
    pub fn build_disconnect_request(seq: u64, terminate_debuggee: bool) -> Value {
        json!({
            "seq": seq,
            "type": "request",
            "command": "disconnect",
            "arguments": {
                "restart": false,
                "terminateDebuggee": terminate_debuggee
            }
        })
    }

    /// 构造标准 DAP `next` (Step Over) 请求包
    pub fn build_next_request(seq: u64, thread_id: u64) -> Value {
        json!({
            "seq": seq,
            "type": "request",
            "command": "next",
            "arguments": { "threadId": thread_id }
        })
    }

    /// 构造标准 DAP `stepIn` (Step Into) 请求包
    pub fn build_step_in_request(seq: u64, thread_id: u64) -> Value {
        json!({
            "seq": seq,
            "type": "request",
            "command": "stepIn",
            "arguments": { "threadId": thread_id }
        })
    }

    /// 构造标准 DAP `stepOut` (Step Out) 请求包
    pub fn build_step_out_request(seq: u64, thread_id: u64) -> Value {
        json!({
            "seq": seq,
            "type": "request",
            "command": "stepOut",
            "arguments": { "threadId": thread_id }
        })
    }

    /// 构造标准 DAP `continue` 请求包
    pub fn build_continue_request(seq: u64, thread_id: u64) -> Value {
        json!({
            "seq": seq,
            "type": "request",
            "command": "continue",
            "arguments": { "threadId": thread_id }
        })
    }
}

/// 编码符合 DAP 标准协议头的 `Content-Length: ...\r\n\r\n{json}` 帧
pub fn encode_dap_frame(payload: &Value) -> Result<Vec<u8>> {
    let body = serde_json::to_vec(payload)?;
    let mut frame = Vec::with_capacity(body.len() + 32);
    write!(frame, "Content-Length: {}\r\n\r\n", body.len())?;
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// 从字节流解码一条符合 DAP 标准协议头的消息
pub fn decode_dap_frame<R: BufRead + Read>(reader: &mut R) -> Result<Value> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            return Err(anyhow!("EOF while reading DAP frame headers"));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if trimmed.len() >= 15 && trimmed[..15].eq_ignore_ascii_case("content-length:") {
            content_length = Some(trimmed[15..].trim().parse::<usize>()?);
        }
    }
    let len = content_length.ok_or_else(|| anyhow!("Missing Content-Length in DAP frame"))?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    Ok(serde_json::from_slice(&buf)?)
}

fn eval_simulated_expression(expr: &str, vars: &[DebugVariable]) -> Option<String> {
    if let Some(var) = vars.iter().find(|v| v.name == expr) {
        return Some(format!("{} ({})", var.value, var.type_name));
    }

    if let Some(target) = expr.strip_suffix(".len()") {
        if let Some(var) = vars.iter().find(|v| v.name == target.trim()) {
            let v = var.value.trim();
            if (v.starts_with('"') && v.ends_with('"') && v.len() >= 2)
                || (v.starts_with('\'') && v.ends_with('\'') && v.len() >= 2)
            {
                let inner = &v[1..v.len() - 1];
                return Some(format!("{} (usize)", inner.len()));
            }
            if let Some(inner) = v
                .strip_prefix("vec![")
                .or_else(|| v.strip_prefix('['))
                .and_then(|s| s.strip_suffix(']'))
            {
                let count = if inner.trim().is_empty() {
                    0
                } else {
                    inner.split(',').count()
                };
                return Some(format!("{count} (usize)"));
            }
        }
    }

    let resolve_i64 = |tok: &str| -> Option<i64> {
        let t = tok.trim();
        if let Ok(n) = t.replace('_', "").parse::<i64>() {
            return Some(n);
        }
        vars.iter()
            .find(|v| v.name == t)
            .and_then(|v| v.value.trim().replace('_', "").parse::<i64>().ok())
    };

    for op in ["==", "!=", ">=", "<=", ">", "<"] {
        if let Some((lhs, rhs)) = expr.split_once(op) {
            if let (Some(a), Some(b)) = (resolve_i64(lhs), resolve_i64(rhs)) {
                let res = match op {
                    "==" => a == b,
                    "!=" => a != b,
                    ">=" => a >= b,
                    "<=" => a <= b,
                    ">" => a > b,
                    "<" => a < b,
                    _ => unreachable!(),
                };
                return Some(format!("{res} (bool)"));
            }
        }
    }

    for op in ['+', '-', '*', '/', '%'] {
        if let Some((lhs, rhs)) = expr.split_once(op) {
            if let (Some(a), Some(b)) = (resolve_i64(lhs), resolve_i64(rhs)) {
                let res = match op {
                    '+' => Some(a.saturating_add(b)),
                    '-' => Some(a.saturating_sub(b)),
                    '*' => Some(a.saturating_mul(b)),
                    '/' => a.checked_div(b),
                    '%' => a.checked_rem(b),
                    _ => None,
                }?;
                return Some(format!("{res} (i64)"));
            }
        }
    }

    None
}

fn find_enclosing_function_name(
    lines: &[String],
    hit_line: usize,
    lang: LanguageId,
) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    let upper = hit_line.min(lines.len() - 1);
    for idx in (0..=upper).rev() {
        let trimmed = lines[idx].trim();
        match lang {
            LanguageId::Rust => {
                if let Some(pos) = trimmed.find("fn ") {
                    let after = &trimmed[pos + 3..];
                    let name: String = after
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    if !name.is_empty() {
                        return Some(format!("{name}()"));
                    }
                }
            }
            LanguageId::TypeScript | LanguageId::JavaScript => {
                if let Some(pos) = trimmed.find("function ") {
                    let after = &trimmed[pos + 9..];
                    let name: String = after
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    if !name.is_empty() {
                        return Some(format!("{name}()"));
                    }
                }
            }
            LanguageId::Python => {
                if let Some(after) = trimmed
                    .strip_prefix("def ")
                    .or_else(|| trimmed.strip_prefix("async def "))
                {
                    let name: String = after
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    if !name.is_empty() {
                        return Some(format!("{name}()"));
                    }
                }
            }
            LanguageId::Java => {
                if let Some(before_paren) = trimmed.split('(').next() {
                    let clean = before_paren.trim();
                    if trimmed.contains('(')
                        && !clean.starts_with("//")
                        && !clean.starts_with('@')
                        && !trimmed.contains('=')
                    {
                        if let Some(name) = clean.split_whitespace().last() {
                            let valid = !name.is_empty()
                                && name
                                    .chars()
                                    .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
                                && !matches!(
                                    name,
                                    "if" | "for"
                                        | "while"
                                        | "switch"
                                        | "catch"
                                        | "synchronized"
                                        | "new"
                                        | "return"
                                );
                            if valid {
                                return Some(format!("{name}()"));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_local_variables_near_line(
    lines: &[String],
    hit_line: usize,
    lang: LanguageId,
) -> Vec<DebugVariable> {
    let mut vars = Vec::new();
    if lines.is_empty() {
        return vars;
    }
    let upper = hit_line.min(lines.len() - 1);
    let lower = upper.saturating_sub(24);
    for line in &lines[lower..=upper] {
        let trimmed = line.trim();
        let binding = match lang {
            LanguageId::Rust => trimmed
                .strip_prefix("let mut ")
                .or_else(|| trimmed.strip_prefix("let ")),
            LanguageId::TypeScript | LanguageId::JavaScript => trimmed
                .strip_prefix("const ")
                .or_else(|| trimmed.strip_prefix("let "))
                .or_else(|| trimmed.strip_prefix("var ")),
            LanguageId::Python => {
                if !trimmed.starts_with('#')
                    && !trimmed.starts_with("def ")
                    && !trimmed.starts_with("if ")
                {
                    Some(trimmed)
                } else {
                    None
                }
            }
            LanguageId::Java => {
                if !trimmed.starts_with("//")
                    && !trimmed.starts_with("/*")
                    && !trimmed.starts_with('*')
                    && !trimmed.starts_with("return ")
                    && !trimmed.starts_with("if ")
                    && !trimmed.starts_with("for ")
                    && !trimmed.starts_with("while ")
                {
                    Some(trimmed)
                } else {
                    None
                }
            }
            _ => None,
        };
        let Some(rest) = binding else {
            continue;
        };
        let Some((lhs, rhs)) = rest.split_once('=') else {
            continue;
        };
        if rhs.starts_with('=') {
            continue;
        }
        let lhs_clean = lhs.trim();
        let (var_name, explicit_ty) = if lang == LanguageId::Java {
            let mut parts: Vec<&str> = lhs_clean.split_whitespace().collect();
            let name = parts.pop().unwrap_or("");
            let ty = if parts.is_empty() {
                None
            } else {
                Some(parts.join(" "))
            };
            (name, ty)
        } else if let Some((n, ty)) = lhs_clean.split_once(':') {
            (n.trim(), Some(ty.trim().to_string()))
        } else {
            (lhs_clean, None)
        };
        if var_name.is_empty()
            || !var_name
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_')
        {
            continue;
        }
        let val = rhs.trim().trim_end_matches(';').trim().to_string();
        let inferred_ty = explicit_ty.unwrap_or_else(|| infer_expr_type(&val));
        if let Some(existing) = vars
            .iter_mut()
            .find(|v: &&mut DebugVariable| v.name == var_name)
        {
            existing.value = val;
        } else {
            vars.push(DebugVariable {
                name: var_name.to_string(),
                type_name: inferred_ty,
                value: val,
            });
        }
    }
    vars
}

fn infer_expr_type(expr: &str) -> String {
    if expr.starts_with('"') || expr.starts_with('\'') {
        "&str".to_string()
    } else if expr == "true" || expr == "false" || expr == "True" || expr == "False" {
        "bool".to_string()
    } else if expr.chars().all(|c| c.is_ascii_digit() || c == '_') && !expr.is_empty() {
        "i32".to_string()
    } else if expr.starts_with("vec![") || expr.starts_with('[') {
        "Vec<_>".to_string()
    } else {
        "auto".to_string()
    }
}

fn extract_called_function(line: &str) -> Option<String> {
    let before_paren = line.split('(').next()?.trim();
    let ident: String = before_paren
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == ':')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if ident.is_empty() || matches!(ident.as_str(), "if" | "while" | "for" | "match" | "fn") {
        None
    } else {
        Some(ident)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn test_dap_breakpoints_and_session() {
        let mut dap = DapDebugEngine::new();
        let file = PathBuf::from("src/main.rs");
        assert!(dap.toggle_breakpoint(&file, 10));
        assert!(dap.has_breakpoint(&file, 10));
        dap.start_debug_session(LanguageId::Rust, &file, 0);
        assert_eq!(
            dap.state,
            DebugSessionState::PausedAtBreakpoint {
                file: file.clone(),
                line: 10
            }
        );
        dap.step_over();
        assert_eq!(
            dap.state,
            DebugSessionState::PausedAtBreakpoint { file, line: 11 }
        );
    }

    #[test]
    fn test_dap_frame_encoding_and_source_variables() {
        let req = DapDebugEngine::build_initialize_request(1, "codelldb");
        let encoded = encode_dap_frame(&req).unwrap();
        let mut cur = Cursor::new(encoded);
        let decoded = decode_dap_frame(&mut cur).unwrap();
        assert_eq!(decoded["command"], "initialize");

        let mut dap = DapDebugEngine::new();
        let file = PathBuf::from("src/demo.rs");
        let src = "fn compute_total() {\n    let count = 42;\n    let label = \"ready\";\n    println!(\"{count}\");\n}\n";
        dap.start_debug_session_with_source(LanguageId::Rust, &file, 2, src);
        assert_eq!(dap.call_stack[0].name, "compute_total()");
        assert!(dap
            .variables
            .iter()
            .any(|v| v.name == "count" && v.value == "42"));
        assert!(dap.variables.iter().any(|v| v.name == "label"));
        assert!(dap.evaluate_watch("count").contains("42"));
    }

    #[test]
    fn test_java_dap_debug_session_frame_and_variables() {
        let mut dap = DapDebugEngine::new();
        let file = PathBuf::from("src/main/java/com/example/OrderService.java");
        let src = "\
public class OrderService {
    public int calculateTotal(int base) {
        final int tax = 8;
        var label = \"paid\";
        return base + tax;
    }
}
";
        dap.start_debug_session_with_source(LanguageId::Java, &file, 4, src);
        assert_eq!(dap.active_adapter, "java-debug");
        assert_eq!(dap.call_stack[0].name, "calculateTotal()");
        assert!(dap
            .variables
            .iter()
            .any(|v| v.name == "tax" && v.type_name == "final int" && v.value == "8"));
        assert!(dap
            .variables
            .iter()
            .any(|v| v.name == "label" && v.value == "\"paid\""));
    }

    #[test]
    fn test_dap_protocol_request_builders_and_breakpoint_specs() {
        let file = PathBuf::from("src/engine.rs");
        let specs = vec![
            BreakpointConditionSpec {
                file: file.clone(),
                line: 9,
                condition: Some("count > 10".to_string()),
                hit_condition: Some("== 3".to_string()),
                log_message: Some("hit count={count}".to_string()),
                enabled: true,
            },
            BreakpointConditionSpec {
                file: file.clone(),
                line: 14,
                condition: None,
                hit_condition: None,
                log_message: None,
                enabled: false,
            },
        ];

        let bp_req = DapDebugEngine::build_set_breakpoints_with_specs_request(2, &file, &specs);
        assert_eq!(bp_req["command"], "setBreakpoints");
        let bp_arr = bp_req["arguments"]["breakpoints"].as_array().unwrap();
        assert_eq!(bp_arr.len(), 1);
        assert_eq!(bp_arr[0]["line"], 10);
        assert_eq!(bp_arr[0]["condition"], "count > 10");
        assert_eq!(bp_arr[0]["hitCondition"], "== 3");
        assert_eq!(bp_arr[0]["logMessage"], "hit count={count}");

        let target = DapLaunchTarget {
            program: PathBuf::from("target/debug/demo"),
            cwd: PathBuf::from("."),
            args: vec!["--flag".to_string()],
            language: LanguageId::Rust,
            source_file: file.clone(),
            cursor_line: 9,
        };
        let launch = DapDebugEngine::build_launch_request(3, "codelldb", &target);
        assert_eq!(launch["command"], "launch");
        assert_eq!(launch["arguments"]["program"], "target/debug/demo");
        assert_eq!(launch["arguments"]["sourceLanguages"][0], "rust");

        let attach_pid = DapDebugEngine::build_attach_request(4, "codelldb", 4242);
        assert_eq!(attach_pid["command"], "attach");
        assert_eq!(attach_pid["arguments"]["pid"], 4242);

        let attach_port = DapDebugEngine::build_attach_request(5, "debugpy", 5678);
        assert_eq!(attach_port["arguments"]["port"], 5678);

        assert_eq!(
            DapDebugEngine::build_configuration_done_request(6)["command"],
            "configurationDone"
        );
        assert_eq!(DapDebugEngine::build_threads_request(7)["command"], "threads");
        assert_eq!(
            DapDebugEngine::build_stack_trace_request(8, 1)["arguments"]["threadId"],
            1
        );
        assert_eq!(
            DapDebugEngine::build_scopes_request(9, 100)["arguments"]["frameId"],
            100
        );
        assert_eq!(
            DapDebugEngine::build_variables_request(10, 500)["arguments"]["variablesReference"],
            500
        );
        let eval = DapDebugEngine::build_evaluate_request(11, "x + 1", Some(100));
        assert_eq!(eval["command"], "evaluate");
        assert_eq!(eval["arguments"]["frameId"], 100);
        assert_eq!(
            DapDebugEngine::build_pause_request(12, 1)["command"],
            "pause"
        );
        let disc = DapDebugEngine::build_disconnect_request(13, true);
        assert_eq!(disc["command"], "disconnect");
        assert_eq!(disc["arguments"]["terminateDebuggee"], true);
    }

    #[test]
    fn test_simulated_expression_eval_and_fallback_discovery() {
        let adapters = DapDebugEngine::discover_installed_adapters();
        assert!(adapters.iter().any(|(a, _)| a.id == "codelldb"));
        assert!(adapters.iter().any(|(a, _)| a.id == "lldb-dap"));
        assert!(adapters.iter().any(|(a, _)| a.id == "debugpy"));
        assert!(adapters.iter().any(|(a, _)| a.id == "js-debug"));
        assert!(adapters.iter().any(|(a, _)| a.id == "dlv"));
        assert!(adapters.iter().any(|(a, _)| a.id == "java-debug"));

        let mut dap = DapDebugEngine::new();
        let file = PathBuf::from("src/sim.rs");
        let src = "fn run() {\n    let count = 42;\n    let label = \"hello\";\n}\n";
        let target = DapLaunchTarget {
            program: PathBuf::from("nonexistent_binary_for_fallback_test"),
            cwd: PathBuf::from("."),
            args: Vec::new(),
            language: LanguageId::Rust,
            source_file: file.clone(),
            cursor_line: 2,
        };
        dap.start_live_or_simulated_session(target, src, None);
        assert_eq!(dap.transport_mode(), &DapTransportMode::Simulated);
        assert_eq!(dap.mode_label(), "Simulated");
        assert!(!dap.console_output().is_empty());
        assert!(dap.console_output()[0].contains("falling back to simulated"));
        assert_eq!(dap.evaluate_expression_live("count + 8"), "50 (i64)");
        assert_eq!(dap.evaluate_expression_live("count > 10"), "true (bool)");
        assert_eq!(dap.evaluate_expression_live("label.len()"), "5 (usize)");
    }

    #[test]
    fn test_real_tcp_loopback_dap_handshake_and_state_sync() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let observed_commands = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let observed_bp_condition = Arc::new(std::sync::Mutex::new(None::<String>));
        let server_cmds = Arc::clone(&observed_commands);
        let server_bp_cond = Arc::clone(&observed_bp_condition);

        let src_file = PathBuf::from("src/live_demo.rs");
        let src_file_str = src_file.to_string_lossy().to_string();

        // 启动真实的 TCP 环回 Mock DAP 服务端
        let server_handle = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = stream.set_nodelay(true);
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let mut server_seq: u64 = 1;

            let mut send_frame = |payload: Value| {
                let bytes = encode_dap_frame(&payload).unwrap();
                writer.write_all(&bytes).unwrap();
                writer.flush().unwrap();
            };

            loop {
                let req = match decode_dap_frame(&mut reader) {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let req_seq = req["seq"].as_u64().unwrap_or(0);
                let cmd = req["command"].as_str().unwrap_or("").to_string();
                server_cmds.lock().unwrap().push(cmd.clone());

                match cmd.as_str() {
                    "initialize" => {
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "response",
                            "request_seq": req_seq,
                            "success": true,
                            "command": "initialize",
                            "body": {
                                "supportsConfigurationDoneRequest": true,
                                "supportsConditionalBreakpoints": true
                            }
                        }));
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "event",
                            "event": "initialized"
                        }));
                    }
                    "setBreakpoints" => {
                        if let Some(cond) = req["arguments"]["breakpoints"][0]["condition"].as_str()
                        {
                            *server_bp_cond.lock().unwrap() = Some(cond.to_string());
                        }
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "response",
                            "request_seq": req_seq,
                            "success": true,
                            "command": "setBreakpoints",
                            "body": {
                                "breakpoints": [{ "verified": true, "line": 12 }]
                            }
                        }));
                    }
                    "configurationDone" => {
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "response",
                            "request_seq": req_seq,
                            "success": true,
                            "command": "configurationDone"
                        }));
                    }
                    "launch" => {
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "response",
                            "request_seq": req_seq,
                            "success": true,
                            "command": "launch"
                        }));
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "event",
                            "event": "output",
                            "body": {
                                "category": "stdout",
                                "output": "hello from live debuggee\n"
                            }
                        }));
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "event",
                            "event": "stopped",
                            "body": {
                                "reason": "breakpoint",
                                "threadId": 7,
                                "description": "Paused on breakpoint"
                            }
                        }));
                    }
                    "threads" => {
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "response",
                            "request_seq": req_seq,
                            "success": true,
                            "command": "threads",
                            "body": {
                                "threads": [
                                    { "id": 7, "name": "worker-main" },
                                    { "id": 8, "name": "tokio-runtime" }
                                ]
                            }
                        }));
                    }
                    "stackTrace" => {
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "response",
                            "request_seq": req_seq,
                            "success": true,
                            "command": "stackTrace",
                            "body": {
                                "stackFrames": [
                                    {
                                        "id": 101,
                                        "name": "process_order",
                                        "source": { "path": src_file_str },
                                        "line": 12,
                                        "column": 1
                                    },
                                    {
                                        "id": 102,
                                        "name": "main",
                                        "source": { "path": src_file_str },
                                        "line": 4,
                                        "column": 1
                                    }
                                ]
                            }
                        }));
                    }
                    "scopes" => {
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "response",
                            "request_seq": req_seq,
                            "success": true,
                            "command": "scopes",
                            "body": {
                                "scopes": [
                                    {
                                        "name": "Locals",
                                        "variablesReference": 501,
                                        "expensive": false
                                    }
                                ]
                            }
                        }));
                    }
                    "variables" => {
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "response",
                            "request_seq": req_seq,
                            "success": true,
                            "command": "variables",
                            "body": {
                                "variables": [
                                    { "name": "total", "value": "128", "type": "u64" },
                                    { "name": "status", "value": "\"ok\"", "type": "&str" }
                                ]
                            }
                        }));
                    }
                    "evaluate" => {
                        let expr = req["arguments"]["expression"].as_str().unwrap_or("");
                        let (res, ty) = match expr {
                            "total * 2" => ("256", "u64"),
                            "self.active_agent" => ("\"LiveAgent\"", "&str"),
                            _ => ("0", "i32"),
                        };
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "response",
                            "request_seq": req_seq,
                            "success": true,
                            "command": "evaluate",
                            "body": {
                                "result": res,
                                "type": ty,
                                "variablesReference": 0
                            }
                        }));
                    }
                    "next" | "stepIn" | "stepOut" | "continue" => {
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "response",
                            "request_seq": req_seq,
                            "success": true,
                            "command": cmd
                        }));
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "event",
                            "event": "continued",
                            "body": { "threadId": 7 }
                        }));
                    }
                    "disconnect" => {
                        server_seq += 1;
                        send_frame(json!({
                            "seq": server_seq,
                            "type": "response",
                            "request_seq": req_seq,
                            "success": true,
                            "command": "disconnect"
                        }));
                        break;
                    }
                    _ => {}
                }
            }
        });

        let mut engine = DapDebugEngine::new();
        engine.watches = vec!["total * 2".to_string()];
        engine.set_breakpoint_condition(
            &src_file,
            11,
            Some("total > 100".to_string()),
            Some("order total={total}".to_string()),
        );
        let spec = engine.breakpoint_spec(&src_file, 11).unwrap();
        assert_eq!(spec.condition.as_deref(), Some("total > 100"));
        assert_eq!(spec.log_message.as_deref(), Some("order total={total}"));

        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_cb_counter = Arc::clone(&wake_count);
        let wakeup: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wake_cb_counter.fetch_add(1, Ordering::Relaxed);
        });

        let target = DapLaunchTarget {
            program: PathBuf::from("target/debug/live_demo"),
            cwd: PathBuf::from("."),
            args: Vec::new(),
            language: LanguageId::Rust,
            source_file: src_file.clone(),
            cursor_line: 11,
        };

        engine
            .connect_tcp_adapter("codelldb", &addr, &target, Some(wakeup))
            .unwrap();
        assert_eq!(
            engine.transport_mode(),
            &DapTransportMode::LiveTcp {
                adapter: "codelldb".to_string(),
                addr: addr.clone()
            }
        );

        // 等待完整异步状态同步（threads -> stackTrace -> scopes -> variables -> watch evaluate）
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            engine.poll_updates();
            let ready = matches!(
                engine.state,
                DebugSessionState::PausedAtBreakpoint { line: 11, .. }
            ) && !engine.call_stack.is_empty()
                && engine.variables.iter().any(|v| v.name == "total")
                && engine.evaluate_watch("total * 2") == "256 (u64)";
            if ready {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }

        assert!(wake_count.load(Ordering::Relaxed) > 0);
        assert_eq!(
            engine.state,
            DebugSessionState::PausedAtBreakpoint {
                file: src_file.clone(),
                line: 11
            }
        );
        assert_eq!(engine.threads().len(), 2);
        assert_eq!(engine.threads()[0].name, "worker-main");
        assert_eq!(engine.call_stack.len(), 2);
        assert_eq!(engine.call_stack[0].name, "process_order");
        assert_eq!(engine.call_stack[0].line, 12);
        assert!(engine
            .variables
            .iter()
            .any(|v| v.name == "total" && v.value == "128" && v.type_name == "u64"));
        assert!(engine
            .variables
            .iter()
            .any(|v| v.name == "status" && v.value == "\"ok\""));
        assert!(engine
            .console_output()
            .iter()
            .any(|line| line.contains("hello from live debuggee")));
        assert_eq!(engine.evaluate_watch("total * 2"), "256 (u64)");

        // 测试动态实时求值
        let _ = engine.evaluate_expression_live("self.active_agent");
        let eval_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < eval_deadline {
            engine.poll_updates();
            if engine.evaluate_watch("self.active_agent") == "\"LiveAgent\" (&str)" {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            engine.evaluate_watch("self.active_agent"),
            "\"LiveAgent\" (&str)"
        );

        // 测试实时单步与动态断点同步
        engine.step_over();
        assert_eq!(engine.state, DebugSessionState::Running);
        assert!(engine.toggle_breakpoint(&src_file, 20));
        thread::sleep(Duration::from_millis(40));
        engine.poll_updates();

        // 断开连接并验证服务端收到了完整握手与 disconnect
        engine.stop();
        assert_eq!(engine.state, DebugSessionState::Inactive);
        assert_eq!(engine.transport_mode(), &DapTransportMode::Simulated);

        server_handle.join().unwrap();

        assert_eq!(
            observed_bp_condition.lock().unwrap().as_deref(),
            Some("total > 100")
        );
        let cmds = observed_commands.lock().unwrap();
        for expected in [
            "initialize",
            "setBreakpoints",
            "configurationDone",
            "launch",
            "threads",
            "stackTrace",
            "scopes",
            "variables",
            "evaluate",
            "next",
            "disconnect",
        ] {
            assert!(
                cmds.iter().any(|c| c == expected),
                "Missing expected DAP command '{expected}' in {cmds:?}"
            );
        }
    }
}

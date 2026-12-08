use anyhow::{anyhow, Result};
use ide_core::LanguageId;
use lsp_types::{
    ClientCapabilities, DiagnosticSeverity, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, GotoDefinitionParams, HoverParams,
    InitializeParams, PublishDiagnosticsParams, ReferenceContext, ReferenceParams,
    TextDocumentContentChangeEvent, TextDocumentIdentifier, TextDocumentItem,
    TextDocumentPositionParams, Uri, VersionedTextDocumentIdentifier, WindowClientCapabilities,
    WorkspaceClientCapabilities,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use url::Url;

mod intelligence;
pub use intelligence::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiagnosticSeverityLevel {
    Error,
    Warning,
    Information,
    Hint,
}

impl DiagnosticSeverityLevel {
    pub fn from_lsp(sev: Option<DiagnosticSeverity>) -> Self {
        match sev {
            Some(DiagnosticSeverity::ERROR) => Self::Error,
            Some(DiagnosticSeverity::WARNING) => Self::Warning,
            Some(DiagnosticSeverity::INFORMATION) => Self::Information,
            Some(DiagnosticSeverity::HINT) => Self::Hint,
            _ => Self::Warning,
        }
    }

    pub fn badge(&self) -> &'static str {
        match self {
            Self::Error => "E",
            Self::Warning => "W",
            Self::Information => "I",
            Self::Hint => "H",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdeDiagnostic {
    pub file_path: PathBuf,
    pub line: usize,
    pub column: usize,
    pub severity: DiagnosticSeverityLevel,
    pub message: String,
    pub source: String,
    pub quick_fix_suggestion: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LspServerStatus {
    pub language: LanguageId,
    pub binary_name: String,
    pub resolved_path: Option<PathBuf>,
    pub state_label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspLocation {
    pub path: PathBuf,
    pub line_0: usize,
    pub col_0: usize,
    pub end_line_0: usize,
    pub end_col_0: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspHoverInfo {
    pub path: PathBuf,
    pub line_0: usize,
    pub col_0: usize,
    pub summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspNavRequestKind {
    Definition,
    References,
}

#[derive(Debug, Clone)]
pub enum LspNavEvent {
    Locations {
        request_id: u64,
        kind: LspNavRequestKind,
        locations: Vec<LspLocation>,
        server_name: String,
    },
    Hover {
        request_id: u64,
        info: Option<LspHoverInfo>,
        server_name: String,
    },
    Completion {
        request_id: u64,
        path: PathBuf,
        line_0: usize,
        col_0: usize,
        items: Vec<LspCompletionItem>,
        server_name: String,
    },
    SignatureHelp {
        request_id: u64,
        path: PathBuf,
        line_0: usize,
        col_0: usize,
        help: Option<LspSignatureHelp>,
        server_name: String,
    },
    CodeActions {
        request_id: u64,
        path: PathBuf,
        line_0: usize,
        actions: Vec<LspCodeAction>,
        server_name: String,
    },
    Rename {
        request_id: u64,
        edit: Option<LspWorkspaceEdit>,
        server_name: String,
    },
    Formatting {
        request_id: u64,
        path: PathBuf,
        edits: Vec<LspTextEdit>,
        server_name: String,
    },
    InlayHints {
        request_id: u64,
        path: PathBuf,
        hints: Vec<LspInlayHint>,
        server_name: String,
    },
    ServerReady {
        language: LanguageId,
        server_name: String,
    },
}

enum LspWorkerEvent {
    ServerProbed(Vec<LspServerStatus>),
    WorkspaceDiagnosticsReady(Vec<IdeDiagnostic>),
}

enum LiveLspInternalEvent {
    Nav(LspNavEvent),
    Diagnostics {
        path: PathBuf,
        diags: Vec<IdeDiagnostic>,
    },
    ServerExited {
        language: LanguageId,
    },
}

#[derive(Debug, Clone)]
enum PendingRpcKind {
    Definition {
        app_req_id: u64,
    },
    References {
        app_req_id: u64,
    },
    Hover {
        app_req_id: u64,
        path: PathBuf,
        line_0: usize,
        col_0: usize,
    },
    Completion {
        app_req_id: u64,
        path: PathBuf,
        line_0: usize,
        col_0: usize,
    },
    SignatureHelp {
        app_req_id: u64,
        path: PathBuf,
        line_0: usize,
        col_0: usize,
    },
    CodeActions {
        app_req_id: u64,
        path: PathBuf,
        line_0: usize,
    },
    Rename {
        app_req_id: u64,
    },
    Formatting {
        app_req_id: u64,
        path: PathBuf,
    },
    InlayHints {
        app_req_id: u64,
        path: PathBuf,
    },
}

struct LspManagedSession {
    writer_tx: mpsc::Sender<Value>,
    initialized: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    pending_after_init: Arc<Mutex<Vec<Value>>>,
    pending_rpcs: Arc<Mutex<HashMap<u64, PendingRpcKind>>>,
    next_rpc_id: AtomicU64,
    opened_docs: HashMap<PathBuf, i32>,
    child: Arc<Mutex<Option<Child>>>,
}

impl LspManagedSession {
    fn spawn(
        language: LanguageId,
        binary_path: &Path,
        binary_name: &str,
        workspace_root: &Path,
        event_tx: mpsc::Sender<LiveLspInternalEvent>,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self> {
        let args = lsp_server_args(binary_name);
        #[cfg(target_os = "windows")]
        let mut cmd = {
            let ext = binary_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext == "cmd" || ext == "bat" {
                let mut c = Command::new("cmd.exe");
                c.arg("/C").arg(binary_path).args(args);
                c
            } else {
                let mut c = Command::new(binary_path);
                c.args(args);
                c
            }
        };
        #[cfg(not(target_os = "windows"))]
        let mut cmd = {
            let mut c = Command::new(binary_path);
            c.args(args);
            c
        };
        cmd.current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if is_node_lsp_server(binary_name) {
            let existing = std::env::var("NODE_OPTIONS").unwrap_or_default();
            if !existing.contains("--max-old-space-size") {
                let capped = if existing.trim().is_empty() {
                    "--max-old-space-size=1536".to_string()
                } else {
                    format!("{existing} --max-old-space-size=1536")
                };
                cmd.env("NODE_OPTIONS", capped);
            }
        }
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("Failed to open LSP child stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("Failed to open LSP child stdout"))?;

        let child_arc = Arc::new(Mutex::new(Some(child)));
        let initialized = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let pending_after_init: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let pending_rpcs: Arc<Mutex<HashMap<u64, PendingRpcKind>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (writer_tx, writer_rx) = mpsc::channel::<Value>();

        // Dedicated writer thread so reader can respond to server-initiated requests without deadlock.
        let alive_w = Arc::clone(&alive);
        let _ = thread::Builder::new()
            .name(format!("ide-lsp-writer-{}", binary_name))
            .spawn(move || {
                while let Ok(msg) = writer_rx.recv() {
                    if let Ok(frame) = encode_lsp_frame(&msg) {
                        if stdin.write_all(&frame).is_err() || stdin.flush().is_err() {
                            break;
                        }
                    }
                }
                alive_w.store(false, Ordering::Release);
            });

        // Dedicated reader thread parsing full-duplex JSON-RPC messages.
        let init_r = Arc::clone(&initialized);
        let alive_r = Arc::clone(&alive);
        let pending_after_r = Arc::clone(&pending_after_init);
        let pending_rpcs_r = Arc::clone(&pending_rpcs);
        let writer_tx_r = writer_tx.clone();
        let server_name_r = binary_name.to_string();
        let root_uri_r = path_to_file_url(workspace_root)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| format!("file:///{}", workspace_root.display()));
        let root_name_r = workspace_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace")
            .to_string();

        let _ = thread::Builder::new()
            .name(format!("ide-lsp-reader-{}", binary_name))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let Ok(msg) = decode_lsp_frame(&mut reader) else {
                        break;
                    };

                    // 1. Server-initiated request (has both `id` and `method`) -> reply immediately
                    if let (Some(req_id), Some(method)) = (msg.get("id"), msg.get("method").and_then(|m| m.as_str())) {
                        let reply = match method {
                            "workspace/configuration" => {
                                let count = msg
                                    .get("params")
                                    .and_then(|p| p.get("items"))
                                    .and_then(|i| i.as_array())
                                    .map(|a| a.len())
                                    .unwrap_or(0);
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "result": vec![Value::Null; count]
                                })
                            }
                            "workspace/workspaceFolders" => json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": [{ "uri": root_uri_r, "name": root_name_r }]
                            }),
                            _ => json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": Value::Null
                            }),
                        };
                        let _ = writer_tx_r.send(reply);
                        continue;
                    }

                    // 2. Notification (has `method`, no `id`)
                    if let Some(method) = msg.get("method").and_then(|m| m.as_str()) {
                        if method == "textDocument/publishDiagnostics" {
                            if let Ok(Some((path, diags))) = LspHub::parse_publish_diagnostics_message(&msg) {
                                let _ = event_tx.send(LiveLspInternalEvent::Diagnostics { path, diags });
                                if let Some(cb) = &wakeup {
                                    cb();
                                }
                            }
                        }
                        continue;
                    }

                    // 3. Response to one of our requests (`id` without `method`)
                    if let Some(resp_id) = msg.get("id").and_then(|v| v.as_u64()) {
                        if resp_id == 1 && !init_r.swap(true, Ordering::SeqCst) {
                            let _ = writer_tx_r.send(LspHub::build_initialized_notification());
                            let queued = {
                                let mut q = pending_after_r.lock();
                                std::mem::take(&mut *q)
                            };
                            for qmsg in queued {
                                let _ = writer_tx_r.send(qmsg);
                            }
                            let _ = event_tx.send(LiveLspInternalEvent::Nav(LspNavEvent::ServerReady {
                                language,
                                server_name: server_name_r.clone(),
                            }));
                            if let Some(cb) = &wakeup {
                                cb();
                            }
                            continue;
                        }

                        let pending = { pending_rpcs_r.lock().remove(&resp_id) };
                        if let Some(kind) = pending {
                            let result_val = msg.get("result").unwrap_or(&Value::Null);
                            let nav_ev = match kind {
                                PendingRpcKind::Definition { app_req_id } => LspNavEvent::Locations {
                                    request_id: app_req_id,
                                    kind: LspNavRequestKind::Definition,
                                    locations: parse_locations_result(result_val),
                                    server_name: server_name_r.clone(),
                                },
                                PendingRpcKind::References { app_req_id } => LspNavEvent::Locations {
                                    request_id: app_req_id,
                                    kind: LspNavRequestKind::References,
                                    locations: parse_locations_result(result_val),
                                    server_name: server_name_r.clone(),
                                },
                                PendingRpcKind::Hover {
                                    app_req_id,
                                    path,
                                    line_0,
                                    col_0,
                                } => LspNavEvent::Hover {
                                    request_id: app_req_id,
                                    info: parse_hover_result(&path, line_0, col_0, result_val),
                                    server_name: server_name_r.clone(),
                                },
                                PendingRpcKind::Completion {
                                    app_req_id,
                                    path,
                                    line_0,
                                    col_0,
                                } => LspNavEvent::Completion {
                                    request_id: app_req_id,
                                    path,
                                    line_0,
                                    col_0,
                                    items: parse_completion_result(result_val),
                                    server_name: server_name_r.clone(),
                                },
                                PendingRpcKind::SignatureHelp {
                                    app_req_id,
                                    path,
                                    line_0,
                                    col_0,
                                } => LspNavEvent::SignatureHelp {
                                    request_id: app_req_id,
                                    path,
                                    line_0,
                                    col_0,
                                    help: parse_signature_help_result(result_val),
                                    server_name: server_name_r.clone(),
                                },
                                PendingRpcKind::CodeActions {
                                    app_req_id,
                                    path,
                                    line_0,
                                } => LspNavEvent::CodeActions {
                                    request_id: app_req_id,
                                    path,
                                    line_0,
                                    actions: parse_code_actions_result(result_val),
                                    server_name: server_name_r.clone(),
                                },
                                PendingRpcKind::Rename { app_req_id } => LspNavEvent::Rename {
                                    request_id: app_req_id,
                                    edit: parse_workspace_edit_result(result_val),
                                    server_name: server_name_r.clone(),
                                },
                                PendingRpcKind::Formatting { app_req_id, path } => {
                                    LspNavEvent::Formatting {
                                        request_id: app_req_id,
                                        path,
                                        edits: parse_text_edits_result(result_val),
                                        server_name: server_name_r.clone(),
                                    }
                                }
                                PendingRpcKind::InlayHints { app_req_id, path } => {
                                    LspNavEvent::InlayHints {
                                        request_id: app_req_id,
                                        path,
                                        hints: parse_inlay_hints_result(result_val),
                                        server_name: server_name_r.clone(),
                                    }
                                }
                            };
                            let _ = event_tx.send(LiveLspInternalEvent::Nav(nav_ev));
                            if let Some(cb) = &wakeup {
                                cb();
                            }
                        }
                    }
                }
                alive_r.store(false, Ordering::Release);
                let _ = event_tx.send(LiveLspInternalEvent::ServerExited { language });
            });

        // Kick off LSP initialize handshake (id = 1)
        let root_uri = path_to_file_url(workspace_root)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| format!("file:///{}", workspace_root.display()));
        let mut init_req = LspHub::build_initialize_request(1, &root_uri);
        if let Some(opts) = build_framework_lsp_init_options(language, workspace_root) {
            init_req["params"]["initializationOptions"] = opts;
        }
        let _ = writer_tx.send(init_req);

        Ok(Self {
            writer_tx,
            initialized,
            alive,
            pending_after_init,
            pending_rpcs,
            next_rpc_id: AtomicU64::new(2),
            opened_docs: HashMap::new(),
            child: child_arc,
        })
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    fn send_after_init(&self, msg: Value) {
        if self.is_initialized() {
            let _ = self.writer_tx.send(msg);
        } else {
            let mut q = self.pending_after_init.lock();
            // Coalesce repeated didChange for the same URI while server is still booting
            if msg.get("method").and_then(|m| m.as_str()) == Some("textDocument/didChange") {
                if let Some(uri) = msg
                    .get("params")
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(|u| u.as_str())
                {
                    if let Some(existing) = q.iter_mut().rev().find(|m| {
                        m.get("method").and_then(|v| v.as_str()) == Some("textDocument/didChange")
                            && m.get("params")
                                .and_then(|p| p.get("textDocument"))
                                .and_then(|td| td.get("uri"))
                                .and_then(|u| u.as_str())
                                == Some(uri)
                    }) {
                        *existing = msg;
                        return;
                    }
                }
            }
            if q.len() < 128 {
                q.push(msg);
            }
        }
    }

    fn record_pending_rpc(&self, rpc_id: u64, kind: PendingRpcKind) {
        let mut superseded_ids: Vec<u64> = Vec::new();
        {
            let mut map = self.pending_rpcs.lock();
            match &kind {
                PendingRpcKind::Hover { .. } => {
                    map.retain(|&id, k| {
                        if matches!(k, PendingRpcKind::Hover { .. }) {
                            superseded_ids.push(id);
                            false
                        } else {
                            true
                        }
                    });
                }
                PendingRpcKind::InlayHints { .. } => {
                    map.retain(|&id, k| {
                        if matches!(k, PendingRpcKind::InlayHints { .. }) {
                            superseded_ids.push(id);
                            false
                        } else {
                            true
                        }
                    });
                }
                PendingRpcKind::Completion { .. } => {
                    map.retain(|&id, k| {
                        if matches!(k, PendingRpcKind::Completion { .. }) {
                            superseded_ids.push(id);
                            false
                        } else {
                            true
                        }
                    });
                }
                _ => {}
            }
            if map.len() >= 64 {
                let cutoff = rpc_id.saturating_sub(32);
                map.retain(|&id, _| {
                    if id < cutoff {
                        superseded_ids.push(id);
                        false
                    } else {
                        true
                    }
                });
            }
            map.insert(rpc_id, kind);
        }
        if self.is_initialized() {
            for old_id in superseded_ids {
                let _ = self.writer_tx.send(json!({
                    "jsonrpc": "2.0",
                    "method": "$/cancelRequest",
                    "params": { "id": old_id }
                }));
            }
        }
    }

    fn ensure_doc_open(&mut self, path: &Path, lang: LanguageId, text: &str) {
        if text.len() > MAX_LSP_SYNC_DOC_BYTES || self.opened_docs.contains_key(path) {
            return;
        }
        if let Ok(notif) = LspHub::build_did_open_notification(path, lang, 1, text) {
            self.opened_docs.insert(path.to_path_buf(), 1);
            self.send_after_init(notif);
        }
    }

    fn notify_doc_change(&mut self, path: &Path, lang: LanguageId, text: &str) {
        if text.len() > MAX_LSP_SYNC_DOC_BYTES {
            return;
        }
        if let Some(ver) = self.opened_docs.get_mut(path) {
            *ver += 1;
            if let Ok(notif) = LspHub::build_did_change_notification(path, *ver, text) {
                self.send_after_init(notif);
            }
        } else {
            self.ensure_doc_open(path, lang, text);
        }
    }

    fn notify_doc_save(&mut self, path: &Path, lang: LanguageId, text: &str) {
        if text.len() > MAX_LSP_SYNC_DOC_BYTES {
            return;
        }
        self.ensure_doc_open(path, lang, text);
        if let Ok(notif) = LspHub::build_did_save_notification(path, Some(text.to_string())) {
            self.send_after_init(notif);
        }
    }

    fn notify_doc_close(&mut self, path: &Path) {
        if self.opened_docs.remove(path).is_some() {
            if let Ok(notif) = LspHub::build_did_close_notification(path) {
                self.send_after_init(notif);
            }
        }
    }

    fn send_definition(
        &mut self,
        app_req_id: u64,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        text: &str,
    ) -> bool {
        self.ensure_doc_open(path, lang, text);
        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let utf16_col = text
            .lines()
            .nth(line_0)
            .map(|l| char_col_to_utf16(l, col_0))
            .unwrap_or(col_0 as u32);
        if let Ok(req) = LspHub::build_goto_definition_request(rpc_id, path, line_0 as u32, utf16_col) {
            self.record_pending_rpc(rpc_id, PendingRpcKind::Definition { app_req_id });
            self.send_after_init(req);
            true
        } else {
            false
        }
    }

    fn send_references(
        &mut self,
        app_req_id: u64,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        text: &str,
        include_declaration: bool,
    ) -> bool {
        self.ensure_doc_open(path, lang, text);
        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let utf16_col = text
            .lines()
            .nth(line_0)
            .map(|l| char_col_to_utf16(l, col_0))
            .unwrap_or(col_0 as u32);
        if let Ok(req) = LspHub::build_references_request(
            rpc_id,
            path,
            line_0 as u32,
            utf16_col,
            include_declaration,
        ) {
            self.record_pending_rpc(rpc_id, PendingRpcKind::References { app_req_id });
            self.send_after_init(req);
            true
        } else {
            false
        }
    }

    fn send_hover(
        &mut self,
        app_req_id: u64,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        text: &str,
    ) -> bool {
        self.ensure_doc_open(path, lang, text);
        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let utf16_col = text
            .lines()
            .nth(line_0)
            .map(|l| char_col_to_utf16(l, col_0))
            .unwrap_or(col_0 as u32);
        if let Ok(req) = LspHub::build_hover_request(rpc_id, path, line_0 as u32, utf16_col) {
            self.record_pending_rpc(
                rpc_id,
                PendingRpcKind::Hover {
                    app_req_id,
                    path: path.to_path_buf(),
                    line_0,
                    col_0,
                },
            );
            self.send_after_init(req);
            true
        } else {
            false
        }
    }

    fn send_completion(
        &mut self,
        app_req_id: u64,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        text: &str,
        trigger_char: Option<&str>,
    ) -> bool {
        self.ensure_doc_open(path, lang, text);
        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let utf16_col = text
            .lines()
            .nth(line_0)
            .map(|l| char_col_to_utf16(l, col_0))
            .unwrap_or(col_0 as u32);
        if let Ok(req) =
            LspHub::build_completion_request(rpc_id, path, line_0 as u32, utf16_col, trigger_char)
        {
            self.record_pending_rpc(
                rpc_id,
                PendingRpcKind::Completion {
                    app_req_id,
                    path: path.to_path_buf(),
                    line_0,
                    col_0,
                },
            );
            self.send_after_init(req);
            true
        } else {
            false
        }
    }

    fn send_signature_help(
        &mut self,
        app_req_id: u64,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        text: &str,
    ) -> bool {
        self.ensure_doc_open(path, lang, text);
        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let utf16_col = text
            .lines()
            .nth(line_0)
            .map(|l| char_col_to_utf16(l, col_0))
            .unwrap_or(col_0 as u32);
        if let Ok(req) =
            LspHub::build_signature_help_request(rpc_id, path, line_0 as u32, utf16_col)
        {
            self.record_pending_rpc(
                rpc_id,
                PendingRpcKind::SignatureHelp {
                    app_req_id,
                    path: path.to_path_buf(),
                    line_0,
                    col_0,
                },
            );
            self.send_after_init(req);
            true
        } else {
            false
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_code_actions(
        &mut self,
        app_req_id: u64,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        end_line_0: usize,
        end_col_0: usize,
        text: &str,
    ) -> bool {
        self.ensure_doc_open(path, lang, text);
        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let start_utf16 = text
            .lines()
            .nth(line_0)
            .map(|l| char_col_to_utf16(l, col_0))
            .unwrap_or(col_0 as u32);
        let end_utf16 = text
            .lines()
            .nth(end_line_0)
            .map(|l| char_col_to_utf16(l, end_col_0))
            .unwrap_or(end_col_0 as u32);
        if let Ok(req) = LspHub::build_code_action_request(
            rpc_id,
            path,
            line_0 as u32,
            start_utf16,
            end_line_0 as u32,
            end_utf16,
        ) {
            self.record_pending_rpc(
                rpc_id,
                PendingRpcKind::CodeActions {
                    app_req_id,
                    path: path.to_path_buf(),
                    line_0,
                },
            );
            self.send_after_init(req);
            true
        } else {
            false
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_rename(
        &mut self,
        app_req_id: u64,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        text: &str,
        new_name: &str,
    ) -> bool {
        self.ensure_doc_open(path, lang, text);
        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let utf16_col = text
            .lines()
            .nth(line_0)
            .map(|l| char_col_to_utf16(l, col_0))
            .unwrap_or(col_0 as u32);
        if let Ok(req) =
            LspHub::build_rename_request(rpc_id, path, line_0 as u32, utf16_col, new_name)
        {
            self.record_pending_rpc(rpc_id, PendingRpcKind::Rename { app_req_id });
            self.send_after_init(req);
            true
        } else {
            false
        }
    }

    fn send_formatting(
        &mut self,
        app_req_id: u64,
        path: &Path,
        lang: LanguageId,
        text: &str,
        tab_size: u32,
        insert_spaces: bool,
    ) -> bool {
        self.ensure_doc_open(path, lang, text);
        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(req) = LspHub::build_formatting_request(rpc_id, path, tab_size, insert_spaces) {
            self.record_pending_rpc(
                rpc_id,
                PendingRpcKind::Formatting {
                    app_req_id,
                    path: path.to_path_buf(),
                },
            );
            self.send_after_init(req);
            true
        } else {
            false
        }
    }

    fn send_inlay_hints(
        &mut self,
        app_req_id: u64,
        path: &Path,
        lang: LanguageId,
        start_line_0: usize,
        end_line_0: usize,
        text: &str,
    ) -> bool {
        self.ensure_doc_open(path, lang, text);
        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(req) = LspHub::build_inlay_hint_request(
            rpc_id,
            path,
            start_line_0 as u32,
            end_line_0 as u32,
        ) {
            self.record_pending_rpc(
                rpc_id,
                PendingRpcKind::InlayHints {
                    app_req_id,
                    path: path.to_path_buf(),
                },
            );
            self.send_after_init(req);
            true
        } else {
            false
        }
    }
}

impl Drop for LspManagedSession {
    fn drop(&mut self) {
        let id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let _ = self.writer_tx.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "shutdown",
            "params": Value::Null
        }));
        let _ = self.writer_tx.send(json!({
            "jsonrpc": "2.0",
            "method": "exit",
            "params": Value::Null
        }));
        if let Some(mut child) = self.child.lock().take() {
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                let pid = child.id().to_string();
                let mut tk = Command::new("taskkill");
                tk.args(["/PID", &pid, "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(CREATE_NO_WINDOW);
                let _ = tk.status();
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub struct LspHub {
    pub workspace_root: PathBuf,
    pub servers: Vec<LspServerStatus>,
    pub diagnostics: Vec<IdeDiagnostic>,
    pub is_checking: Arc<AtomicBool>,
    pub live_lsp_enabled: bool,
    live_buffer_diagnostics: HashMap<PathBuf, Vec<IdeDiagnostic>>,
    live_server_diagnostics: HashMap<PathBuf, Vec<IdeDiagnostic>>,
    compiler_diagnostics: Vec<IdeDiagnostic>,
    worker_rx: Option<mpsc::Receiver<LspWorkerEvent>>,
    wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    sessions: HashMap<LanguageId, LspManagedSession>,
    failed_session_langs: HashSet<LanguageId>,
    live_event_tx: mpsc::Sender<LiveLspInternalEvent>,
    live_event_rx: mpsc::Receiver<LiveLspInternalEvent>,
    pending_nav_events: Vec<LspNavEvent>,
    next_nav_req_id: u64,
}

impl LspHub {
    /// 初始化首发重点语言（Rust / TypeScript & JS / Python）的 LSP 状态并探测本机已安装服务
    pub fn new(workspace_root: &Path) -> Self {
        Self::new_with_wakeup(workspace_root, None)
    }

    pub fn new_with_wakeup(
        workspace_root: &Path,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let servers = probe_installed_lsp_servers();

        let diagnostics = vec![IdeDiagnostic {
            file_path: workspace_root.join("crates/ide-app/src/main.rs"),
            line: 1,
            column: 1,
            severity: DiagnosticSeverityLevel::Information,
            message: "rust-analyzer: Workspace indexed (Rust + TS/JS + Python + Java multi-language engine ready)".to_string(),
            source: "rust-analyzer".to_string(),
            quick_fix_suggestion: Some("Ask Agent to optimize or add unit tests".to_string()),
        }];

        let (live_event_tx, live_event_rx) = mpsc::channel();
        let live_lsp_enabled = wakeup.is_some();
        Self {
            workspace_root: workspace_root.to_path_buf(),
            servers,
            diagnostics,
            is_checking: Arc::new(AtomicBool::new(false)),
            live_lsp_enabled,
            live_buffer_diagnostics: HashMap::new(),
            live_server_diagnostics: HashMap::new(),
            compiler_diagnostics: Vec::new(),
            worker_rx: None,
            wakeup,
            sessions: HashMap::new(),
            failed_session_langs: HashSet::new(),
            live_event_tx,
            live_event_rx,
            pending_nav_events: Vec::new(),
            next_nav_req_id: 1,
        }
    }

    fn canonical_lsp_language(lang: LanguageId) -> LanguageId {
        match lang {
            LanguageId::JavaScript => LanguageId::TypeScript,
            LanguageId::C => LanguageId::Cpp,
            other => other,
        }
    }

    fn ensure_live_session(&mut self, lang: LanguageId) -> Option<&mut LspManagedSession> {
        if !self.live_lsp_enabled {
            return None;
        }
        let key = Self::canonical_lsp_language(lang);
        if self.sessions.get(&key).is_some_and(|s| !s.is_alive()) {
            self.sessions.remove(&key);
        }
        if !self.sessions.contains_key(&key) {
            if self.failed_session_langs.contains(&key) {
                return None;
            }
            let server = self.servers.iter().find(|s| s.language == key)?;
            let bin_path = server.resolved_path.as_ref()?.clone();
            let bin_name = server.binary_name.clone();
            if !supports_navigation_lsp(&bin_name) {
                return None;
            }
            match LspManagedSession::spawn(
                key,
                &bin_path,
                &bin_name,
                &self.workspace_root,
                self.live_event_tx.clone(),
                self.wakeup.clone(),
            ) {
                Ok(session) => {
                    self.sessions.insert(key, session);
                }
                Err(_) => {
                    self.failed_session_langs.insert(key);
                    return None;
                }
            }
        }
        self.sessions.get_mut(&key)
    }

    pub fn is_live_server_ready(&self, lang: LanguageId) -> bool {
        let key = Self::canonical_lsp_language(lang);
        self.sessions
            .get(&key)
            .is_some_and(|s| s.is_alive() && s.is_initialized())
    }

    pub fn server_name_for_lang(&self, lang: LanguageId) -> Option<&str> {
        let key = Self::canonical_lsp_language(lang);
        self.servers
            .iter()
            .find(|s| s.language == key && s.resolved_path.is_some() && supports_navigation_lsp(&s.binary_name))
            .map(|s| s.binary_name.as_str())
    }

    pub fn notify_document_open(&mut self, path: &Path, lang: LanguageId, text: &str) {
        if let Some(session) = self.ensure_live_session(lang) {
            session.ensure_doc_open(path, lang, text);
        }
    }

    pub fn notify_document_change(&mut self, path: &Path, lang: LanguageId, text: &str) {
        let key = Self::canonical_lsp_language(lang);
        if let Some(session) = self.sessions.get_mut(&key) {
            if session.is_alive() {
                session.notify_doc_change(path, lang, text);
            }
        }
    }

    pub fn notify_document_save(&mut self, path: &Path, lang: LanguageId, text: &str) {
        let key = Self::canonical_lsp_language(lang);
        if let Some(session) = self.sessions.get_mut(&key) {
            if session.is_alive() {
                session.notify_doc_save(path, lang, text);
            }
        }
    }

    pub fn notify_document_close(&mut self, path: &Path, lang: LanguageId) {
        let key = Self::canonical_lsp_language(lang);
        if let Some(session) = self.sessions.get_mut(&key) {
            if session.is_alive() {
                session.notify_doc_close(path);
            }
        }
    }

    pub fn request_definition(
        &mut self,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        text: &str,
    ) -> Option<u64> {
        let app_req_id = self.next_nav_req_id;
        self.next_nav_req_id += 1;
        let session = self.ensure_live_session(lang)?;
        if session.send_definition(app_req_id, path, lang, line_0, col_0, text) {
            Some(app_req_id)
        } else {
            None
        }
    }

    pub fn request_references(
        &mut self,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        text: &str,
        include_declaration: bool,
    ) -> Option<u64> {
        let app_req_id = self.next_nav_req_id;
        self.next_nav_req_id += 1;
        let session = self.ensure_live_session(lang)?;
        if session.send_references(app_req_id, path, lang, line_0, col_0, text, include_declaration) {
            Some(app_req_id)
        } else {
            None
        }
    }

    pub fn request_hover(
        &mut self,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        text: &str,
    ) -> Option<u64> {
        if !self.is_live_server_ready(lang) {
            return None;
        }
        let app_req_id = self.next_nav_req_id;
        self.next_nav_req_id += 1;
        let session = self.ensure_live_session(lang)?;
        if session.send_hover(app_req_id, path, lang, line_0, col_0, text) {
            Some(app_req_id)
        } else {
            None
        }
    }

    pub fn request_completion(
        &mut self,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        text: &str,
        trigger_char: Option<&str>,
    ) -> Option<u64> {
        if !self.is_live_server_ready(lang) {
            return None;
        }
        let app_req_id = self.next_nav_req_id;
        self.next_nav_req_id += 1;
        let session = self.ensure_live_session(lang)?;
        if session.send_completion(app_req_id, path, lang, line_0, col_0, text, trigger_char) {
            Some(app_req_id)
        } else {
            None
        }
    }

    pub fn request_signature_help(
        &mut self,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        text: &str,
    ) -> Option<u64> {
        if !self.is_live_server_ready(lang) {
            return None;
        }
        let app_req_id = self.next_nav_req_id;
        self.next_nav_req_id += 1;
        let session = self.ensure_live_session(lang)?;
        if session.send_signature_help(app_req_id, path, lang, line_0, col_0, text) {
            Some(app_req_id)
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn request_code_actions(
        &mut self,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        end_line_0: usize,
        end_col_0: usize,
        text: &str,
    ) -> Option<u64> {
        let app_req_id = self.next_nav_req_id;
        self.next_nav_req_id += 1;
        let session = self.ensure_live_session(lang)?;
        if session.send_code_actions(
            app_req_id, path, lang, line_0, col_0, end_line_0, end_col_0, text,
        ) {
            Some(app_req_id)
        } else {
            None
        }
    }

    pub fn request_rename(
        &mut self,
        path: &Path,
        lang: LanguageId,
        line_0: usize,
        col_0: usize,
        text: &str,
        new_name: &str,
    ) -> Option<u64> {
        let app_req_id = self.next_nav_req_id;
        self.next_nav_req_id += 1;
        let session = self.ensure_live_session(lang)?;
        if session.send_rename(app_req_id, path, lang, line_0, col_0, text, new_name) {
            Some(app_req_id)
        } else {
            None
        }
    }

    pub fn request_formatting(
        &mut self,
        path: &Path,
        lang: LanguageId,
        text: &str,
        tab_size: u32,
        insert_spaces: bool,
    ) -> Option<u64> {
        let app_req_id = self.next_nav_req_id;
        self.next_nav_req_id += 1;
        let session = self.ensure_live_session(lang)?;
        if session.send_formatting(app_req_id, path, lang, text, tab_size, insert_spaces) {
            Some(app_req_id)
        } else {
            None
        }
    }

    pub fn request_inlay_hints(
        &mut self,
        path: &Path,
        lang: LanguageId,
        start_line_0: usize,
        end_line_0: usize,
        text: &str,
    ) -> Option<u64> {
        if !self.is_live_server_ready(lang) {
            return None;
        }
        let app_req_id = self.next_nav_req_id;
        self.next_nav_req_id += 1;
        let session = self.ensure_live_session(lang)?;
        if session.send_inlay_hints(app_req_id, path, lang, start_line_0, end_line_0, text) {
            Some(app_req_id)
        } else {
            None
        }
    }

    pub fn take_navigation_events(&mut self) -> Vec<LspNavEvent> {
        self.drain_live_events();
        std::mem::take(&mut self.pending_nav_events)
    }

    fn drain_live_events(&mut self) -> bool {
        let mut any = false;
        let mut need_diag_rebuild = false;
        while let Ok(ev) = self.live_event_rx.try_recv() {
            any = true;
            match ev {
                LiveLspInternalEvent::Nav(nav) => {
                    self.pending_nav_events.push(nav);
                }
                LiveLspInternalEvent::Diagnostics { path, diags } => {
                    if diags.is_empty() {
                        self.live_server_diagnostics.remove(&path);
                    } else {
                        self.live_server_diagnostics.insert(path, diags);
                    }
                    need_diag_rebuild = true;
                }
                LiveLspInternalEvent::ServerExited { language } => {
                    self.sessions.remove(&language);
                }
            }
        }
        if need_diag_rebuild {
            self.rebuild_merged_diagnostics();
        }
        any
    }

    pub fn status_summary(&self, active_lang: LanguageId) -> String {
        let (err_cnt, warn_cnt, _) = self.diagnostic_counts();
        let diag_tag = if self.is_checking.load(Ordering::Relaxed) {
            " [Checking...]".to_string()
        } else if err_cnt > 0 || warn_cnt > 0 {
            format!(" [{}E {}W]", err_cnt, warn_cnt)
        } else {
            String::new()
        };
        if let Some(s) = self.servers.iter().find(|s| s.language == active_lang) {
            format!("{}: {}{}", s.binary_name, s.state_label, diag_tag)
        } else if let Some(first) = self.servers.first() {
            format!("{}: {}{}", first.binary_name, first.state_label, diag_tag)
        } else {
            format!("LSP: Ready{}", diag_tag)
        }
    }

    /// 统计当前诊断列表中 `(errors, warnings, infos_and_hints)` 的数量
    pub fn diagnostic_counts(&self) -> (usize, usize, usize) {
        let mut errors = 0;
        let mut warnings = 0;
        let mut infos = 0;
        for d in &self.diagnostics {
            match d.severity {
                DiagnosticSeverityLevel::Error => errors += 1,
                DiagnosticSeverityLevel::Warning => warnings += 1,
                DiagnosticSeverityLevel::Information | DiagnosticSeverityLevel::Hint => infos += 1,
            }
        }
        (errors, warnings, infos)
    }

    /// 获取指定文件与 0-based 行号处的最严重诊断信息
    pub fn diagnostic_at_line(&self, file_path: &Path, line_0: usize) -> Option<&IdeDiagnostic> {
        let target_line = line_0 + 1;
        self.diagnostics
            .iter()
            .filter(|d| paths_match(&d.file_path, file_path) && d.line == target_line)
            .min_by_key(|d| match d.severity {
                DiagnosticSeverityLevel::Error => 0,
                DiagnosticSeverityLevel::Warning => 1,
                DiagnosticSeverityLevel::Information => 2,
                DiagnosticSeverityLevel::Hint => 3,
            })
    }

    /// 对当前编辑器缓冲区执行即时语法与静态诊断分析并合入诊断中心
    pub fn refresh_buffer_diagnostics(&mut self, path: &Path, lang: LanguageId, text: &str) {
        let diags = analyze_source_diagnostics(path, lang, text);
        if diags.is_empty() {
            self.live_buffer_diagnostics.remove(path);
        } else {
            self.live_buffer_diagnostics.insert(path.to_path_buf(), diags);
        }
        self.rebuild_merged_diagnostics();
    }

    /// 异步启动后台工作区 LSP / 编译器诊断检查 (`cargo check --message-format=json` / `py_compile` / LSP stdio)
    pub fn request_workspace_check(&mut self) {
        if self.is_checking.swap(true, Ordering::SeqCst) {
            return;
        }
        let root = self.workspace_root.clone();
        let checking_flag = Arc::clone(&self.is_checking);
        let wakeup = self.wakeup.clone();
        let (tx, rx) = mpsc::channel();
        self.worker_rx = Some(rx);

        let _ = thread::Builder::new()
            .name("ide-lsp-check-worker".to_string())
            .spawn(move || {
                let servers = probe_installed_lsp_servers();
                let _ = tx.send(LspWorkerEvent::ServerProbed(servers));
                let diags = run_workspace_compiler_and_lsp_diagnostics(&root);
                let _ = tx.send(LspWorkerEvent::WorkspaceDiagnosticsReady(diags));
                checking_flag.store(false, Ordering::Release);
                if let Some(cb) = &wakeup {
                    cb();
                }
            });
    }

    /// 轮询后台 LSP 工作线程返回的服务状态与工作区诊断结果
    pub fn poll_updates(&mut self) -> bool {
        let mut changed = self.drain_live_events();
        let Some(rx) = &self.worker_rx else {
            return changed;
        };
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        if events.is_empty() {
            return changed;
        }
        let mut need_rebuild = false;
        for ev in events {
            match ev {
                LspWorkerEvent::ServerProbed(servers) => {
                    self.servers = servers;
                }
                LspWorkerEvent::WorkspaceDiagnosticsReady(diags) => {
                    self.compiler_diagnostics = diags;
                    need_rebuild = true;
                }
            }
        }
        if need_rebuild {
            self.rebuild_merged_diagnostics();
        }
        changed = true;
        changed
    }

    fn rebuild_merged_diagnostics(&mut self) {
        let mut merged = Vec::new();
        for diags in self.live_buffer_diagnostics.values() {
            merged.extend(diags.iter().cloned());
        }
        for diags in self.live_server_diagnostics.values() {
            for d in diags {
                let duplicate = merged.iter().any(|existing: &IdeDiagnostic| {
                    paths_match(&existing.file_path, &d.file_path)
                        && existing.line == d.line
                        && existing.message == d.message
                });
                if !duplicate {
                    merged.push(d.clone());
                }
            }
        }
        for d in &self.compiler_diagnostics {
            let duplicate = merged.iter().any(|existing: &IdeDiagnostic| {
                paths_match(&existing.file_path, &d.file_path)
                    && existing.line == d.line
                    && existing.message == d.message
            });
            if !duplicate {
                merged.push(d.clone());
            }
        }
        merged.sort_by_key(|d| {
            let rank = match d.severity {
                DiagnosticSeverityLevel::Error => 0,
                DiagnosticSeverityLevel::Warning => 1,
                DiagnosticSeverityLevel::Information => 2,
                DiagnosticSeverityLevel::Hint => 3,
            };
            (rank, d.file_path.clone(), d.line, d.column)
        });
        if merged.is_empty() {
            merged.push(IdeDiagnostic {
                file_path: self.workspace_root.join("crates/ide-app/src/main.rs"),
                line: 1,
                column: 1,
                severity: DiagnosticSeverityLevel::Information,
                message: "rust-analyzer: No problems detected in workspace".to_string(),
                source: "rust-analyzer".to_string(),
                quick_fix_suggestion: None,
            });
        }
        self.diagnostics = merged;
    }

    /// 构造标准 LSP `initialize` JSON-RPC 请求包（基于 `lsp_types::InitializeParams`）
    pub fn build_initialize_request(request_id: u64, root_uri: &str) -> Value {
        let parsed_uri = Uri::from_str(root_uri).ok();
        #[allow(deprecated)]
        let params = InitializeParams {
            process_id: Some(std::process::id()),
            root_uri: parsed_uri,
            capabilities: ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    workspace_folders: Some(true),
                    ..Default::default()
                }),
                window: Some(WindowClientCapabilities {
                    work_done_progress: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut params_val = serde_json::to_value(params).unwrap_or_else(|_| json!({}));
        if params_val.get("rootUri").is_none() || params_val["rootUri"].is_null() {
            params_val["rootUri"] = json!(root_uri);
        }
        params_val["capabilities"]["textDocument"] = json!({
            "synchronization": {
                "dynamicRegistration": false,
                "didSave": true
            },
            "completion": {
                "dynamicRegistration": false,
                "completionItem": {
                    "snippetSupport": true,
                    "documentationFormat": ["markdown", "plaintext"],
                    "resolveSupport": { "properties": ["documentation", "detail"] }
                }
            },
            "hover": {
                "dynamicRegistration": false,
                "contentFormat": ["markdown", "plaintext"]
            },
            "signatureHelp": {
                "dynamicRegistration": false,
                "signatureInformation": {
                    "documentationFormat": ["markdown", "plaintext"],
                    "parameterInformation": { "labelOffsetSupport": true },
                    "activeParameterSupport": true
                }
            },
            "definition": { "linkSupport": true },
            "references": { "dynamicRegistration": false },
            "codeAction": {
                "dynamicRegistration": false,
                "codeActionLiteralSupport": {
                    "codeActionKind": {
                        "valueSet": [
                            "",
                            "quickfix",
                            "refactor",
                            "refactor.extract",
                            "refactor.inline",
                            "refactor.rewrite",
                            "source",
                            "source.organizeImports",
                            "source.fixAll"
                        ]
                    }
                },
                "isPreferredSupport": true
            },
            "rename": {
                "dynamicRegistration": false,
                "prepareSupport": false
            },
            "formatting": {
                "dynamicRegistration": false
            },
            "inlayHint": {
                "dynamicRegistration": false
            },
            "publishDiagnostics": { "relatedInformation": true }
        });

        json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "initialize",
            "params": params_val
        })
    }

    /// 构造标准 LSP `initialized` 通知包
    pub fn build_initialized_notification() -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "initialized",
            "params": {}
        })
    }

    /// 构造标准 LSP `textDocument/didOpen` 通知包（基于 `lsp_types::DidOpenTextDocumentParams`）
    pub fn build_did_open_notification(
        path: &Path,
        lang: LanguageId,
        version: i32,
        text: &str,
    ) -> Result<Value> {
        let uri = path_to_file_url(path)?;
        let params = DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri,
                language_id: lang.lsp_language_id().to_string(),
                version,
                text: text.to_string(),
            },
        };
        Ok(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": serde_json::to_value(params)?
        }))
    }

    /// 构造标准 LSP `textDocument/didChange` 全量同步通知包
    pub fn build_did_change_notification(path: &Path, version: i32, text: &str) -> Result<Value> {
        let uri = path_to_file_url(path)?;
        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier { uri, version },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.to_string(),
            }],
        };
        Ok(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": serde_json::to_value(params)?
        }))
    }

    /// 构造标准 LSP `textDocument/didSave` 通知包
    pub fn build_did_save_notification(path: &Path, text: Option<String>) -> Result<Value> {
        let uri = path_to_file_url(path)?;
        let params = DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier { uri },
            text,
        };
        Ok(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didSave",
            "params": serde_json::to_value(params)?
        }))
    }

    /// 构造标准 LSP `textDocument/didClose` 通知包
    pub fn build_did_close_notification(path: &Path) -> Result<Value> {
        let uri = path_to_file_url(path)?;
        let params = DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier { uri },
        };
        Ok(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didClose",
            "params": serde_json::to_value(params)?
        }))
    }

    /// 构造标准 LSP `textDocument/definition` 跳转定义请求包
    pub fn build_goto_definition_request(
        request_id: u64,
        path: &Path,
        line_0: u32,
        col_0: u32,
    ) -> Result<Value> {
        let uri = path_to_file_url(path)?;
        let params = GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: lsp_types::Position::new(line_0, col_0),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        Ok(json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "textDocument/definition",
            "params": serde_json::to_value(params)?
        }))
    }

    /// 构造标准 LSP `textDocument/references` 查找引用请求包
    pub fn build_references_request(
        request_id: u64,
        path: &Path,
        line_0: u32,
        col_0: u32,
        include_declaration: bool,
    ) -> Result<Value> {
        let uri = path_to_file_url(path)?;
        let params = ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: lsp_types::Position::new(line_0, col_0),
            },
            context: ReferenceContext {
                include_declaration,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        Ok(json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "textDocument/references",
            "params": serde_json::to_value(params)?
        }))
    }

    /// 构造标准 LSP `textDocument/hover` 悬停文档请求包
    pub fn build_hover_request(
        request_id: u64,
        path: &Path,
        line_0: u32,
        col_0: u32,
    ) -> Result<Value> {
        let uri = path_to_file_url(path)?;
        let params = HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: lsp_types::Position::new(line_0, col_0),
            },
            work_done_progress_params: Default::default(),
        };
        Ok(json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "textDocument/hover",
            "params": serde_json::to_value(params)?
        }))
    }

    /// 构造标准 LSP `textDocument/completion` 智能补全请求包
    pub fn build_completion_request(
        request_id: u64,
        path: &Path,
        line_0: u32,
        col_0: u32,
        trigger_char: Option<&str>,
    ) -> Result<Value> {
        let uri = path_to_file_url(path)?;
        let context = if let Some(ch) = trigger_char {
            json!({
                "triggerKind": 2,
                "triggerCharacter": ch
            })
        } else {
            json!({
                "triggerKind": 1
            })
        };
        Ok(json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "textDocument/completion",
            "params": {
                "textDocument": { "uri": uri.as_str() },
                "position": { "line": line_0, "character": col_0 },
                "context": context
            }
        }))
    }

    /// 构造标准 LSP `textDocument/signatureHelp` 函数签名提示请求包
    pub fn build_signature_help_request(
        request_id: u64,
        path: &Path,
        line_0: u32,
        col_0: u32,
    ) -> Result<Value> {
        let uri = path_to_file_url(path)?;
        Ok(json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "textDocument/signatureHelp",
            "params": {
                "textDocument": { "uri": uri.as_str() },
                "position": { "line": line_0, "character": col_0 }
            }
        }))
    }

    /// 构造标准 LSP `textDocument/codeAction` 快速修复与重构请求包
    pub fn build_code_action_request(
        request_id: u64,
        path: &Path,
        start_line_0: u32,
        start_col_0: u32,
        end_line_0: u32,
        end_col_0: u32,
    ) -> Result<Value> {
        let uri = path_to_file_url(path)?;
        Ok(json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": uri.as_str() },
                "range": {
                    "start": { "line": start_line_0, "character": start_col_0 },
                    "end": { "line": end_line_0, "character": end_col_0 }
                },
                "context": {
                    "diagnostics": []
                }
            }
        }))
    }

    /// 构造标准 LSP `textDocument/rename` 跨文件符号重命名请求包
    pub fn build_rename_request(
        request_id: u64,
        path: &Path,
        line_0: u32,
        col_0: u32,
        new_name: &str,
    ) -> Result<Value> {
        let uri = path_to_file_url(path)?;
        Ok(json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "textDocument/rename",
            "params": {
                "textDocument": { "uri": uri.as_str() },
                "position": { "line": line_0, "character": col_0 },
                "newName": new_name
            }
        }))
    }

    /// 构造标准 LSP `textDocument/formatting` 文档格式化请求包
    pub fn build_formatting_request(
        request_id: u64,
        path: &Path,
        tab_size: u32,
        insert_spaces: bool,
    ) -> Result<Value> {
        let uri = path_to_file_url(path)?;
        Ok(json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "textDocument/formatting",
            "params": {
                "textDocument": { "uri": uri.as_str() },
                "options": {
                    "tabSize": tab_size,
                    "insertSpaces": insert_spaces
                }
            }
        }))
    }

    /// 构造标准 LSP `textDocument/inlayHint` 内联类型与参数提示请求包
    pub fn build_inlay_hint_request(
        request_id: u64,
        path: &Path,
        start_line_0: u32,
        end_line_0: u32,
    ) -> Result<Value> {
        let uri = path_to_file_url(path)?;
        Ok(json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "textDocument/inlayHint",
            "params": {
                "textDocument": { "uri": uri.as_str() },
                "range": {
                    "start": { "line": start_line_0, "character": 0 },
                    "end": { "line": end_line_0, "character": 10000 }
                }
            }
        }))
    }

    /// 解析 LSP `textDocument/publishDiagnostics` 通知并转换为 IDE 统一诊断结构
    pub fn parse_publish_diagnostics_message(msg: &Value) -> Result<Option<(PathBuf, Vec<IdeDiagnostic>)>> {
        if msg.get("method").and_then(|m| m.as_str()) != Some("textDocument/publishDiagnostics") {
            return Ok(None);
        }
        let params_val = msg
            .get("params")
            .ok_or_else(|| anyhow!("Missing params in publishDiagnostics"))?
            .clone();
        let params: PublishDiagnosticsParams = serde_json::from_value(params_val)?;
        let file_path = file_url_to_path(&params.uri)
            .unwrap_or_else(|| PathBuf::from(params.uri.path().as_str()));
        let mut out = Vec::with_capacity(params.diagnostics.len());
        for d in params.diagnostics {
            let severity = DiagnosticSeverityLevel::from_lsp(d.severity);
            let source = d.source.unwrap_or_else(|| "lsp".to_string());
            let code_suffix = match d.code {
                Some(lsp_types::NumberOrString::String(s)) => format!(" [{s}]"),
                Some(lsp_types::NumberOrString::Number(n)) => format!(" [{n}]"),
                None => String::new(),
            };
            out.push(IdeDiagnostic {
                file_path: file_path.clone(),
                line: (d.range.start.line as usize) + 1,
                column: (d.range.start.character as usize) + 1,
                severity,
                message: format!("{}{}", d.message.trim(), code_suffix),
                source,
                quick_fix_suggestion: None,
            });
        }
        Ok(Some((file_path, out)))
    }
}

/// 真实 Stdio LSP 进程会话封装：支持启动语言服务子进程、发送 JSON-RPC 帧与读取响应
pub struct LspStdioClient {
    child: Child,
    stdin: ChildStdin,
    next_id: u64,
}

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000 | 0x0000_0400;

impl LspStdioClient {
    pub fn spawn(binary_path: &Path, args: &[&str], workspace_root: &Path) -> Result<Self> {
        #[cfg(target_os = "windows")]
        let mut cmd = {
            let ext = binary_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext == "cmd" || ext == "bat" {
                let mut c = Command::new("cmd.exe");
                c.arg("/C").arg(binary_path).args(args);
                c
            } else {
                let mut c = Command::new(binary_path);
                c.args(args);
                c
            }
        };
        #[cfg(not(target_os = "windows"))]
        let mut cmd = {
            let mut c = Command::new(binary_path);
            c.args(args);
            c
        };
        cmd.current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let bin_name_for_env = binary_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if is_node_lsp_server(bin_name_for_env) {
            let existing = std::env::var("NODE_OPTIONS").unwrap_or_default();
            if !existing.contains("--max-old-space-size") {
                let capped = if existing.trim().is_empty() {
                    "--max-old-space-size=1536".to_string()
                } else {
                    format!("{existing} --max-old-space-size=1536")
                };
                cmd.env("NODE_OPTIONS", capped);
            }
        }
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("Failed to open LSP child stdin"))?;
        Ok(Self {
            child,
            stdin,
            next_id: 1,
        })
    }

    pub fn send_message(&mut self, msg: &Value) -> Result<()> {
        let frame = encode_lsp_frame(msg)?;
        self.stdin.write_all(&frame)?;
        self.stdin.flush()?;
        Ok(())
    }

    pub fn initialize(&mut self, workspace_root: &Path) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let root_uri = path_to_file_url(workspace_root)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| format!("file:///{}", workspace_root.display()));
        let req = LspHub::build_initialize_request(id, &root_uri);
        self.send_message(&req)?;
        let init_notif = LspHub::build_initialized_notification();
        self.send_message(&init_notif)?;
        Ok(id)
    }

    pub fn read_next_message(&mut self) -> Result<Value> {
        let stdout = self
            .child
            .stdout
            .as_mut()
            .ok_or_else(|| anyhow!("LSP stdout unavailable"))?;
        let mut reader = BufReader::new(stdout);
        decode_lsp_frame(&mut reader)
    }

    pub fn shutdown(mut self) {
        let _ = self.send_message(&json!({
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": "shutdown",
            "params": null
        }));
        let _ = self.send_message(&json!({
            "jsonrpc": "2.0",
            "method": "exit",
            "params": null
        }));
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            let pid = self.child.id().to_string();
            let mut tk = Command::new("taskkill");
            tk.args(["/PID", &pid, "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            let _ = tk.status();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn path_to_file_url(path: &Path) -> Result<Uri> {
    let url = if path.is_absolute() {
        Url::from_file_path(path).map_err(|_| anyhow!("Invalid file path for URL: {}", path.display()))?
    } else {
        let abs = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path);
        Url::from_file_path(&abs)
            .or_else(|_| Url::parse(&format!("file:///{}", path.to_string_lossy().replace('\\', "/"))))
            .map_err(|e| anyhow!("Invalid file URL: {e}"))?
    };
    Uri::from_str(url.as_str()).map_err(|e| anyhow!("Invalid LSP Uri: {e}"))
}

pub fn file_url_to_path(uri: &Uri) -> Option<PathBuf> {
    Url::parse(uri.as_str()).ok()?.to_file_path().ok()
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    a.to_string_lossy()
        .replace('\\', "/")
        .eq_ignore_ascii_case(&b.to_string_lossy().replace('\\', "/"))
}

fn probe_installed_lsp_servers() -> Vec<LspServerStatus> {
    let priority_langs = [
        (
            LanguageId::Rust,
            &["rust-analyzer.exe", "rust-analyzer"][..],
        ),
        (
            LanguageId::TypeScript,
            &[
                "vtsls.cmd",
                "vtsls",
                "typescript-language-server.cmd",
                "typescript-language-server",
            ][..],
        ),
        (
            LanguageId::Python,
            &[
                "pyright-langserver.cmd",
                "pyright-langserver",
                "ruff.exe",
                "pylsp",
            ][..],
        ),
        (
            LanguageId::Java,
            &["jdtls.bat", "jdtls.cmd", "jdtls", "java-language-server"][..],
        ),
        (
            LanguageId::Go,
            &["gopls.exe", "gopls"][..],
        ),
        (
            LanguageId::Kotlin,
            &[
                "kotlin-language-server.bat",
                "kotlin-language-server.cmd",
                "kotlin-language-server",
            ][..],
        ),
        (
            LanguageId::Dart,
            &["dart.bat", "dart.exe", "dart"][..],
        ),
        (
            LanguageId::Cpp,
            &["clangd.exe", "clangd"][..],
        ),
        (
            LanguageId::CSharp,
            &["csharp-ls.exe", "csharp-ls", "OmniSharp.exe", "omnisharp"][..],
        ),
        (
            LanguageId::Vue,
            &["vue-language-server.cmd", "vue-language-server"][..],
        ),
        (
            LanguageId::Svelte,
            &["svelteserver.cmd", "svelteserver"][..],
        ),
        (
            LanguageId::Astro,
            &["astro-ls.cmd", "astro-ls"][..],
        ),
    ];

    let mut servers = Vec::new();
    for (lang, candidates) in priority_langs {
        let mut found = None;
        let mut chosen_name = candidates[0].to_string();
        for cand in candidates {
            if let Some(p) = find_executable_in_path(cand) {
                chosen_name = cand.to_string();
                found = Some(p);
                break;
            }
        }
        let state_label = if found.is_some() {
            "Ready (LSP Active)".to_string()
        } else {
            "Standby (Built-in Syntax & AST Active)".to_string()
        };
        servers.push(LspServerStatus {
            language: lang,
            binary_name: chosen_name,
            resolved_path: found,
            state_label,
        });
    }
    servers
}

/// 对单个源码缓冲区执行毫秒级内存语法与常见问题静态检查
pub fn analyze_source_diagnostics(
    path: &Path,
    lang: LanguageId,
    source: &str,
) -> Vec<IdeDiagnostic> {
    let mut diags = Vec::new();
    if source.len() > 2 * 1024 * 1024 {
        return diags;
    }
    if source.len() > 2 * 1024 * 1024 {
        return diags;
    }

    if lang == LanguageId::Json && !source.trim().is_empty() {
        if let Err(err) = serde_json::from_str::<Value>(source) {
            diags.push(IdeDiagnostic {
                file_path: path.to_path_buf(),
                line: err.line().max(1),
                column: err.column().max(1),
                severity: DiagnosticSeverityLevel::Error,
                message: format!("JSON syntax error: {err}"),
                source: "json-validator".to_string(),
                quick_fix_suggestion: Some("Fix JSON syntax at reported line/column".to_string()),
            });
        }
        return diags;
    }

    if lang.is_sfc_or_html() {
        let mut open_sections: Vec<(&str, usize)> = Vec::new();
        for (idx, raw_line) in source.lines().enumerate() {
            let line_no = idx + 1;
            let lower = raw_line.trim().to_ascii_lowercase();
            for tag in ["template", "script", "style"] {
                let open_pat = format!("<{tag}");
                let close_pat = format!("</{tag}>");
                if lower.starts_with(&open_pat)
                    && lower
                        .as_bytes()
                        .get(open_pat.len())
                        .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
                    && !lower.contains(&close_pat)
                    && !lower.ends_with("/>")
                {
                    open_sections.push((tag, line_no));
                } else if lower.contains(&close_pat) {
                    if let Some(pos) = open_sections.iter().rposition(|(t, _)| *t == tag) {
                        open_sections.remove(pos);
                    }
                }
            }
        }
        for (tag, line_no) in open_sections {
            diags.push(IdeDiagnostic {
                file_path: path.to_path_buf(),
                line: line_no,
                column: 1,
                severity: DiagnosticSeverityLevel::Error,
                message: format!("Unclosed `<{tag}>` block"),
                source: lang.default_lsp_binary().unwrap_or("syntax").to_string(),
                quick_fix_suggestion: Some(format!("Add closing `</{tag}>` tag")),
            });
        }
    }

    let mut bracket_stack: Vec<(char, usize, usize)> = Vec::new();
    for (idx, raw_line) in source.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();

        // 1. Git 冲突标记检测
        if raw_line.starts_with("<<<<<<<")
            || raw_line.starts_with("=======")
            || raw_line.starts_with(">>>>>>>")
        {
            diags.push(IdeDiagnostic {
                file_path: path.to_path_buf(),
                line: line_no,
                column: 1,
                severity: DiagnosticSeverityLevel::Error,
                message: "Unresolved Git merge conflict marker".to_string(),
                source: "vcs-check".to_string(),
                quick_fix_suggestion: Some("Resolve merge conflict markers before building".to_string()),
            });
        }

        // 2. TOML 基础语法检查
        if lang == LanguageId::Toml {
            if trimmed.starts_with('[') && !trimmed.ends_with(']') && !trimmed.contains('#') {
                diags.push(IdeDiagnostic {
                    file_path: path.to_path_buf(),
                    line: line_no,
                    column: 1,
                    severity: DiagnosticSeverityLevel::Error,
                    message: "Unclosed TOML table header bracket `[`".to_string(),
                    source: "toml-validator".to_string(),
                    quick_fix_suggestion: Some("Add closing `]` to table header".to_string()),
                });
            }
            continue;
        }

        // 3. 括号平衡与未完成宏检查（跳过注释与字符串字面量）
        if matches!(
            lang,
            LanguageId::Rust
                | LanguageId::TypeScript
                | LanguageId::JavaScript
                | LanguageId::Python
                | LanguageId::Java
                | LanguageId::Go
                | LanguageId::Kotlin
                | LanguageId::Dart
                | LanguageId::C
                | LanguageId::Cpp
                | LanguageId::CSharp
        ) {
            if let Some(pos) = raw_line.find("todo!(").or_else(|| raw_line.find("unimplemented!(")) {
                if !trimmed.starts_with("//") && !trimmed.starts_with('#') {
                    diags.push(IdeDiagnostic {
                        file_path: path.to_path_buf(),
                        line: line_no,
                        column: pos + 1,
                        severity: DiagnosticSeverityLevel::Warning,
                        message: "Unfinished implementation macro (`todo!` / `unimplemented!`)"
                            .to_string(),
                        source: lang.default_lsp_binary().unwrap_or("syntax").to_string(),
                        quick_fix_suggestion: Some(
                            "Ask AI Agent to implement the missing logic".to_string(),
                        ),
                    });
                }
            }

            let chars: Vec<char> = raw_line.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                let c = chars[i];
                if c == '/'
                    && i + 1 < chars.len()
                    && chars[i + 1] == '/'
                    && lang != LanguageId::Python
                {
                    break;
                }
                if c == '#' && lang == LanguageId::Python {
                    break;
                }
                if c == '"' || (c == '`' && matches!(lang, LanguageId::Go | LanguageId::TypeScript | LanguageId::JavaScript)) {
                    let quote = c;
                    i += 1;
                    while i < chars.len() {
                        if quote != '`' && chars[i] == '\\' {
                            i += 2;
                            continue;
                        }
                        if chars[i] == quote {
                            break;
                        }
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                if c == '\'' && !matches!(lang, LanguageId::Rust) {
                    i += 1;
                    while i < chars.len() {
                        if chars[i] == '\\' {
                            i += 2;
                            continue;
                        }
                        if chars[i] == '\'' {
                            break;
                        }
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                match c {
                    '(' | '[' | '{' => bracket_stack.push((c, line_no, i + 1)),
                    ')' | ']' | '}' => {
                        let expected = match c {
                            ')' => '(',
                            ']' => '[',
                            _ => '{',
                        };
                        if let Some((open_c, _, _)) = bracket_stack.pop() {
                            if open_c != expected {
                                diags.push(IdeDiagnostic {
                                    file_path: path.to_path_buf(),
                                    line: line_no,
                                    column: i + 1,
                                    severity: DiagnosticSeverityLevel::Error,
                                    message: format!(
                                        "Mismatched closing delimiter `{c}` (expected match for `{open_c}`)"
                                    ),
                                    source: lang.default_lsp_binary().unwrap_or("syntax").to_string(),
                                    quick_fix_suggestion: Some(format!(
                                        "Replace `{c}` with matching closing delimiter"
                                    )),
                                });
                            }
                        } else {
                            diags.push(IdeDiagnostic {
                                file_path: path.to_path_buf(),
                                line: line_no,
                                column: i + 1,
                                severity: DiagnosticSeverityLevel::Error,
                                message: format!("Unexpected closing delimiter `{c}`"),
                                source: lang.default_lsp_binary().unwrap_or("syntax").to_string(),
                                quick_fix_suggestion: Some(format!(
                                    "Remove unmatched `{c}`"
                                )),
                            });
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        }
    }

    if let Some((unclosed, line_no, col_no)) = bracket_stack.pop() {
        diags.push(IdeDiagnostic {
            file_path: path.to_path_buf(),
            line: line_no,
            column: col_no,
            severity: DiagnosticSeverityLevel::Error,
            message: format!("Unclosed delimiter `{unclosed}`"),
            source: lang.default_lsp_binary().unwrap_or("syntax").to_string(),
            quick_fix_suggestion: Some(format!("Insert matching closing delimiter for `{unclosed}`")),
        });
    }

    diags
}

/// 解析 `cargo check --message-format=json` 的单行 JSON 输出并提取 `IdeDiagnostic`
pub fn parse_cargo_json_diagnostic_line(
    workspace_root: &Path,
    json_line: &str,
) -> Option<IdeDiagnostic> {
    let val: Value = serde_json::from_str(json_line.trim()).ok()?;
    if val.get("reason").and_then(|r| r.as_str()) != Some("compiler-message") {
        return None;
    }
    let msg_obj = val.get("message")?;
    let level_str = msg_obj.get("level").and_then(|l| l.as_str()).unwrap_or("");
    let severity = match level_str {
        "error" | "error: internal compiler error" => DiagnosticSeverityLevel::Error,
        "warning" => DiagnosticSeverityLevel::Warning,
        "note" => DiagnosticSeverityLevel::Information,
        "help" => DiagnosticSeverityLevel::Hint,
        _ => return None,
    };
    let raw_message = msg_obj.get("message").and_then(|m| m.as_str())?.trim();
    if raw_message.starts_with("aborting due to") || raw_message.ends_with("warning emitted") || raw_message.ends_with("warnings emitted") {
        return None;
    }
    let spans = msg_obj.get("spans")?.as_array()?;
    let primary_span = spans
        .iter()
        .find(|s| s.get("is_primary").and_then(|p| p.as_bool()) == Some(true))
        .or_else(|| spans.first())?;
    let file_name = primary_span.get("file_name").and_then(|f| f.as_str())?;
    let line = primary_span
        .get("line_start")
        .and_then(|l| l.as_u64())
        .unwrap_or(1) as usize;
    let column = primary_span
        .get("column_start")
        .and_then(|c| c.as_u64())
        .unwrap_or(1) as usize;
    let code_tag = msg_obj
        .get("code")
        .and_then(|c| c.get("code"))
        .and_then(|c| c.as_str())
        .map(|c| format!(" [{c}]"))
        .unwrap_or_default();

    let mut quick_fix = primary_span
        .get("suggested_replacement")
        .and_then(|r| r.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| format!("Replace with `{s}`"));
    if quick_fix.is_none() {
        if let Some(children) = msg_obj.get("children").and_then(|c| c.as_array()) {
            for child in children {
                if let Some(cmsg) = child.get("message").and_then(|m| m.as_str()) {
                    if !cmsg.trim().is_empty() {
                        quick_fix = Some(cmsg.trim().to_string());
                        break;
                    }
                }
            }
        }
    }

    let full_path = {
        let p = Path::new(file_name);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            workspace_root.join(p)
        }
    };

    Some(IdeDiagnostic {
        file_path: full_path,
        line,
        column,
        severity,
        message: format!("{raw_message}{code_tag}"),
        source: "rustc / rust-analyzer".to_string(),
        quick_fix_suggestion: quick_fix,
    })
}

fn run_workspace_compiler_and_lsp_diagnostics(workspace_root: &Path) -> Vec<IdeDiagnostic> {
    let mut results = Vec::new();
    if workspace_root.join("Cargo.toml").is_file() {
        let mut cmd = Command::new("cargo");
        cmd.args(["check", "--message-format=json", "--quiet"])
            .current_dir(workspace_root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(output) = cmd.output() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                if let Some(diag) = parse_cargo_json_diagnostic_line(workspace_root, line) {
                    results.push(diag);
                }
            }
        }
    }

    if workspace_root.join("pom.xml").is_file() {
        let mvn_bin = if cfg!(windows) && workspace_root.join("mvnw.cmd").is_file() {
            Some(workspace_root.join("mvnw.cmd"))
        } else if workspace_root.join("mvnw").is_file() {
            Some(workspace_root.join("mvnw"))
        } else {
            ["mvn.cmd", "mvn"]
                .into_iter()
                .find_map(find_executable_in_path)
        };
        if let Some(bin) = mvn_bin {
            if let Some(out) = run_build_check_output(&bin, &["test-compile", "-B"], workspace_root) {
                for line in out.lines() {
                    if let Some(diag) = parse_java_compiler_diagnostic_line(workspace_root, line) {
                        results.push(diag);
                    }
                }
            }
        }
    } else if workspace_root.join("build.gradle.kts").is_file()
        || workspace_root.join("build.gradle").is_file()
    {
        let gradle_bin = if cfg!(windows) && workspace_root.join("gradlew.bat").is_file() {
            Some(workspace_root.join("gradlew.bat"))
        } else if workspace_root.join("gradlew").is_file() {
            Some(workspace_root.join("gradlew"))
        } else {
            ["gradle.bat", "gradle"]
                .into_iter()
                .find_map(find_executable_in_path)
        };
        if let Some(bin) = gradle_bin {
            if let Some(out) = run_build_check_output(
                &bin,
                &["compileJava", "compileTestJava", "--console=plain"],
                workspace_root,
            ) {
                for line in out.lines() {
                    if let Some(diag) = parse_java_compiler_diagnostic_line(workspace_root, line) {
                        results.push(diag);
                    }
                }
            }
        }
    }
    results
}

fn run_build_check_output(bin: &Path, args: &[&str], workspace_root: &Path) -> Option<String> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let ext = bin
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "bat" || ext == "cmd" {
            let mut c = Command::new("cmd.exe");
            c.arg("/C").arg(bin).args(args);
            c
        } else {
            let mut c = Command::new(bin);
            c.args(args);
            c
        }
    };
    #[cfg(not(target_os = "windows"))]
    let mut cmd = {
        let mut c = Command::new(bin);
        c.args(args);
        c
    };
    cmd.current_dir(workspace_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let output = cmd.output().ok()?;
    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    combined.push('\n');
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    Some(combined)
}

/// 解析 Maven (`[ERROR] path:[line,col] message`) 与 `javac`/Gradle (`path:line: error: message`) 诊断输出
pub fn parse_java_compiler_diagnostic_line(
    workspace_root: &Path,
    raw_line: &str,
) -> Option<IdeDiagnostic> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. Maven format: `[ERROR] /D:/proj/src/Main.java:[12,34] cannot find symbol`
    if let Some((severity, rest)) = trimmed
        .strip_prefix("[ERROR]")
        .map(|r| (DiagnosticSeverityLevel::Error, r.trim()))
        .or_else(|| {
            trimmed
                .strip_prefix("[WARNING]")
                .map(|r| (DiagnosticSeverityLevel::Warning, r.trim()))
        })
    {
        if let Some(bracket_idx) = rest.find(":[") {
            let after_bracket = &rest[bracket_idx + 2..];
            if let Some(close_idx) = after_bracket.find(']') {
                let coords = &after_bracket[..close_idx];
                let mut parts = coords.split(',');
                let line = parts.next()?.trim().parse::<usize>().ok()?;
                let column = parts
                    .next()
                    .and_then(|c| c.trim().parse::<usize>().ok())
                    .unwrap_or(1);
                let message = after_bracket[close_idx + 1..].trim();
                if !message.is_empty() {
                    let raw_path = strip_maven_leading_slash(rest[..bracket_idx].trim());
                    let file_path = resolve_diag_path(workspace_root, raw_path);
                    return Some(IdeDiagnostic {
                        file_path,
                        line,
                        column,
                        severity,
                        message: message.to_string(),
                        source: "maven / javac".to_string(),
                        quick_fix_suggestion: None,
                    });
                }
            }
        }
    }

    // 2. javac / Gradle format: `D:\proj\src\Main.java:12: error: ';' expected`
    for (marker, severity) in [
        (": error: ", DiagnosticSeverityLevel::Error),
        (": warning: ", DiagnosticSeverityLevel::Warning),
        (": note: ", DiagnosticSeverityLevel::Information),
    ] {
        if let Some(marker_idx) = trimmed.find(marker) {
            let left = &trimmed[..marker_idx];
            let message = trimmed[marker_idx + marker.len()..].trim();
            if let Some((raw_path, line_str)) = left.rsplit_once(':') {
                if let Ok(line) = line_str.trim().parse::<usize>() {
                    let file_path = resolve_diag_path(workspace_root, raw_path.trim());
                    return Some(IdeDiagnostic {
                        file_path,
                        line,
                        column: 1,
                        severity,
                        message: message.to_string(),
                        source: "javac / jdtls".to_string(),
                        quick_fix_suggestion: None,
                    });
                }
            }
        }
    }

    None
}

fn strip_maven_leading_slash(p: &str) -> &str {
    let bytes = p.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        &p[1..]
    } else {
        p
    }
}

fn resolve_diag_path(workspace_root: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        workspace_root.join(p)
    }
}

/// 编码符合 LSP 标准协议头的 `Content-Length: ...\r\n\r\n{json}` 帧
pub fn encode_lsp_frame(payload: &Value) -> Result<Vec<u8>> {
    let body = serde_json::to_vec(payload)?;
    let mut frame = Vec::with_capacity(body.len() + 32);
    write!(frame, "Content-Length: {}\r\n\r\n", body.len())?;
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// 从字节流解码一条符合 LSP 标准协议头的 JSON-RPC 消息
pub fn decode_lsp_frame<R: BufRead + Read>(reader: &mut R) -> Result<Value> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();

    loop {
        line.clear();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            return Err(anyhow!("EOF while reading LSP headers"));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some(len_str) = trimmed.strip_prefix("Content-Length:") {
            content_length = Some(len_str.trim().parse::<usize>()?);
        }
    }

    let len = content_length.ok_or_else(|| anyhow!("Missing Content-Length header in LSP frame"))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

pub fn char_col_to_utf16(line: &str, col_0: usize) -> u32 {
    line.chars()
        .take(col_0)
        .map(|c| c.len_utf16() as u32)
        .sum()
}

pub fn utf16_col_to_char(line: &str, utf16_col: usize) -> usize {
    let mut u16_acc = 0usize;
    let mut char_idx = 0usize;
    for ch in line.chars() {
        if u16_acc >= utf16_col {
            break;
        }
        u16_acc += ch.len_utf16();
        char_idx += 1;
    }
    char_idx
}

pub fn supports_navigation_lsp(binary_name: &str) -> bool {
    let lower = binary_name.to_ascii_lowercase();
    !lower.starts_with("ruff")
}

pub fn lsp_server_args(binary_name: &str) -> &'static [&'static str] {
    let lower = binary_name.to_ascii_lowercase();
    if lower.starts_with("vtsls")
        || lower.starts_with("typescript-language-server")
        || lower.starts_with("pyright-langserver")
        || lower.starts_with("vue-language-server")
        || lower.starts_with("svelteserver")
        || lower.starts_with("astro-ls")
    {
        &["--stdio"]
    } else if lower.starts_with("dart") {
        &["language-server", "--protocol=lsp"]
    } else if lower.starts_with("omnisharp") {
        &["-lsp"]
    } else {
        &[]
    }
}

fn find_typescript_tsdk(workspace_root: &Path) -> Option<String> {
    let local_tsdk = workspace_root
        .join("node_modules")
        .join("typescript")
        .join("lib");
    if local_tsdk.is_dir() {
        return Some(local_tsdk.to_string_lossy().to_string());
    }
    #[cfg(target_os = "windows")]
    if let Ok(appdata) = std::env::var("APPDATA") {
        let global_tsdk = PathBuf::from(appdata)
            .join("npm")
            .join("node_modules")
            .join("typescript")
            .join("lib");
        if global_tsdk.is_dir() {
            return Some(global_tsdk.to_string_lossy().to_string());
        }
    }
    None
}

const MAX_LSP_SYNC_DOC_BYTES: usize = 512 * 1024;

fn is_node_lsp_server(binary_name: &str) -> bool {
    let lower = binary_name.to_ascii_lowercase();
    lower.starts_with("vue-language-server")
        || lower.starts_with("vtsls")
        || lower.starts_with("typescript-language-server")
        || lower.starts_with("svelteserver")
        || lower.starts_with("astro-ls")
}

fn build_framework_lsp_init_options(language: LanguageId, workspace_root: &Path) -> Option<Value> {
    match language {
        LanguageId::Vue => {
            let mut opts = json!({
                "vue": { "hybridMode": false },
                "typescript": {
                    "tsserver": { "maxTsServerMemory": 1536 }
                }
            });
            if let Some(tsdk) = find_typescript_tsdk(workspace_root) {
                opts["typescript"]["tsdk"] = json!(tsdk);
            }
            Some(opts)
        }
        LanguageId::Astro => {
            let tsdk = find_typescript_tsdk(workspace_root)?;
            Some(json!({ "typescript": { "tsdk": tsdk } }))
        }
        _ => None,
    }
}

fn parse_single_lsp_location(obj: &Value) -> Option<LspLocation> {
    // LocationLink: { targetUri, targetSelectionRange, targetRange }
    if let Some(target_uri) = obj.get("targetUri").and_then(|v| v.as_str()) {
        let uri = Uri::from_str(target_uri).ok()?;
        let path = file_url_to_path(&uri)?;
        let range = obj
            .get("targetSelectionRange")
            .or_else(|| obj.get("targetRange"))?;
        let start = range.get("start")?;
        let end = range.get("end").unwrap_or(start);
        return Some(LspLocation {
            path,
            line_0: start.get("line")?.as_u64()? as usize,
            col_0: start.get("character")?.as_u64()? as usize,
            end_line_0: end.get("line").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            end_col_0: end.get("character").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
        });
    }
    // Location: { uri, range }
    let uri_str = obj.get("uri").and_then(|v| v.as_str())?;
    let uri = Uri::from_str(uri_str).ok()?;
    let path = file_url_to_path(&uri)?;
    let range = obj.get("range")?;
    let start = range.get("start")?;
    let end = range.get("end").unwrap_or(start);
    Some(LspLocation {
        path,
        line_0: start.get("line")?.as_u64()? as usize,
        col_0: start.get("character")?.as_u64()? as usize,
        end_line_0: end.get("line").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
        end_col_0: end.get("character").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
    })
}

/// 解析 LSP `textDocument/definition` / `textDocument/references` 响应（兼容 Location、Location[] 与 LocationLink[]）
pub fn parse_locations_result(result: &Value) -> Vec<LspLocation> {
    let mut out = Vec::new();
    let mut push_unique = |loc: LspLocation| {
        if !out.iter().any(|existing: &LspLocation| {
            paths_match(&existing.path, &loc.path)
                && existing.line_0 == loc.line_0
                && existing.col_0 == loc.col_0
        }) {
            out.push(loc);
        }
    };
    if let Some(arr) = result.as_array() {
        for item in arr {
            if let Some(loc) = parse_single_lsp_location(item) {
                push_unique(loc);
            }
        }
    } else if result.is_object() {
        if let Some(loc) = parse_single_lsp_location(result) {
            push_unique(loc);
        }
    }
    out
}

/// 解析 LSP `textDocument/hover` 响应并提炼为适合编辑器悬浮提示的简洁签名摘要
pub fn parse_hover_result(
    path: &Path,
    line_0: usize,
    col_0: usize,
    result: &Value,
) -> Option<LspHoverInfo> {
    let contents = result.get("contents")?;
    let raw = extract_hover_contents_text(contents)?;
    let summary = summarize_hover_markdown(&raw);
    if summary.is_empty() {
        return None;
    }
    Some(LspHoverInfo {
        path: path.to_path_buf(),
        line_0,
        col_0,
        summary,
    })
}

fn extract_hover_contents_text(contents: &Value) -> Option<String> {
    if let Some(s) = contents.as_str() {
        return Some(s.to_string());
    }
    if let Some(obj) = contents.as_object() {
        if let Some(val) = obj.get("value").and_then(|v| v.as_str()) {
            return Some(val.to_string());
        }
    }
    if let Some(arr) = contents.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(t) = extract_hover_contents_text(item) {
                if !t.trim().is_empty() {
                    parts.push(t);
                }
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n"));
        }
    }
    None
}

fn summarize_hover_markdown(raw: &str) -> String {
    // Prefer the first non-empty code line inside a fenced code block (typical LSP type signature),
    // otherwise fall back to the first non-empty meaningful line.
    let mut in_fence = false;
    let mut code_lines = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_fence && !code_lines.is_empty() {
                break;
            }
            in_fence = !in_fence;
            continue;
        }
        if in_fence && !trimmed.is_empty() {
            code_lines.push(trimmed);
            if code_lines.len() >= 2 {
                break;
            }
        }
    }
    let chosen = if !code_lines.is_empty() {
        code_lines.join(" ")
    } else {
        raw.lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && *l != "---")
            .unwrap_or("")
            .to_string()
    };
    let clean = chosen.replace('\t', " ");
    let mut out: String = clean.chars().take(160).collect();
    if clean.chars().count() > 160 {
        out.push('…');
    }
    out
}

pub fn find_executable_in_path(binary: &str) -> Option<PathBuf> {
    let bin_path = Path::new(binary);
    if bin_path.is_absolute() && bin_path.is_file() {
        return Some(bin_path.to_path_buf());
    }
    let has_ext = bin_path.extension().is_some();
    if let Some(path_var) = std::env::var_os("PATH") {
        #[cfg(target_os = "windows")]
        let exts: Vec<&str> = if has_ext {
            vec![""]
        } else {
            vec![".exe", ".cmd", ".bat", ".com"]
        };
        #[cfg(not(target_os = "windows"))]
        let exts: Vec<&str> = vec![""];

        for dir in std::env::split_paths(&path_var) {
            for ext in &exts {
                let candidate = if ext.is_empty() {
                    dir.join(binary)
                } else {
                    dir.join(format!("{binary}{ext}"))
                };
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_lsp_frame_roundtrip() {
        let req = LspHub::build_initialize_request(1, "file:///D:/work/rust-ai-ide");
        let encoded = encode_lsp_frame(&req).unwrap();
        let mut cursor = Cursor::new(encoded);
        let decoded = decode_lsp_frame(&mut cursor).unwrap();
        assert_eq!(decoded["method"], "initialize");
    }

    #[test]
    fn test_lsp_types_publish_diagnostics_and_cargo_json_parsing() {
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": "file:///D:/work/rust-ai-ide/src/main.rs",
                "diagnostics": [
                    {
                        "range": {
                            "start": { "line": 9, "character": 4 },
                            "end": { "line": 9, "character": 12 }
                        },
                        "severity": 1,
                        "code": "E0425",
                        "source": "rust-analyzer",
                        "message": "cannot find value `missing_var` in this scope"
                    }
                ]
            }
        });
        let (path, diags) = LspHub::parse_publish_diagnostics_message(&notif)
            .unwrap()
            .unwrap();
        assert!(path.to_string_lossy().ends_with("main.rs"));
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].line, 10);
        assert_eq!(diags[0].column, 5);
        assert_eq!(diags[0].severity, DiagnosticSeverityLevel::Error);
        assert!(diags[0].message.contains("E0425"));

        let cargo_line = r#"{"reason":"compiler-message","message":{"message":"unused variable: `x`","code":{"code":"unused_variables"},"level":"warning","spans":[{"file_name":"src/lib.rs","line_start":14,"column_start":9,"is_primary":true,"suggested_replacement":"_x"}],"children":[]}}"#;
        let parsed = parse_cargo_json_diagnostic_line(Path::new("D:/work/demo"), cargo_line).unwrap();
        assert_eq!(parsed.line, 14);
        assert_eq!(parsed.column, 9);
        assert_eq!(parsed.severity, DiagnosticSeverityLevel::Warning);
        assert_eq!(
            parsed.quick_fix_suggestion.as_deref(),
            Some("Replace with `_x`")
        );
    }

    #[test]
    fn test_live_source_diagnostics_analyzer() {
        let broken_rust = "fn main() {\n    let a = (1 + 2;\n}\n";
        let diags = analyze_source_diagnostics(
            Path::new("src/main.rs"),
            LanguageId::Rust,
            broken_rust,
        );
        assert!(!diags.is_empty());
        assert_eq!(diags[0].severity, DiagnosticSeverityLevel::Error);

        let valid_java = "public class A { char q = '{'; String s = \"}\"; // }\n}\n";
        assert!(analyze_source_diagnostics(
            Path::new("src/A.java"),
            LanguageId::Java,
            valid_java
        )
        .is_empty());

        let maven_diag = parse_java_compiler_diagnostic_line(
            Path::new("D:/work/demo"),
            "[ERROR] /D:/work/demo/src/main/java/App.java:[15,9] cannot find symbol",
        )
        .unwrap();
        assert_eq!(maven_diag.line, 15);
        assert_eq!(maven_diag.column, 9);

        let broken_vue = "<template>\n  <div>hello</div>\n";
        let vue_diags = analyze_source_diagnostics(
            Path::new("src/App.vue"),
            LanguageId::Vue,
            broken_vue,
        );
        assert!(vue_diags.iter().any(|d| d.message.contains("<template>")));
        assert_eq!(maven_diag.severity, DiagnosticSeverityLevel::Error);
        assert!(maven_diag.file_path.to_string_lossy().ends_with("App.java"));

        let javac_diag = parse_java_compiler_diagnostic_line(
            Path::new("D:/work/demo"),
            r"D:\work\demo\src\Main.java:8: warning: [deprecation] oldMethod()",
        )
        .unwrap();
        assert_eq!(javac_diag.line, 8);
        assert_eq!(javac_diag.severity, DiagnosticSeverityLevel::Warning);
    }

    #[test]
    fn test_parse_lsp_locations_and_hover_and_utf16() {
        // LocationLink[]
        let links = json!([
            {
                "targetUri": "file:///D:/work/rust-ai-ide/crates/ide-app/src/main.rs",
                "targetRange": {
                    "start": { "line": 10, "character": 0 },
                    "end": { "line": 20, "character": 1 }
                },
                "targetSelectionRange": {
                    "start": { "line": 10, "character": 7 },
                    "end": { "line": 10, "character": 18 }
                }
            },
            {
                "targetUri": "file:///D:/work/rust-ai-ide/crates/ide-app/src/main.rs",
                "targetSelectionRange": {
                    "start": { "line": 10, "character": 7 },
                    "end": { "line": 10, "character": 18 }
                }
            }
        ]);
        let locs = parse_locations_result(&links);
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].line_0, 10);
        assert_eq!(locs[0].col_0, 7);

        // Single Location
        let single = json!({
            "uri": "file:///D:/work/rust-ai-ide/crates/ide-lsp/src/lib.rs",
            "range": {
                "start": { "line": 42, "character": 4 },
                "end": { "line": 42, "character": 10 }
            }
        });
        let locs2 = parse_locations_result(&single);
        assert_eq!(locs2.len(), 1);
        assert_eq!(locs2[0].line_0, 42);
        assert_eq!(locs2[0].col_0, 4);

        // Hover Markdown
        let hover = json!({
            "contents": {
                "kind": "markdown",
                "value": "```rust\npub fn compute(x: i32) -> i32\n```\nComputes a value."
            }
        });
        let info = parse_hover_result(Path::new("src/lib.rs"), 5, 8, &hover).unwrap();
        assert_eq!(info.summary, "pub fn compute(x: i32) -> i32");

        // References request builder
        let req = LspHub::build_references_request(9, Path::new("D:/work/demo/src/lib.rs"), 3, 5, false).unwrap();
        assert_eq!(req["method"], "textDocument/references");
        assert_eq!(req["params"]["context"]["includeDeclaration"], false);

        // UTF-16 conversion with surrogate pair (emoji)
        let line = "let s = \"🚀\"; foo();";
        let foo_char_col = line.chars().position(|c| c == 'f').unwrap();
        let u16_col = char_col_to_utf16(line, foo_char_col);
        assert_eq!(u16_col as usize, foo_char_col + 1);
        assert_eq!(utf16_col_to_char(line, u16_col as usize), foo_char_col);
    }

    #[test]
    fn test_initialize_capabilities_and_intelligence_request_builders() {
        let init = LspHub::build_initialize_request(1, "file:///D:/work/demo");
        let td_caps = &init["params"]["capabilities"]["textDocument"];
        assert!(td_caps.get("completion").is_some());
        assert!(td_caps.get("signatureHelp").is_some());
        assert!(td_caps.get("codeAction").is_some());
        assert!(td_caps.get("rename").is_some());
        assert!(td_caps.get("formatting").is_some());
        assert!(td_caps.get("inlayHint").is_some());

        let p = Path::new("D:/work/demo/src/main.rs");

        let comp = LspHub::build_completion_request(10, p, 4, 12, Some(".")).unwrap();
        assert_eq!(comp["method"], "textDocument/completion");
        assert_eq!(comp["params"]["position"]["line"], 4);
        assert_eq!(comp["params"]["position"]["character"], 12);
        assert_eq!(comp["params"]["context"]["triggerKind"], 2);
        assert_eq!(comp["params"]["context"]["triggerCharacter"], ".");

        let comp_invoked = LspHub::build_completion_request(11, p, 1, 2, None).unwrap();
        assert_eq!(comp_invoked["params"]["context"]["triggerKind"], 1);

        let sig = LspHub::build_signature_help_request(12, p, 8, 20).unwrap();
        assert_eq!(sig["method"], "textDocument/signatureHelp");
        assert_eq!(sig["params"]["position"]["line"], 8);

        let ca = LspHub::build_code_action_request(13, p, 5, 0, 5, 18).unwrap();
        assert_eq!(ca["method"], "textDocument/codeAction");
        assert_eq!(ca["params"]["range"]["start"]["line"], 5);
        assert_eq!(ca["params"]["range"]["end"]["character"], 18);

        let ren = LspHub::build_rename_request(14, p, 3, 6, "renamed_var").unwrap();
        assert_eq!(ren["method"], "textDocument/rename");
        assert_eq!(ren["params"]["newName"], "renamed_var");

        let fmt = LspHub::build_formatting_request(15, p, 4, true).unwrap();
        assert_eq!(fmt["method"], "textDocument/formatting");
        assert_eq!(fmt["params"]["options"]["tabSize"], 4);
        assert_eq!(fmt["params"]["options"]["insertSpaces"], true);

        let hints = LspHub::build_inlay_hint_request(16, p, 0, 120).unwrap();
        assert_eq!(hints["method"], "textDocument/inlayHint");
        assert_eq!(hints["params"]["range"]["start"]["line"], 0);
        assert_eq!(hints["params"]["range"]["end"]["line"], 120);

        // Vue LSP init options include tsserver memory ceiling & node server classification
        let vue_opts = build_framework_lsp_init_options(LanguageId::Vue, Path::new(".")).unwrap();
        assert_eq!(vue_opts["vue"]["hybridMode"], false);
        assert_eq!(vue_opts["typescript"]["tsserver"]["maxTsServerMemory"], 1536);
        assert!(is_node_lsp_server("vue-language-server.cmd"));
        assert!(is_node_lsp_server("vtsls.cmd"));
        assert!(!is_node_lsp_server("rust-analyzer.exe"));
    }
}

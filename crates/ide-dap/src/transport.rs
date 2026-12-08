use anyhow::{anyhow, Context, Result};
use ide_core::LanguageId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::{decode_dap_frame, encode_dap_frame, DapDebugEngine, DebugVariable, StackFrameItem};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 断点条件与日志点配置（内部行号为 0-based，与编辑器行号一致）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreakpointConditionSpec {
    pub file: PathBuf,
    pub line: usize,
    pub condition: Option<String>,
    pub hit_condition: Option<String>,
    pub log_message: Option<String>,
    pub enabled: bool,
}

/// DAP 传输模式
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DapTransportMode {
    Simulated,
    LiveStdio { adapter: String },
    LiveTcp { adapter: String, addr: String },
}

/// 调试器线程信息
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DapThreadInfo {
    pub id: u64,
    pub name: String,
}

/// 已注册的 DAP 适配器描述
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DapAdapterSpec {
    pub id: String,
    pub language: LanguageId,
    pub binary: String,
    pub args: Vec<String>,
    pub use_tcp: bool,
    pub port_flag: Option<String>,
}

/// 调试启动目标
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DapLaunchTarget {
    pub program: PathBuf,
    pub cwd: PathBuf,
    pub args: Vec<String>,
    pub language: LanguageId,
    pub source_file: PathBuf,
    pub cursor_line: usize,
}

/// 后台 DAP 传输会话向 `DapDebugEngine` 发出的状态同步事件
#[derive(Debug, Clone)]
pub enum DapSessionEvent {
    Initialized,
    Stopped {
        thread_id: u64,
        reason: String,
        description: Option<String>,
    },
    Continued {
        thread_id: u64,
    },
    Threads(Vec<DapThreadInfo>),
    StackTrace {
        thread_id: u64,
        frames: Vec<StackFrameItem>,
    },
    Variables(Vec<DebugVariable>),
    Output {
        category: String,
        text: String,
    },
    EvaluateResult {
        expression: String,
        result: String,
        type_name: Option<String>,
    },
    Terminated,
    Exited {
        exit_code: Option<i64>,
    },
    Error(String),
    Disconnected {
        reason: String,
    },
}

enum WriterCmd {
    Send(Value),
    FlushAndShutdown(mpsc::Sender<()>),
}

/// 真实进程级 / TCP 级 DAP 客户端会话
pub struct DapClientSession {
    adapter_id: String,
    writer_tx: mpsc::Sender<WriterCmd>,
    event_rx: mpsc::Receiver<DapSessionEvent>,
    seq: Arc<AtomicU64>,
    active_thread_id: Arc<AtomicU64>,
    active_frame_id: Arc<AtomicU64>,
    pending_evals: Arc<Mutex<HashMap<u64, String>>>,
    disconnected: Arc<AtomicBool>,
    child: Option<Child>,
    tcp_shutdown: Option<TcpStream>,
}

impl std::fmt::Debug for DapClientSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DapClientSession")
            .field("adapter_id", &self.adapter_id)
            .field(
                "active_thread_id",
                &self.active_thread_id.load(Ordering::Relaxed),
            )
            .field(
                "active_frame_id",
                &self.active_frame_id.load(Ordering::Relaxed),
            )
            .field("has_child", &self.child.is_some())
            .field("has_tcp", &self.tcp_shutdown.is_some())
            .finish()
    }
}

impl DapClientSession {
    /// 通过 Stdio 子进程启动 DAP 适配器
    pub fn spawn_stdio(
        adapter_id: &str,
        binary: &Path,
        args: &[String],
        target: DapLaunchTarget,
        initial_breakpoints: Vec<(PathBuf, Vec<BreakpointConditionSpec>)>,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self> {
        let mut cmd = Command::new(binary);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if target.cwd.is_dir() {
            cmd.current_dir(&target.cwd);
        }
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "Failed to spawn DAP stdio adapter '{}' ({})",
                adapter_id,
                binary.display()
            )
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("DAP adapter stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("DAP adapter stdout unavailable"))?;
        let stderr = child.stderr.take();

        let session = Self::start_with_streams(
            adapter_id,
            Box::new(stdout),
            Box::new(stdin),
            Some(child),
            None,
            target,
            initial_breakpoints,
            wakeup.clone(),
            stderr,
        );

        Ok(session)
    }

    /// 启动基于 TCP 端口监听的 DAP 适配器子进程并建立连接
    pub fn spawn_tcp_adapter(
        adapter_id: &str,
        binary: &Path,
        args: &[String],
        port_flag: Option<&str>,
        target: DapLaunchTarget,
        initial_breakpoints: Vec<(PathBuf, Vec<BreakpointConditionSpec>)>,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<(Self, String)> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .context("Failed to allocate ephemeral TCP port for DAP adapter")?;
        let port = listener.local_addr()?.port();
        drop(listener);
        let addr = format!("127.0.0.1:{port}");

        let mut cmd = Command::new(binary);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(flag) = port_flag {
            if flag == "--listen" || flag == "--listen=" {
                cmd.arg(format!("--listen={addr}"));
            } else {
                cmd.arg(flag).arg(port.to_string());
            }
        }
        if target.cwd.is_dir() {
            cmd.current_dir(&target.cwd);
        }
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "Failed to spawn DAP TCP adapter '{}' ({})",
                adapter_id,
                binary.display()
            )
        })?;

        let stderr = child.stderr.take();

        // 等待适配器打开 TCP 端口
        let deadline = Instant::now() + Duration::from_secs(3);
        let stream = loop {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(anyhow!(
                    "DAP TCP adapter '{}' exited prematurely with status {}",
                    adapter_id,
                    status
                ));
            }
            match TcpStream::connect(&addr) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(40));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(anyhow!(
                        "Timed out connecting to DAP TCP adapter '{}' at {}: {}",
                        adapter_id,
                        addr,
                        e
                    ));
                }
            }
        };

        let _ = stream.set_nodelay(true);
        let reader_stream = stream.try_clone()?;
        let shutdown_stream = stream.try_clone()?;

        let session = Self::start_with_streams(
            adapter_id,
            Box::new(reader_stream),
            Box::new(stream),
            Some(child),
            Some(shutdown_stream),
            target,
            initial_breakpoints,
            wakeup,
            stderr,
        );

        Ok((session, addr))
    }

    /// 连接到已监听的 TCP DAP 服务器（如 codelldb --port / debugpy --listen / 环回测试桩）
    pub fn connect_tcp(
        adapter_id: &str,
        addr: &str,
        target: DapLaunchTarget,
        initial_breakpoints: Vec<(PathBuf, Vec<BreakpointConditionSpec>)>,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self> {
        let stream = TcpStream::connect(addr)
            .with_context(|| format!("Failed to connect to DAP TCP server at {addr}"))?;
        let _ = stream.set_nodelay(true);
        let reader_stream = stream.try_clone()?;
        let shutdown_stream = stream.try_clone()?;

        Ok(Self::start_with_streams(
            adapter_id,
            Box::new(reader_stream),
            Box::new(stream),
            None,
            Some(shutdown_stream),
            target,
            initial_breakpoints,
            wakeup,
            None,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn start_with_streams(
        adapter_id: &str,
        reader: Box<dyn Read + Send>,
        mut writer: Box<dyn Write + Send>,
        child: Option<Child>,
        tcp_shutdown: Option<TcpStream>,
        target: DapLaunchTarget,
        initial_breakpoints: Vec<(PathBuf, Vec<BreakpointConditionSpec>)>,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
        stderr: Option<std::process::ChildStderr>,
    ) -> Self {
        let (writer_tx, writer_rx) = mpsc::channel::<WriterCmd>();
        let (event_tx, event_rx) = mpsc::channel::<DapSessionEvent>();
        let seq = Arc::new(AtomicU64::new(1));
        let active_thread_id = Arc::new(AtomicU64::new(1));
        let active_frame_id = Arc::new(AtomicU64::new(0));
        let pending_evals: Arc<Mutex<HashMap<u64, String>>> = Arc::new(Mutex::new(HashMap::new()));
        let disconnected = Arc::new(AtomicBool::new(false));

        // 启动 stderr 读取线程（防止子进程 stderr 缓冲区写满阻塞）
        if let Some(err_stream) = stderr {
            let err_tx = event_tx.clone();
            let err_wake = wakeup.clone();
            thread::spawn(move || {
                let mut br = BufReader::new(err_stream);
                let mut line = String::new();
                while let Ok(n) = br.read_line(&mut line) {
                    if n == 0 {
                        break;
                    }
                    let text = line.trim_end_matches(&['\r', '\n'][..]).to_string();
                    if !text.is_empty() {
                        let _ = err_tx.send(DapSessionEvent::Output {
                            category: "stderr".to_string(),
                            text,
                        });
                        if let Some(cb) = &err_wake {
                            cb();
                        }
                    }
                    line.clear();
                }
            });
        }

        // 启动后台写入线程
        thread::spawn(move || {
            while let Ok(cmd) = writer_rx.recv() {
                match cmd {
                    WriterCmd::Send(payload) => {
                        if let Ok(frame) = encode_dap_frame(&payload) {
                            if writer.write_all(&frame).is_err() || writer.flush().is_err() {
                                break;
                            }
                        }
                    }
                    WriterCmd::FlushAndShutdown(ack) => {
                        let _ = writer.flush();
                        let _ = ack.send(());
                        break;
                    }
                }
            }
        });

        // 启动后台读取与协议状态机线程
        let reader_writer_tx = writer_tx.clone();
        let reader_event_tx = event_tx.clone();
        let reader_seq = Arc::clone(&seq);
        let reader_thread_id = Arc::clone(&active_thread_id);
        let reader_frame_id = Arc::clone(&active_frame_id);
        let reader_evals = Arc::clone(&pending_evals);
        let reader_disconnected = Arc::clone(&disconnected);
        let adapter_id_owned = adapter_id.to_string();

        thread::spawn(move || {
            let mut br = BufReader::new(reader);
            let mut configured = false;
            let mut pending_stop_thread: Option<u64> = None;
            let mut pending_stack_thread: u64 = 1;
            let mut pending_var_reqs: HashSet<u64> = HashSet::new();
            let mut accumulated_vars: Vec<DebugVariable> = Vec::new();

            let emit = |ev: DapSessionEvent| {
                let _ = reader_event_tx.send(ev);
                if let Some(cb) = &wakeup {
                    cb();
                }
            };

            let send_msg = |val: Value| {
                let _ = reader_writer_tx.send(WriterCmd::Send(val));
            };

            let next_seq = || reader_seq.fetch_add(1, Ordering::Relaxed);

            let send_initial_config =
                |configured: &mut bool| {
                    if *configured {
                        return;
                    }
                    *configured = true;
                    for (file, specs) in &initial_breakpoints {
                        let enabled_specs: Vec<BreakpointConditionSpec> =
                            specs.iter().filter(|s| s.enabled).cloned().collect();
                        if !enabled_specs.is_empty() {
                            let req = DapDebugEngine::build_set_breakpoints_with_specs_request(
                                next_seq(),
                                file,
                                &enabled_specs,
                            );
                            send_msg(req);
                        }
                    }
                    send_msg(DapDebugEngine::build_configuration_done_request(next_seq()));
                    send_msg(DapDebugEngine::build_launch_request(
                        next_seq(),
                        &adapter_id_owned,
                        &target,
                    ));
                };

            loop {
                let msg = match decode_dap_frame(&mut br) {
                    Ok(v) => v,
                    Err(e) => {
                        if !reader_disconnected.load(Ordering::Relaxed) {
                            emit(DapSessionEvent::Disconnected {
                                reason: e.to_string(),
                            });
                        }
                        break;
                    }
                };

                let msg_type = msg.get("type").and_then(Value::as_str).unwrap_or("");
                match msg_type {
                    "response" => {
                        let command = msg.get("command").and_then(Value::as_str).unwrap_or("");
                        let success = msg.get("success").and_then(Value::as_bool).unwrap_or(true);
                        let request_seq = msg.get("request_seq").and_then(Value::as_u64).unwrap_or(0);
                        let body = msg.get("body");

                        if !success {
                            let err_msg = msg
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("request failed")
                                .to_string();
                            if command == "evaluate" {
                                if let Some(expr) = reader_evals
                                    .lock()
                                    .ok()
                                    .and_then(|mut map| map.remove(&request_seq))
                                {
                                    emit(DapSessionEvent::EvaluateResult {
                                        expression: expr,
                                        result: format!("<error: {err_msg}>"),
                                        type_name: None,
                                    });
                                }
                            } else {
                                emit(DapSessionEvent::Error(format!(
                                    "DAP '{command}' failed: {err_msg}"
                                )));
                            }
                            continue;
                        }

                        match command {
                            "initialize" => {
                                emit(DapSessionEvent::Initialized);
                                send_initial_config(&mut configured);
                            }
                            "threads" => {
                                let threads: Vec<DapThreadInfo> = body
                                    .and_then(|b| b.get("threads"))
                                    .and_then(Value::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|t| {
                                                let id = t.get("id")?.as_u64()?;
                                                let name = t
                                                    .get("name")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("thread")
                                                    .to_string();
                                                Some(DapThreadInfo { id, name })
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();

                                let tid = pending_stop_thread
                                    .take()
                                    .or_else(|| threads.first().map(|t| t.id))
                                    .unwrap_or(1);
                                reader_thread_id.store(tid, Ordering::Relaxed);
                                emit(DapSessionEvent::Threads(threads));

                                pending_stack_thread = tid;
                                send_msg(DapDebugEngine::build_stack_trace_request(
                                    next_seq(),
                                    tid,
                                ));
                            }
                            "stackTrace" => {
                                let frames: Vec<StackFrameItem> = body
                                    .and_then(|b| b.get("stackFrames"))
                                    .and_then(Value::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|f| {
                                                let id = f.get("id")?.as_u64()?;
                                                let name = f
                                                    .get("name")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("<frame>")
                                                    .to_string();
                                                let path_str = f
                                                    .get("source")
                                                    .and_then(|s| {
                                                        s.get("path").or_else(|| s.get("name"))
                                                    })
                                                    .and_then(Value::as_str);
                                                let file = path_str
                                                    .map(PathBuf::from)
                                                    .unwrap_or_else(|| target.source_file.clone());
                                                let line = f
                                                    .get("line")
                                                    .and_then(Value::as_u64)
                                                    .unwrap_or(1)
                                                    .max(1)
                                                    as usize;
                                                Some(StackFrameItem {
                                                    id,
                                                    name,
                                                    file,
                                                    line,
                                                })
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();

                                let top_frame_id = frames.first().map(|f| f.id);
                                if let Some(fid) = top_frame_id {
                                    reader_frame_id.store(fid, Ordering::Relaxed);
                                }
                                emit(DapSessionEvent::StackTrace {
                                    thread_id: pending_stack_thread,
                                    frames,
                                });
                                if let Some(fid) = top_frame_id {
                                    send_msg(DapDebugEngine::build_scopes_request(
                                        next_seq(),
                                        fid,
                                    ));
                                }
                            }
                            "scopes" => {
                                let scopes = body
                                    .and_then(|b| b.get("scopes"))
                                    .and_then(Value::as_array)
                                    .cloned()
                                    .unwrap_or_default();
                                let mut refs: Vec<u64> = scopes
                                    .iter()
                                    .filter(|s| {
                                        !s.get("expensive")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false)
                                    })
                                    .filter_map(|s| s.get("variablesReference").and_then(Value::as_u64))
                                    .filter(|&r| r > 0)
                                    .collect();
                                if refs.is_empty() {
                                    if let Some(first_ref) = scopes
                                        .iter()
                                        .filter_map(|s| {
                                            s.get("variablesReference").and_then(Value::as_u64)
                                        })
                                        .find(|&r| r > 0)
                                    {
                                        refs.push(first_ref);
                                    }
                                }

                                accumulated_vars.clear();
                                pending_var_reqs.clear();
                                if refs.is_empty() {
                                    emit(DapSessionEvent::Variables(Vec::new()));
                                } else {
                                    for var_ref in refs {
                                        let req_seq = next_seq();
                                        pending_var_reqs.insert(req_seq);
                                        send_msg(DapDebugEngine::build_variables_request(
                                            req_seq, var_ref,
                                        ));
                                    }
                                }
                            }
                            "variables" => {
                                let vars: Vec<DebugVariable> = body
                                    .and_then(|b| b.get("variables"))
                                    .and_then(Value::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|v| {
                                                let name =
                                                    v.get("name")?.as_str()?.to_string();
                                                let value = v
                                                    .get("value")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("")
                                                    .to_string();
                                                let type_name = v
                                                    .get("type")
                                                    .and_then(Value::as_str)
                                                    .filter(|s| !s.is_empty())
                                                    .unwrap_or("auto")
                                                    .to_string();
                                                Some(DebugVariable {
                                                    name,
                                                    type_name,
                                                    value,
                                                })
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();

                                for v in vars {
                                    if let Some(existing) =
                                        accumulated_vars.iter_mut().find(|e| e.name == v.name)
                                    {
                                        *existing = v;
                                    } else {
                                        accumulated_vars.push(v);
                                    }
                                }
                                pending_var_reqs.remove(&request_seq);
                                if pending_var_reqs.is_empty() {
                                    emit(DapSessionEvent::Variables(accumulated_vars.clone()));
                                }
                            }
                            "evaluate" => {
                                let result = body
                                    .and_then(|b| b.get("result"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                let type_name = body
                                    .and_then(|b| b.get("type"))
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned);
                                if let Some(expression) = reader_evals
                                    .lock()
                                    .ok()
                                    .and_then(|mut map| map.remove(&request_seq))
                                {
                                    emit(DapSessionEvent::EvaluateResult {
                                        expression,
                                        result,
                                        type_name,
                                    });
                                }
                            }
                            "disconnect" => {
                                reader_disconnected.store(true, Ordering::Relaxed);
                                break;
                            }
                            _ => {}
                        }
                    }
                    "event" => {
                        let event_name = msg.get("event").and_then(Value::as_str).unwrap_or("");
                        let body = msg.get("body");
                        match event_name {
                            "initialized" => {
                                emit(DapSessionEvent::Initialized);
                                send_initial_config(&mut configured);
                            }
                            "stopped" => {
                                let thread_id = body
                                    .and_then(|b| b.get("threadId"))
                                    .and_then(Value::as_u64)
                                    .unwrap_or(1);
                                let reason = body
                                    .and_then(|b| b.get("reason"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("breakpoint")
                                    .to_string();
                                let description = body
                                    .and_then(|b| {
                                        b.get("description").or_else(|| b.get("text"))
                                    })
                                    .and_then(Value::as_str)
                                    .map(ToOwned::to_owned);
                                reader_thread_id.store(thread_id, Ordering::Relaxed);
                                pending_stop_thread = Some(thread_id);
                                emit(DapSessionEvent::Stopped {
                                    thread_id,
                                    reason,
                                    description,
                                });
                                send_msg(DapDebugEngine::build_threads_request(next_seq()));
                            }
                            "continued" => {
                                let thread_id = body
                                    .and_then(|b| b.get("threadId"))
                                    .and_then(Value::as_u64)
                                    .unwrap_or_else(|| {
                                        reader_thread_id.load(Ordering::Relaxed)
                                    });
                                emit(DapSessionEvent::Continued { thread_id });
                            }
                            "output" => {
                                let category = body
                                    .and_then(|b| b.get("category"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("console")
                                    .to_string();
                                let text = body
                                    .and_then(|b| b.get("output"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                if !text.is_empty() {
                                    emit(DapSessionEvent::Output { category, text });
                                }
                            }
                            "terminated" => {
                                reader_disconnected.store(true, Ordering::Relaxed);
                                emit(DapSessionEvent::Terminated);
                            }
                            "exited" => {
                                let exit_code = body
                                    .and_then(|b| b.get("exitCode"))
                                    .and_then(Value::as_i64);
                                emit(DapSessionEvent::Exited { exit_code });
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        });

        let session = Self {
            adapter_id: adapter_id.to_string(),
            writer_tx,
            event_rx,
            seq,
            active_thread_id,
            active_frame_id,
            pending_evals,
            disconnected,
            child,
            tcp_shutdown,
        };

        // 发起标准 DAP initialize 握手
        let init_req = DapDebugEngine::build_initialize_request(session.next_seq(), adapter_id);
        session.send_raw(init_req);

        session
    }

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }

    fn send_raw(&self, payload: Value) {
        let _ = self.writer_tx.send(WriterCmd::Send(payload));
    }

    pub fn active_thread_id(&self) -> u64 {
        self.active_thread_id.load(Ordering::Relaxed).max(1)
    }

    pub fn active_frame_id(&self) -> Option<u64> {
        let id = self.active_frame_id.load(Ordering::Relaxed);
        if id > 0 {
            Some(id)
        } else {
            None
        }
    }

    pub fn set_breakpoints(&self, file: &Path, specs: &[BreakpointConditionSpec]) {
        let req = DapDebugEngine::build_set_breakpoints_with_specs_request(
            self.next_seq(),
            file,
            specs,
        );
        self.send_raw(req);
    }

    pub fn step_over(&self) {
        let req = DapDebugEngine::build_next_request(self.next_seq(), self.active_thread_id());
        self.send_raw(req);
    }

    pub fn step_into(&self) {
        let req = DapDebugEngine::build_step_in_request(self.next_seq(), self.active_thread_id());
        self.send_raw(req);
    }

    pub fn step_out(&self) {
        let req = DapDebugEngine::build_step_out_request(self.next_seq(), self.active_thread_id());
        self.send_raw(req);
    }

    pub fn continue_execution(&self) {
        let req =
            DapDebugEngine::build_continue_request(self.next_seq(), self.active_thread_id());
        self.send_raw(req);
    }

    pub fn pause(&self) {
        let req = DapDebugEngine::build_pause_request(self.next_seq(), self.active_thread_id());
        self.send_raw(req);
    }

    pub fn request_scopes(&self, frame_id: u64) {
        self.active_frame_id.store(frame_id, Ordering::Relaxed);
        let req = DapDebugEngine::build_scopes_request(self.next_seq(), frame_id);
        self.send_raw(req);
    }

    pub fn evaluate(&self, expression: &str, frame_id: Option<u64>) {
        let req_seq = self.next_seq();
        if let Ok(mut map) = self.pending_evals.lock() {
            map.insert(req_seq, expression.to_string());
        }
        let fid = frame_id.or_else(|| self.active_frame_id());
        let req = DapDebugEngine::build_evaluate_request(req_seq, expression, fid);
        self.send_raw(req);
    }

    pub fn try_recv_events(&self) -> Vec<DapSessionEvent> {
        let mut events = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            events.push(ev);
        }
        events
    }

    pub fn disconnect(&mut self, terminate_debuggee: bool) {
        if self.disconnected.swap(true, Ordering::SeqCst) {
            self.cleanup_resources();
            return;
        }
        let req = DapDebugEngine::build_disconnect_request(self.next_seq(), terminate_debuggee);
        let _ = self.writer_tx.send(WriterCmd::Send(req));
        let (ack_tx, ack_rx) = mpsc::channel();
        if self
            .writer_tx
            .send(WriterCmd::FlushAndShutdown(ack_tx))
            .is_ok()
        {
            let _ = ack_rx.recv_timeout(Duration::from_millis(250));
        }
        self.cleanup_resources();
    }

    fn cleanup_resources(&mut self) {
        if let Some(stream) = self.tcp_shutdown.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if let Some(mut child) = self.child.take() {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

impl Drop for DapClientSession {
    fn drop(&mut self) {
        self.disconnect(true);
    }
}

/// 扫描系统 PATH 与常见扩展安装目录，探测本机可用的 DAP 调试适配器
pub fn discover_installed_adapters() -> Vec<(DapAdapterSpec, Option<PathBuf>)> {
    let specs = vec![
        DapAdapterSpec {
            id: "codelldb".to_string(),
            language: LanguageId::Rust,
            binary: "codelldb".to_string(),
            args: Vec::new(),
            use_tcp: true,
            port_flag: Some("--port".to_string()),
        },
        DapAdapterSpec {
            id: "lldb-dap".to_string(),
            language: LanguageId::Rust,
            binary: "lldb-dap".to_string(),
            args: Vec::new(),
            use_tcp: false,
            port_flag: None,
        },
        DapAdapterSpec {
            id: "debugpy".to_string(),
            language: LanguageId::Python,
            binary: if cfg!(windows) {
                "python".to_string()
            } else {
                "python3".to_string()
            },
            args: vec!["-m".to_string(), "debugpy.adapter".to_string()],
            use_tcp: false,
            port_flag: None,
        },
        DapAdapterSpec {
            id: "js-debug".to_string(),
            language: LanguageId::TypeScript,
            binary: "js-debug-adapter".to_string(),
            args: Vec::new(),
            use_tcp: true,
            port_flag: None,
        },
        DapAdapterSpec {
            id: "dlv".to_string(),
            language: LanguageId::Go,
            binary: "dlv".to_string(),
            args: vec!["dap".to_string()],
            use_tcp: true,
            port_flag: Some("--listen".to_string()),
        },
        DapAdapterSpec {
            id: "java-debug".to_string(),
            language: LanguageId::Java,
            binary: "java-debug".to_string(),
            args: Vec::new(),
            use_tcp: true,
            port_flag: None,
        },
    ];

    specs
        .into_iter()
        .map(|spec| {
            let found = locate_adapter_binary(&spec);
            (spec, found)
        })
        .collect()
}

pub(crate) fn adapter_matches_language(spec: &DapAdapterSpec, lang: LanguageId) -> bool {
    match lang {
        LanguageId::Rust | LanguageId::C | LanguageId::Cpp => {
            matches!(spec.id.as_str(), "codelldb" | "lldb-dap")
        }
        LanguageId::TypeScript
        | LanguageId::JavaScript
        | LanguageId::Vue
        | LanguageId::Svelte
        | LanguageId::Astro => spec.id == "js-debug",
        LanguageId::Python => spec.id == "debugpy",
        LanguageId::Go => spec.id == "dlv",
        LanguageId::Java | LanguageId::Kotlin => spec.id == "java-debug",
        _ => spec.language == lang,
    }
}

fn locate_adapter_binary(spec: &DapAdapterSpec) -> Option<PathBuf> {
    match spec.id.as_str() {
        "codelldb" => find_in_path(&["codelldb"]).or_else(|| {
            find_in_editor_extensions(
                "vadimcn.vscode-lldb",
                &[
                    if cfg!(windows) {
                        "adapter/codelldb.exe"
                    } else {
                        "adapter/codelldb"
                    },
                ],
            )
        }),
        "lldb-dap" => find_in_path(&["lldb-dap", "lldb-vscode"]).or_else(|| {
            let candidates: &[&str] = if cfg!(windows) {
                &[
                    r"C:\Program Files\LLVM\bin\lldb-dap.exe",
                    r"C:\Program Files\LLVM\bin\lldb-vscode.exe",
                ]
            } else {
                &[
                    "/usr/bin/lldb-dap",
                    "/usr/local/bin/lldb-dap",
                    "/opt/homebrew/opt/llvm/bin/lldb-dap",
                ]
            };
            candidates.iter().map(PathBuf::from).find(|p| p.is_file())
        }),
        "debugpy" => {
            if let Some(p) = find_in_path(&["debugpy-adapter", "debugpy"]) {
                return Some(p);
            }
            // 检查 python / python3 及其常见 site-packages 中是否存在 debugpy
            let py = find_in_path(&["python", "python3"])?;
            if python_has_debugpy_package(&py) {
                Some(py)
            } else {
                None
            }
        }
        "js-debug" => find_in_path(&["js-debug-adapter", "js-debug"]).or_else(|| {
            find_in_editor_extensions("ms-vscode.js-debug", &["src/dapDebugServer.js"])
                .and_then(|_| find_in_path(&["node"]))
        }),
        "dlv" => find_in_path(&["dlv"]).or_else(|| {
            let mut candidates = Vec::new();
            if let Ok(gopath) = std::env::var("GOPATH") {
                candidates.push(
                    PathBuf::from(gopath)
                        .join("bin")
                        .join(if cfg!(windows) { "dlv.exe" } else { "dlv" }),
                );
            }
            if let Some(home) = user_home_dir() {
                candidates.push(
                    home.join("go")
                        .join("bin")
                        .join(if cfg!(windows) { "dlv.exe" } else { "dlv" }),
                );
            }
            candidates.into_iter().find(|p| p.is_file())
        }),
        "java-debug" => find_in_path(&["java-debug", "java-debug-server"]).or_else(|| {
            find_in_editor_extensions(
                "vscjava.vscode-java-debug",
                &["server/com.microsoft.java.debug.plugin.jar"],
            )
        }),
        _ => find_in_path(&[spec.binary.as_str()]),
    }
}

fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let exts: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            for ext in exts {
                let candidate = dir.join(format!("{name}{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

fn find_in_editor_extensions(prefix: &str, relative_targets: &[&str]) -> Option<PathBuf> {
    let home = user_home_dir()?;
    let ext_roots = [
        home.join(".vscode").join("extensions"),
        home.join(".cursor").join("extensions"),
        home.join(".vscode-insiders").join("extensions"),
    ];
    for root in ext_roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();
            if name.starts_with(prefix) {
                for rel in relative_targets {
                    let candidate = entry.path().join(rel);
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
    }
    None
}

fn python_has_debugpy_package(python_bin: &Path) -> bool {
    if let Some(parent) = python_bin.parent() {
        let win_site = parent.join("Lib").join("site-packages").join("debugpy");
        if win_site.is_dir() {
            return true;
        }
        if let Some(root) = parent.parent() {
            let venv_win = root.join("Lib").join("site-packages").join("debugpy");
            if venv_win.is_dir() {
                return true;
            }
            let unix_lib = root.join("lib");
            if let Ok(entries) = std::fs::read_dir(&unix_lib) {
                for entry in entries.flatten() {
                    if entry
                        .path()
                        .join("site-packages")
                        .join("debugpy")
                        .is_dir()
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

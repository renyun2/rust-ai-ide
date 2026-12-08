use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000 | 0x0000_0400;

// ============================================================================
// 1. 书签系统 (Bookmarks)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BookmarkEntry {
    pub path: PathBuf,
    pub line_0: usize,
    pub mnemonic: Option<char>,
    pub description: String,
}

// ============================================================================
// 2. HTTP Client (`.http` / `.rest` 解析与真实请求执行)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequestSpec {
    pub name: String,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub line_0: usize,
}

#[derive(Debug, Clone)]
pub struct HttpResponseRecord {
    pub request_name: String,
    pub method: String,
    pub url: String,
    pub status_code: u16,
    pub status_text: String,
    pub duration_ms: u64,
    pub size_bytes: usize,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub error: Option<String>,
}

pub struct HttpClientState {
    pub requests_in_file: Vec<HttpRequestSpec>,
    pub selected_request_idx: usize,
    pub is_sending: bool,
    pub last_response: Option<HttpResponseRecord>,
    pub history: Vec<HttpResponseRecord>,
    pub response_scroll: usize,
    rx: Option<mpsc::Receiver<HttpResponseRecord>>,
}

impl Default for HttpClientState {
    fn default() -> Self {
        Self {
            requests_in_file: Vec::new(),
            selected_request_idx: 0,
            is_sending: false,
            last_response: None,
            history: Vec::new(),
            response_scroll: 0,
            rx: None,
        }
    }
}

impl HttpClientState {
    pub fn load_from_http_source(&mut self, source: &str) {
        self.requests_in_file = parse_http_file(source);
        if self.selected_request_idx >= self.requests_in_file.len() {
            self.selected_request_idx = 0;
        }
    }

    pub fn send_request(
        &mut self,
        spec: HttpRequestSpec,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        self.is_sending = true;
        self.response_scroll = 0;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        thread::spawn(move || {
            let record = execute_http_request_blocking(&spec);
            let _ = tx.send(record);
            if let Some(cb) = wakeup {
                cb();
            }
        });
    }

    pub fn poll_updates(&mut self) -> bool {
        let Some(rx) = &self.rx else {
            return false;
        };
        if let Ok(rec) = rx.try_recv() {
            self.is_sending = false;
            self.history.insert(0, rec.clone());
            self.history.truncate(25);
            self.last_response = Some(rec);
            self.rx = None;
            return true;
        }
        false
    }
}

/// 解析 IntelliJ / VS Code 风格的 `.http` / `.rest` 文件（支持 `@var = value`、`### 请求名`、Headers 与 Body）
pub fn parse_http_file(source: &str) -> Vec<HttpRequestSpec> {
    let mut vars: HashMap<String, String> = HashMap::new();
    let mut out = Vec::new();

    let lines: Vec<&str> = source.lines().collect();
    let mut idx = 0usize;
    let mut pending_name = String::new();

    while idx < lines.len() {
        let raw = lines[idx];
        let trimmed = raw.trim();

        if let Some(rest) = trimmed.strip_prefix("###") {
            pending_name = rest.trim().to_string();
            idx += 1;
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
            idx += 1;
            continue;
        }
        // 变量定义: @host = http://localhost:8080
        if let Some(var_expr) = trimmed.strip_prefix('@') {
            if let Some((k, v)) = var_expr.split_once('=') {
                vars.insert(k.trim().to_string(), v.trim().to_string());
                idx += 1;
                continue;
            }
        }

        // 请求行: METHOD URL [HTTP/1.1]
        let mut parts = trimmed.split_whitespace();
        let method_cand = parts.next().unwrap_or("");
        let url_cand = parts.next().unwrap_or("");
        if is_http_method(method_cand) && !url_cand.is_empty() {
            let req_line = idx;
            let method = method_cand.to_ascii_uppercase();
            let url = substitute_http_vars(url_cand, &vars);
            let name = if pending_name.is_empty() {
                format!("{method} {url}")
            } else {
                std::mem::take(&mut pending_name)
            };
            idx += 1;

            let mut headers = Vec::new();
            while idx < lines.len() {
                let hline = lines[idx].trim();
                if hline.is_empty() || hline.starts_with("###") {
                    break;
                }
                if hline.starts_with('#') || hline.starts_with("//") {
                    idx += 1;
                    continue;
                }
                if let Some((hk, hv)) = hline.split_once(':') {
                    headers.push((
                        hk.trim().to_string(),
                        substitute_http_vars(hv.trim(), &vars),
                    ));
                    idx += 1;
                } else {
                    break;
                }
            }

            // 跳过 Header 与 Body 之间的空行
            if idx < lines.len() && lines[idx].trim().is_empty() {
                idx += 1;
            }

            let mut body_lines = Vec::new();
            while idx < lines.len() {
                let bline = lines[idx];
                if bline.trim_start().starts_with("###") {
                    break;
                }
                body_lines.push(substitute_http_vars(bline, &vars));
                idx += 1;
            }
            let body = body_lines.join("\n").trim().to_string();

            out.push(HttpRequestSpec {
                name,
                method,
                url,
                headers,
                body,
                line_0: req_line,
            });
            continue;
        }
        idx += 1;
    }

    out
}

fn is_http_method(m: &str) -> bool {
    matches!(
        m.to_ascii_uppercase().as_str(),
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS"
    )
}

fn substitute_http_vars(input: &str, vars: &HashMap<String, String>) -> String {
    let mut s = input.to_string();
    for (k, v) in vars {
        s = s.replace(&format!("{{{{{k}}}}}"), v);
    }
    s
}

pub fn execute_http_request_blocking(spec: &HttpRequestSpec) -> HttpResponseRecord {
    let started = Instant::now();

    // 对纯本地 http://127.0.0.1 / http://localhost 优先尝试原生 Rust TCP，保证无外网或离线单测 100% 稳定
    if spec.url.starts_with("http://127.0.0.1") || spec.url.starts_with("http://localhost") {
        if let Ok(rec) = execute_plain_http_tcp(spec, started) {
            return rec;
        }
    }

    let curl_bin = if cfg!(target_os = "windows") {
        "curl.exe"
    } else {
        "curl"
    };
    let mut cmd = Command::new(curl_bin);
    cmd.arg("-sS")
        .arg("-i")
        .arg("--max-time")
        .arg("20")
        .arg("-X")
        .arg(&spec.method);
    for (k, v) in &spec.headers {
        cmd.arg("-H").arg(format!("{k}: {v}"));
    }
    if !spec.body.is_empty() {
        cmd.arg("--data-binary").arg(&spec.body);
    }
    cmd.arg(&spec.url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    match cmd.output() {
        Ok(out) => {
            let elapsed = started.elapsed().as_millis() as u64;
            if !out.status.success() && out.stdout.is_empty() {
                let err_msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return HttpResponseRecord {
                    request_name: spec.name.clone(),
                    method: spec.method.clone(),
                    url: spec.url.clone(),
                    status_code: 0,
                    status_text: "Network Error".to_string(),
                    duration_ms: elapsed,
                    size_bytes: 0,
                    headers: Vec::new(),
                    body: String::new(),
                    error: Some(err_msg),
                };
            }
            let raw = String::from_utf8_lossy(&out.stdout).to_string();
            parse_raw_http_response(spec, &raw, elapsed)
        }
        Err(err) => HttpResponseRecord {
            request_name: spec.name.clone(),
            method: spec.method.clone(),
            url: spec.url.clone(),
            status_code: 0,
            status_text: "Exec Error".to_string(),
            duration_ms: started.elapsed().as_millis() as u64,
            size_bytes: 0,
            headers: Vec::new(),
            body: String::new(),
            error: Some(format!("Failed to execute `{curl_bin}`: {err}")),
        },
    }
}

fn execute_plain_http_tcp(
    spec: &HttpRequestSpec,
    started: Instant,
) -> Result<HttpResponseRecord, String> {
    let without_scheme = spec
        .url
        .strip_prefix("http://")
        .ok_or_else(|| "not plain http".to_string())?;
    let (host_port, path) = match without_scheme.find('/') {
        Some(idx) => (&without_scheme[..idx], &without_scheme[idx..]),
        None => (without_scheme, "/"),
    };
    let addr = if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{host_port}:80")
    };
    let mut stream = TcpStream::connect(&addr).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut req = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
        spec.method, path, host_port
    );
    let mut has_len = false;
    for (k, v) in &spec.headers {
        if k.eq_ignore_ascii_case("content-length") {
            has_len = true;
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !spec.body.is_empty() && !has_len {
        req.push_str(&format!("Content-Length: {}\r\n", spec.body.len()));
    }
    req.push_str("\r\n");
    req.push_str(&spec.body);

    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let raw = String::from_utf8_lossy(&buf).to_string();
    Ok(parse_raw_http_response(
        spec,
        &raw,
        started.elapsed().as_millis() as u64,
    ))
}

fn parse_raw_http_response(
    spec: &HttpRequestSpec,
    raw: &str,
    duration_ms: u64,
) -> HttpResponseRecord {
    let sep = if raw.contains("\r\n\r\n") {
        "\r\n\r\n"
    } else {
        "\n\n"
    };
    let (head, body_raw) = raw.split_once(sep).unwrap_or((raw, ""));
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or("HTTP/1.1 200 OK").trim();
    let mut sp = status_line.splitn(3, ' ');
    let _proto = sp.next();
    let status_code = sp
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(200);
    let status_text = sp.next().unwrap_or("OK").to_string();

    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    let pretty_body = if let Ok(v) = serde_json::from_str::<serde_json::Value>(body_raw.trim()) {
        serde_json::to_string_pretty(&v).unwrap_or_else(|_| body_raw.to_string())
    } else {
        body_raw.to_string()
    };

    HttpResponseRecord {
        request_name: spec.name.clone(),
        method: spec.method.clone(),
        url: spec.url.clone(),
        status_code,
        status_text,
        duration_ms,
        size_bytes: body_raw.len(),
        headers,
        body: pretty_body,
        error: None,
    }
}

pub use crate::db_explorer::{
    build_create_table_sql, is_sqlite_file_path, DatabaseExplorerState, DbConnectionProfile,
    DbEngineKind, DbModalKind, DbModalState, DbObjectKind, DbRightViewTab,
};

// ============================================================================
// 4. Docker / Services & Remote Dev (SSH / WSL / DevContainer)
// ============================================================================

#[derive(Debug, Clone)]
pub struct DockerContainerItem {
    pub id: String,
    pub name: String,
    pub image: String,
    pub status: String,
    pub ports: String,
    pub running: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct RemoteTargetItem {
    pub kind: String, // "WSL" | "SSH" | "DevContainer"
    pub name: String,
    pub detail: String,
    pub shell_command: String,
    pub open_path: Option<PathBuf>,
}

enum ServicesWorkerEvent {
    Snapshot {
        docker_available: bool,
        containers: Vec<DockerContainerItem>,
        compose_file: Option<PathBuf>,
        remote_targets: Vec<RemoteTargetItem>,
        status: String,
    },
    Logs(String),
}

#[allow(dead_code)]
pub struct ServicesAndRemoteState {
    pub docker_available: bool,
    pub containers: Vec<DockerContainerItem>,
    pub compose_file: Option<PathBuf>,
    pub remote_targets: Vec<RemoteTargetItem>,
    pub selected_container_idx: Option<usize>,
    pub logs_text: String,
    pub status_message: String,
    pub is_loading: bool,
    pub sub_tab: u8, // 0 = Docker & Compose, 1 = Remote (SSH / WSL / DevContainer)
    rx: Option<mpsc::Receiver<ServicesWorkerEvent>>,
}

impl Default for ServicesAndRemoteState {
    fn default() -> Self {
        Self {
            docker_available: false,
            containers: Vec::new(),
            compose_file: None,
            remote_targets: Vec::new(),
            selected_container_idx: None,
            logs_text: String::new(),
            status_message: "Click Refresh to inspect Docker containers, WSL & SSH hosts.".to_string(),
            is_loading: false,
            sub_tab: 0,
            rx: None,
        }
    }
}

impl ServicesAndRemoteState {
    pub fn refresh(
        &mut self,
        workspace_root: &Path,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        self.is_loading = true;
        let root = workspace_root.to_path_buf();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        thread::spawn(move || {
            let compose_file = [
                "docker-compose.yml",
                "docker-compose.yaml",
                "compose.yml",
                "compose.yaml",
            ]
            .iter()
            .map(|f| root.join(f))
            .find(|p| p.is_file());

            let (docker_available, containers) = probe_docker_containers();
            let remote_targets = discover_remote_targets(&root);
            let status = format!(
                "Docker: {} ({} containers) | Remote targets: {}",
                if docker_available { "ready" } else { "offline" },
                containers.len(),
                remote_targets.len()
            );
            let _ = tx.send(ServicesWorkerEvent::Snapshot {
                docker_available,
                containers,
                compose_file,
                remote_targets,
                status,
            });
            if let Some(cb) = wakeup {
                cb();
            }
        });
    }

    pub fn run_docker_action(
        &mut self,
        action: &str,
        container_id: &str,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        self.is_loading = true;
        let action = action.to_string();
        let id = container_id.to_string();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        thread::spawn(move || {
            let mut cmd = Command::new("docker");
            if action == "logs" {
                cmd.args(["logs", "--tail", "80", &id]);
            } else {
                cmd.args([&action, &id]);
            }
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            #[cfg(target_os = "windows")]
            {
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            let text = match cmd.output() {
                Ok(out) => {
                    let so = String::from_utf8_lossy(&out.stdout);
                    let se = String::from_utf8_lossy(&out.stderr);
                    format!("{so}{se}")
                }
                Err(err) => format!("docker {action} failed: {err}"),
            };
            let _ = tx.send(ServicesWorkerEvent::Logs(text));
            if let Some(cb) = wakeup {
                cb();
            }
        });
    }

    pub fn poll_updates(&mut self) -> bool {
        let Some(rx) = &self.rx else {
            return false;
        };
        if let Ok(ev) = rx.try_recv() {
            self.is_loading = false;
            match ev {
                ServicesWorkerEvent::Snapshot {
                    docker_available,
                    containers,
                    compose_file,
                    remote_targets,
                    status,
                } => {
                    self.docker_available = docker_available;
                    self.containers = containers;
                    self.compose_file = compose_file;
                    self.remote_targets = remote_targets;
                    self.status_message = status;
                }
                ServicesWorkerEvent::Logs(text) => {
                    self.logs_text = text;
                }
            }
            self.rx = None;
            return true;
        }
        false
    }
}

fn probe_docker_containers() -> (bool, Vec<DockerContainerItem>) {
    let mut cmd = Command::new("docker");
    cmd.args([
        "ps",
        "-a",
        "--format",
        "{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Status}}\t{{.Ports}}",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(out) = cmd.output() else {
        return (false, Vec::new());
    };
    if !out.status.success() {
        return (false, Vec::new());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut items = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 4 {
            let status = parts[3].to_string();
            items.push(DockerContainerItem {
                id: parts[0].to_string(),
                name: parts[1].to_string(),
                image: parts[2].to_string(),
                running: status.starts_with("Up"),
                status,
                ports: parts.get(4).copied().unwrap_or("").to_string(),
            });
        }
    }
    (true, items)
}

pub fn discover_remote_targets(workspace_root: &Path) -> Vec<RemoteTargetItem> {
    let mut items = Vec::new();

    // 1) DevContainer 检测
    let devcontainer = workspace_root.join(".devcontainer").join("devcontainer.json");
    if devcontainer.is_file() {
        let name = fs::read_to_string(&devcontainer)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
            .unwrap_or_else(|| "Workspace DevContainer".to_string());
        items.push(RemoteTargetItem {
            kind: "DevContainer".to_string(),
            name,
            detail: devcontainer.display().to_string(),
            shell_command: "devcontainer open .".to_string(),
            open_path: Some(devcontainer),
        });
    }

    // 2) SSH Config (`~/.ssh/config`) 解析
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    if let Some(h) = home {
        let ssh_cfg = h.join(".ssh").join("config");
        if let Ok(content) = fs::read_to_string(&ssh_cfg) {
            for host in parse_ssh_config_hosts(&content) {
                items.push(RemoteTargetItem {
                    kind: "SSH".to_string(),
                    name: host.clone(),
                    detail: format!("ssh {host}"),
                    shell_command: format!("ssh {host}"),
                    open_path: None,
                });
            }
        }
    }

    // 3) Windows WSL 发行版检测
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("wsl.exe");
        cmd.args(["-l", "-q"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                let decoded = decode_utf16_or_utf8(&out.stdout);
                for line in decoded.lines() {
                    let distro = line.trim().trim_matches('\0');
                    if !distro.is_empty() {
                        items.push(RemoteTargetItem {
                            kind: "WSL".to_string(),
                            name: distro.to_string(),
                            detail: format!("\\\\wsl$\\{distro}"),
                            shell_command: format!("wsl.exe -d {distro}"),
                            open_path: Some(PathBuf::from(format!("\\\\wsl$\\{distro}"))),
                        });
                    }
                }
            }
        }
    }

    items
}

pub fn parse_ssh_config_hosts(content: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        if let Some(key) = parts.next() {
            if key.eq_ignore_ascii_case("Host") {
                for alias in parts {
                    if !alias.contains('*') && !alias.contains('?') && !hosts.contains(&alias.to_string()) {
                        hosts.push(alias.to_string());
                    }
                }
            }
        }
    }
    hosts
}

#[cfg(target_os = "windows")]
fn decode_utf16_or_utf8(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes.iter().skip(1).step_by(2).take(16).filter(|&&b| b == 0).count() > 4 {
        let u16s: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else {
        String::from_utf8_lossy(bytes).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn test_parse_http_file_and_execute_local_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}";
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let src = format!(
            "@base = http://{addr}\n\n### Health Check\nGET {{{{base}}}}/health\nAccept: application/json\n\n### Create\nPOST {{{{base}}}}/items\nContent-Type: application/json\n\n{{\"name\":\"ide\"}}\n"
        );
        let reqs = parse_http_file(&src);
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].name, "Health Check");
        assert_eq!(reqs[0].method, "GET");
        assert_eq!(reqs[0].url, format!("http://{addr}/health"));
        assert_eq!(reqs[1].body, "{\"name\":\"ide\"}");

        let resp = execute_http_request_blocking(&reqs[0]);
        assert_eq!(resp.status_code, 200);
        assert!(resp.body.contains("\"ok\": true"));
        let _ = server.join();
    }

    #[test]
    fn test_parse_ssh_config_hosts() {
        let cfg = "\n# dev servers\nHost prod-api staging\n  HostName 10.0.0.5\nHost *\n  ServerAliveInterval 60\n";
        let hosts = parse_ssh_config_hosts(cfg);
        assert_eq!(hosts, vec!["prod-api", "staging"]);
    }
}

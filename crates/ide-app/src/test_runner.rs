use ide_core::LanguageId;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Instant;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000 | 0x0000_0400;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestCaseStatus {
    Pending,
    Running,
    Passed,
    Failed,
    Ignored,
}

impl TestCaseStatus {
    pub fn badge(&self) -> &'static str {
        match self {
            Self::Pending => "○",
            Self::Running => "◐",
            Self::Passed => "✓",
            Self::Failed => "✕",
            Self::Ignored => "⊘",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestFilterMode {
    All,
    FailedOnly,
    PassedOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestFrameworkKind {
    Cargo,
    Pytest,
    GoTest,
    NodeTest,
    JavaGradle,
    JavaMaven,
}

impl TestFrameworkKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Cargo => "Cargo Test",
            Self::Pytest => "Pytest",
            Self::GoTest => "Go Test",
            Self::NodeTest => "Node / Vitest",
            Self::JavaGradle => "Gradle Test",
            Self::JavaMaven => "Maven Test",
        }
    }
}

#[derive(Debug, Clone)]
pub struct TestCaseRecord {
    pub id: String,
    pub suite: String,
    pub name: String,
    pub status: TestCaseStatus,
    pub duration_ms: Option<u64>,
    pub output_lines: Vec<String>,
    pub failure_location: Option<(PathBuf, usize)>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct TestSuiteGroup {
    pub name: String,
    pub expanded: bool,
    pub case_indices: Vec<usize>,
}

enum TestWorkerEvent {
    OutputLine(String),
    CaseResult {
        suite: String,
        name: String,
        status: TestCaseStatus,
        duration_ms: Option<u64>,
        failure_location: Option<(PathBuf, usize)>,
    },
    Finished {
        exit_code: Option<i32>,
        elapsed_ms: u64,
        error: Option<String>,
    },
}

/// 交互式测试运行器状态（支持 Cargo / Pytest / Go / Node / Maven / Gradle）
pub struct TestRunnerState {
    pub workspace_root: PathBuf,
    pub framework: TestFrameworkKind,
    pub is_running: bool,
    pub filter: TestFilterMode,
    pub cases: Vec<TestCaseRecord>,
    pub suites: Vec<TestSuiteGroup>,
    pub selected_case_idx: Option<usize>,
    pub raw_output: Vec<String>,
    pub last_elapsed_ms: u64,
    pub last_exit_code: Option<i32>,
    pub last_status_message: String,
    pub scroll_list: usize,
    pub scroll_output: usize,
    cancel_flag: Arc<AtomicBool>,
    event_rx: Option<mpsc::Receiver<TestWorkerEvent>>,
}

#[allow(dead_code)]
impl TestRunnerState {
    pub fn new(workspace_root: PathBuf) -> Self {
        let framework = detect_workspace_test_framework(&workspace_root);
        Self {
            workspace_root,
            framework,
            is_running: false,
            filter: TestFilterMode::All,
            cases: Vec::new(),
            suites: Vec::new(),
            selected_case_idx: None,
            raw_output: Vec::new(),
            last_elapsed_ms: 0,
            last_exit_code: None,
            last_status_message: String::new(),
            scroll_list: 0,
            scroll_output: 0,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            event_rx: None,
        }
    }

    pub fn set_workspace_root(&mut self, root: PathBuf) {
        self.stop();
        self.framework = detect_workspace_test_framework(&root);
        self.workspace_root = root;
        self.cases.clear();
        self.suites.clear();
        self.raw_output.clear();
        self.selected_case_idx = None;
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let mut passed = 0;
        let mut failed = 0;
        let mut ignored = 0;
        for c in &self.cases {
            match c.status {
                TestCaseStatus::Passed => passed += 1,
                TestCaseStatus::Failed => failed += 1,
                TestCaseStatus::Ignored => ignored += 1,
                _ => {}
            }
        }
        (passed, failed, ignored)
    }

    pub fn failed_test_names(&self) -> Vec<String> {
        self.cases
            .iter()
            .filter(|c| c.status == TestCaseStatus::Failed)
            .map(|c| c.name.clone())
            .collect()
    }

    pub fn stop(&mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.is_running = false;
    }

    pub fn run_all(&mut self, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.run_with_filter(None, wakeup);
    }

    pub fn rerun_failed(&mut self, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) -> bool {
        let failed = self.failed_test_names();
        if failed.is_empty() {
            return false;
        }
        self.run_with_filter(Some(failed), wakeup);
        true
    }

    pub fn run_single(
        &mut self,
        test_name: &str,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        self.run_with_filter(Some(vec![test_name.to_string()]), wakeup);
    }

    pub fn run_for_language_file(
        &mut self,
        lang: LanguageId,
        test_name: Option<String>,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        self.framework = match lang {
            LanguageId::Rust => TestFrameworkKind::Cargo,
            LanguageId::Python => TestFrameworkKind::Pytest,
            LanguageId::Go => TestFrameworkKind::GoTest,
            LanguageId::Java => {
                if self.workspace_root.join("pom.xml").is_file() {
                    TestFrameworkKind::JavaMaven
                } else {
                    TestFrameworkKind::JavaGradle
                }
            }
            LanguageId::TypeScript | LanguageId::JavaScript | LanguageId::Vue => {
                TestFrameworkKind::NodeTest
            }
            _ => detect_workspace_test_framework(&self.workspace_root),
        };
        let filter = test_name.map(|n| vec![n]);
        self.run_with_filter(filter, wakeup);
    }

    fn run_with_filter(
        &mut self,
        only_names: Option<Vec<String>>,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        self.stop();
        self.cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel_flag.clone();
        self.is_running = true;
        self.cases.clear();
        self.suites.clear();
        self.raw_output.clear();
        self.selected_case_idx = None;
        self.last_exit_code = None;
        self.scroll_list = 0;
        self.scroll_output = 0;

        let (cmd, args) = build_test_command(self.framework, only_names.as_deref());
        self.last_status_message = format!("Running: {} {}", cmd, args.join(" "));
        self.raw_output
            .push(format!("$ {} {}", cmd, args.join(" ")));

        let root = self.workspace_root.clone();
        let framework = self.framework;
        let (tx, rx) = mpsc::channel();
        self.event_rx = Some(rx);

        thread::spawn(move || {
            let started = Instant::now();
            let mut command = Command::new(&cmd);
            command
                .args(&args)
                .current_dir(&root)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(target_os = "windows")]
            {
                command.creation_flags(CREATE_NO_WINDOW);
            }

            let mut child = match command.spawn() {
                Ok(c) => c,
                Err(err) => {
                    let _ = tx.send(TestWorkerEvent::Finished {
                        exit_code: None,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        error: Some(format!("Failed to start `{cmd}`: {err}")),
                    });
                    if let Some(cb) = &wakeup {
                        cb();
                    }
                    return;
                }
            };

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let tx_err = tx.clone();
            let root_err = root.clone();
            let wakeup_err = wakeup.clone();
            let stderr_thread = stderr.map(|se| {
                thread::spawn(move || {
                    let reader = BufReader::new(se);
                    for line in reader.lines().map_while(Result::ok) {
                        let _ = tx_err.send(TestWorkerEvent::OutputLine(line.clone()));
                        if let Some(parsed) = parse_test_output_line(framework, &line, &root_err) {
                            let _ = tx_err.send(parsed);
                        }
                        if let Some(cb) = &wakeup_err {
                            cb();
                        }
                    }
                })
            });

            if let Some(so) = stdout {
                let reader = BufReader::new(so);
                for line in reader.lines().map_while(Result::ok) {
                    if cancel.load(Ordering::SeqCst) {
                        let _ = child.kill();
                        break;
                    }
                    let _ = tx.send(TestWorkerEvent::OutputLine(line.clone()));
                    if let Some(parsed) = parse_test_output_line(framework, &line, &root) {
                        let _ = tx.send(parsed);
                    }
                    if let Some(cb) = &wakeup {
                        cb();
                    }
                }
            }

            if let Some(h) = stderr_thread {
                let _ = h.join();
            }

            let status = child.wait().ok();
            let exit_code = status.and_then(|s| s.code());
            let _ = tx.send(TestWorkerEvent::Finished {
                exit_code,
                elapsed_ms: started.elapsed().as_millis() as u64,
                error: None,
            });
            if let Some(cb) = &wakeup {
                cb();
            }
        });
    }

    pub fn poll_updates(&mut self) -> bool {
        let mut pending = Vec::new();
        if let Some(rx) = &self.event_rx {
            while let Ok(ev) = rx.try_recv() {
                pending.push(ev);
            }
        }
        if pending.is_empty() {
            return false;
        }
        let changed = true;
        let mut finished = false;
        for ev in pending {
            match ev {
                TestWorkerEvent::OutputLine(line) => {
                    // 尝试从失败堆栈行关联回最后一个失败的测试用例
                    if let Some(loc) = extract_file_line_from_output(&line, &self.workspace_root) {
                        if let Some(last_failed) = self
                            .cases
                            .iter_mut()
                            .rev()
                            .find(|c| c.status == TestCaseStatus::Failed && c.failure_location.is_none())
                        {
                            last_failed.failure_location = Some(loc);
                        }
                    }
                    if let Some(last_case) = self.cases.last_mut() {
                        if last_case.output_lines.len() < 120 {
                            last_case.output_lines.push(line.clone());
                        }
                    }
                    if self.raw_output.len() < 4000 {
                        self.raw_output.push(line);
                    }
                }
                TestWorkerEvent::CaseResult {
                    suite,
                    name,
                    status,
                    duration_ms,
                    failure_location,
                } => {
                    let id = format!("{suite}::{name}");
                    if let Some(existing) = self.cases.iter_mut().find(|c| c.id == id) {
                        existing.status = status;
                        if duration_ms.is_some() {
                            existing.duration_ms = duration_ms;
                        }
                        if failure_location.is_some() {
                            existing.failure_location = failure_location;
                        }
                    } else {
                        self.cases.push(TestCaseRecord {
                            id,
                            suite,
                            name,
                            status,
                            duration_ms,
                            output_lines: Vec::new(),
                            failure_location,
                        });
                        if self.selected_case_idx.is_none() || status == TestCaseStatus::Failed {
                            self.selected_case_idx = Some(self.cases.len() - 1);
                        }
                    }
                    self.rebuild_suite_groups();
                }
                TestWorkerEvent::Finished {
                    exit_code,
                    elapsed_ms,
                    error,
                } => {
                    self.is_running = false;
                    self.last_elapsed_ms = elapsed_ms;
                    self.last_exit_code = exit_code;
                    if let Some(err) = error {
                        self.last_status_message = err.clone();
                        self.raw_output.push(err);
                    } else {
                        let (p, f, i) = self.counts();
                        self.last_status_message = format!(
                            "{} finished in {}ms — {} passed, {} failed, {} ignored (exit {:?})",
                            self.framework.label(),
                            elapsed_ms,
                            p,
                            f,
                            i,
                            exit_code
                        );
                    }
                    finished = true;
                }
            }
        }
        if finished {
            self.event_rx = None;
        }
        changed
    }

    pub fn visible_case_indices(&self) -> Vec<usize> {
        self.cases
            .iter()
            .enumerate()
            .filter_map(|(idx, c)| match self.filter {
                TestFilterMode::All => Some(idx),
                TestFilterMode::FailedOnly => (c.status == TestCaseStatus::Failed).then_some(idx),
                TestFilterMode::PassedOnly => (c.status == TestCaseStatus::Passed).then_some(idx),
            })
            .collect()
    }

    pub fn inject_synthetic_results(&mut self, results: Vec<TestCaseRecord>) {
        self.cases = results;
        self.rebuild_suite_groups();
        if !self.cases.is_empty() {
            self.selected_case_idx = Some(0);
        }
    }

    fn rebuild_suite_groups(&mut self) {
        let mut by_suite: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (idx, c) in self.cases.iter().enumerate() {
            by_suite.entry(c.suite.clone()).or_default().push(idx);
        }
        self.suites = by_suite
            .into_iter()
            .map(|(name, case_indices)| TestSuiteGroup {
                name,
                expanded: true,
                case_indices,
            })
            .collect();
    }
}

pub fn detect_workspace_test_framework(root: &Path) -> TestFrameworkKind {
    if root.join("Cargo.toml").is_file() {
        return TestFrameworkKind::Cargo;
    }
    if root.join("go.mod").is_file() {
        return TestFrameworkKind::GoTest;
    }
    if root.join("pom.xml").is_file() {
        return TestFrameworkKind::JavaMaven;
    }
    if root.join("build.gradle").is_file() || root.join("build.gradle.kts").is_file() {
        return TestFrameworkKind::JavaGradle;
    }
    if root.join("package.json").is_file() {
        return TestFrameworkKind::NodeTest;
    }
    if root.join("pyproject.toml").is_file()
        || root.join("pytest.ini").is_file()
        || root.join("tests").is_dir()
    {
        return TestFrameworkKind::Pytest;
    }
    TestFrameworkKind::Cargo
}

pub fn build_test_command(
    framework: TestFrameworkKind,
    only_names: Option<&[String]>,
) -> (String, Vec<String>) {
    match framework {
        TestFrameworkKind::Cargo => {
            let mut args = vec!["test".to_string()];
            if let Some(names) = only_names {
                if let Some(first) = names.first() {
                    args.push(first.clone());
                }
            }
            args.push("--".to_string());
            args.push("--nocapture".to_string());
            ("cargo".to_string(), args)
        }
        TestFrameworkKind::Pytest => {
            let mut args = vec!["-v".to_string()];
            if let Some(names) = only_names {
                if !names.is_empty() {
                    args.push("-k".to_string());
                    args.push(names.join(" or "));
                }
            }
            ("pytest".to_string(), args)
        }
        TestFrameworkKind::GoTest => {
            let mut args = vec!["test".to_string(), "-v".to_string()];
            if let Some(names) = only_names {
                if !names.is_empty() {
                    args.push("-run".to_string());
                    args.push(names.join("|"));
                }
            }
            args.push("./...".to_string());
            ("go".to_string(), args)
        }
        TestFrameworkKind::NodeTest => {
            let cmd = if cfg!(target_os = "windows") {
                "npm.cmd"
            } else {
                "npm"
            };
            (cmd.to_string(), vec!["test".to_string()])
        }
        TestFrameworkKind::JavaMaven => {
            let mut args = vec!["test".to_string()];
            if let Some(names) = only_names {
                if let Some(first) = names.first() {
                    args.push(format!("-Dtest={first}"));
                }
            }
            let cmd = if cfg!(target_os = "windows") {
                "mvn.cmd"
            } else {
                "mvn"
            };
            (cmd.to_string(), args)
        }
        TestFrameworkKind::JavaGradle => {
            let mut args = vec!["test".to_string()];
            if let Some(names) = only_names {
                for n in names {
                    args.push("--tests".to_string());
                    args.push(n.clone());
                }
            }
            let cmd = if cfg!(target_os = "windows") {
                "gradle.bat"
            } else {
                "gradle"
            };
            (cmd.to_string(), args)
        }
    }
}

fn parse_test_output_line(
    framework: TestFrameworkKind,
    line: &str,
    workspace_root: &Path,
) -> Option<TestWorkerEvent> {
    let trimmed = line.trim();
    match framework {
        TestFrameworkKind::Cargo => {
            // 格式: "test module::sub::my_test ... ok" / "FAILED" / "ignored"
            if let Some(rest) = trimmed.strip_prefix("test ") {
                let (full_name, status_part) = rest.split_once(" ... ")?;
                let status = if status_part.starts_with("ok") {
                    TestCaseStatus::Passed
                } else if status_part.starts_with("FAILED") {
                    TestCaseStatus::Failed
                } else if status_part.starts_with("ignored") {
                    TestCaseStatus::Ignored
                } else {
                    return None;
                };
                let (suite, name) = match full_name.rsplit_once("::") {
                    Some((s, n)) => (s.to_string(), n.to_string()),
                    None => ("root".to_string(), full_name.to_string()),
                };
                return Some(TestWorkerEvent::CaseResult {
                    suite,
                    name,
                    status,
                    duration_ms: None,
                    failure_location: None,
                });
            }
        }
        TestFrameworkKind::Pytest => {
            // 格式: "tests/test_app.py::test_login PASSED [ 50%]"
            if let Some((suite, rest)) = trimmed.split_once("::") {
                let mut parts = rest.split_whitespace();
                let name = parts.next()?.to_string();
                let state = parts.next()?;
                let status = match state {
                    "PASSED" => TestCaseStatus::Passed,
                    "FAILED" | "ERROR" => TestCaseStatus::Failed,
                    "SKIPPED" => TestCaseStatus::Ignored,
                    _ => return None,
                };
                return Some(TestWorkerEvent::CaseResult {
                    suite: suite.to_string(),
                    name,
                    status,
                    duration_ms: None,
                    failure_location: extract_file_line_from_output(trimmed, workspace_root),
                });
            }
        }
        TestFrameworkKind::GoTest => {
            // 格式: "--- PASS: TestAdd (0.00s)" / "--- FAIL: TestSub (0.01s)"
            if let Some(rest) = trimmed.strip_prefix("--- ") {
                let (status, tail) = if let Some(t) = rest.strip_prefix("PASS: ") {
                    (TestCaseStatus::Passed, t)
                } else if let Some(t) = rest.strip_prefix("FAIL: ") {
                    (TestCaseStatus::Failed, t)
                } else if let Some(t) = rest.strip_prefix("SKIP: ") {
                    (TestCaseStatus::Ignored, t)
                } else {
                    return None;
                };
                let name = tail.split_whitespace().next()?.to_string();
                return Some(TestWorkerEvent::CaseResult {
                    suite: "go".to_string(),
                    name,
                    status,
                    duration_ms: None,
                    failure_location: None,
                });
            }
        }
        TestFrameworkKind::NodeTest
        | TestFrameworkKind::JavaMaven
        | TestFrameworkKind::JavaGradle => {
            if let Some(rest) = trimmed.strip_prefix("✓ ").or_else(|| trimmed.strip_prefix("PASS ")) {
                return Some(TestWorkerEvent::CaseResult {
                    suite: framework.label().to_string(),
                    name: rest.trim().to_string(),
                    status: TestCaseStatus::Passed,
                    duration_ms: None,
                    failure_location: None,
                });
            }
            if let Some(rest) = trimmed.strip_prefix("✕ ").or_else(|| trimmed.strip_prefix("FAIL ")) {
                return Some(TestWorkerEvent::CaseResult {
                    suite: framework.label().to_string(),
                    name: rest.trim().to_string(),
                    status: TestCaseStatus::Failed,
                    duration_ms: None,
                    failure_location: extract_file_line_from_output(trimmed, workspace_root),
                });
            }
        }
    }
    None
}

/// 从测试失败堆栈行解析文件路径与 0-based 行号（支持 Rust `src/foo.rs:42:5`、Python `File "...", line 42`、JS/Go `foo.ts:12:3`）
pub fn extract_file_line_from_output(line: &str, workspace_root: &Path) -> Option<(PathBuf, usize)> {
    // 1) Python 堆栈: File "path/to/test.py", line 42
    if let Some(start) = line.find("File \"") {
        let rest = &line[start + 6..];
        if let Some(end_quote) = rest.find('"') {
            let raw_path = &rest[..end_quote];
            if let Some(line_pos) = rest.find("line ") {
                let digits: String = rest[line_pos + 5..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(line_1) = digits.parse::<usize>() {
                    let p = resolve_candidate_path(raw_path, workspace_root);
                    return Some((p, line_1.saturating_sub(1)));
                }
            }
        }
    }

    // 2) Rust / Go / TS / Java 常见 `path/file.ext:line[:col]`
    for token in line.split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',' || c == '\'') {
        let cleaned = token.trim_matches(|c| c == ',' || c == ';' || c == '"' || c == '`');
        if cleaned.len() < 4 || !cleaned.contains(':') {
            continue;
        }
        // 兼容 Windows 盘符 `D:\foo\bar.rs:12:3`
        let (path_part, line_part) = split_path_and_line_colon(cleaned)?;
        let ext_ok = [
            ".rs", ".ts", ".tsx", ".js", ".jsx", ".vue", ".py", ".go", ".java", ".kt", ".c",
            ".cpp", ".h", ".cs", ".dart",
        ]
        .iter()
        .any(|ext| path_part.ends_with(ext));
        if !ext_ok {
            continue;
        }
        if let Ok(line_1) = line_part.parse::<usize>() {
            if line_1 > 0 {
                let p = resolve_candidate_path(path_part, workspace_root);
                return Some((p, line_1.saturating_sub(1)));
            }
        }
    }
    None
}

fn split_path_and_line_colon(token: &str) -> Option<(&str, &str)> {
    let bytes = token.as_bytes();
    let search_start = if bytes.len() >= 2 && bytes[1] == b':' {
        2
    } else {
        0
    };
    let rel_colon = token[search_start..].find(':')?;
    let colon_idx = search_start + rel_colon;
    let path_part = &token[..colon_idx];
    let after = &token[colon_idx + 1..];
    let line_part = after.split(':').next()?;
    if line_part.chars().all(|c| c.is_ascii_digit()) && !line_part.is_empty() {
        Some((path_part, line_part))
    } else {
        None
    }
}

fn resolve_candidate_path(raw: &str, workspace_root: &Path) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else {
        workspace_root.join(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cargo_pytest_go_and_stack_trace_locations() {
        let root = PathBuf::from("D:/work/sample");
        let ev = parse_test_output_line(
            TestFrameworkKind::Cargo,
            "test auth::tests::login_works ... ok",
            &root,
        )
        .unwrap();
        match ev {
            TestWorkerEvent::CaseResult {
                suite,
                name,
                status,
                ..
            } => {
                assert_eq!(suite, "auth::tests");
                assert_eq!(name, "login_works");
                assert_eq!(status, TestCaseStatus::Passed);
            }
            _ => panic!("expected CaseResult"),
        }

        let py = parse_test_output_line(
            TestFrameworkKind::Pytest,
            "tests/test_api.py::test_timeout FAILED [100%]",
            &root,
        )
        .unwrap();
        match py {
            TestWorkerEvent::CaseResult { status, name, .. } => {
                assert_eq!(status, TestCaseStatus::Failed);
                assert_eq!(name, "test_timeout");
            }
            _ => panic!("expected CaseResult"),
        }

        let loc = extract_file_line_from_output(
            "thread 'main' panicked at crates/ide-app/src/main.rs:128:13:",
            &root,
        )
        .unwrap();
        assert_eq!(loc.0, root.join("crates/ide-app/src/main.rs"));
        assert_eq!(loc.1, 127);

        let py_loc = extract_file_line_from_output(
            "  File \"tests/test_api.py\", line 42, in test_timeout",
            &root,
        )
        .unwrap();
        assert_eq!(py_loc.0, root.join("tests/test_api.py"));
        assert_eq!(py_loc.1, 41);
    }
}

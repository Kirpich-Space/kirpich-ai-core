//! Переиспользуемый супервизор фоновых/серверных процессов для KAIC (чистый Rust + `libc`).
//!
//! Возможности:
//! - управление владельцем (`ProcessOwner::Task` / `ProcessOwner::Subagent`) и политикой удержания
//!   (`KillOnExit` vs `KeepAliveAfterVerified`);
//! - POSIX-группы процессов (`setsid`/`setpgid`) для гарантированной остановки всего дерева процессов;
//! - потоковое чтение stdout/stderr в ограниченный кольцевой буфер + опциональный лог-файл;
//! - автоматическое обнаружение loopback-порта из вывода процесса;
//! - проверки готовности (`TcpPort`, `HttpLoopback`, `StdoutPattern`), startup/inactivity таймауты;
//! - обобщённая классификация блокирующих foreground dev-server команд.

use crate::network::Cancel;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_LOG_RING_LINES: usize = 200;
const MAX_LINE_BYTES: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum ProcessOwner {
    Task(String),
    Subagent(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionPolicy {
    #[default]
    KillOnExit,
    KeepAliveAfterVerified,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReadinessProbe {
    #[default]
    None,
    TcpPort {
        port: u16,
    },
    HttpLoopback {
        port: u16,
        path: String,
    },
    StdoutPattern {
        pattern: String,
    },
}

#[derive(Clone, Debug)]
pub struct ManagedProcessSpec {
    pub id: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub owner: ProcessOwner,
    pub retention: RetentionPolicy,
    pub readiness: ReadinessProbe,
    pub startup_timeout: Duration,
    pub inactivity_timeout: Option<Duration>,
    pub log_file: Option<PathBuf>,
}

impl Default for ManagedProcessSpec {
    fn default() -> Self {
        Self {
            id: String::new(),
            program: String::new(),
            args: Vec::new(),
            cwd: PathBuf::from("."),
            owner: ProcessOwner::Task("default".into()),
            retention: RetentionPolicy::KillOnExit,
            readiness: ReadinessProbe::None,
            startup_timeout: Duration::from_secs(10),
            inactivity_timeout: None,
            log_file: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManagedProcessInfo {
    pub id: String,
    pub pid: u32,
    pub pgid: i32,
    pub discovered_port: Option<u16>,
    pub url: Option<String>,
    pub owner: ProcessOwner,
    pub retention: RetentionPolicy,
    pub running: bool,
    pub healthy: bool,
    pub started_epoch_secs: u64,
    pub last_activity_epoch_secs: u64,
    pub inactivity_timed_out: bool,
    pub stdout_tail: Vec<String>,
    pub stderr_tail: Vec<String>,
    pub log_file: Option<String>,
}

struct ProcessSharedLogs {
    stdout: VecDeque<String>,
    stderr: VecDeque<String>,
    discovered_port: Option<u16>,
    last_activity_epoch_secs: u64,
}

impl ProcessSharedLogs {
    fn new(now: u64) -> Self {
        Self {
            stdout: VecDeque::new(),
            stderr: VecDeque::new(),
            discovered_port: None,
            last_activity_epoch_secs: now,
        }
    }

    fn push_line(&mut self, is_stderr: bool, line: String) {
        let clipped = clip_bytes(&line, MAX_LINE_BYTES);
        if self.discovered_port.is_none() {
            self.discovered_port = discover_loopback_port(&clipped);
        }
        self.last_activity_epoch_secs = now_secs();
        let ring = if is_stderr {
            &mut self.stderr
        } else {
            &mut self.stdout
        };
        if ring.len() >= MAX_LOG_RING_LINES {
            ring.pop_front();
        }
        ring.push_back(clipped);
    }
}

struct ManagedEntry {
    id: String,
    pid: u32,
    pgid: i32,
    owner: ProcessOwner,
    retention: RetentionPolicy,
    readiness: ReadinessProbe,
    inactivity_timeout: Option<Duration>,
    started_epoch_secs: u64,
    log_file: Option<PathBuf>,
    child: Child,
    shared: Arc<Mutex<ProcessSharedLogs>>,
}

impl ManagedEntry {
    fn is_running(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(Some(_)) => false,
            Ok(None) => true,
            Err(_) => crate::platform::process_alive(self.pid),
        }
    }

    fn snapshot(&mut self) -> ManagedProcessInfo {
        let running = self.is_running();
        let now = now_secs();
        let (discovered_port, last_activity, stdout_tail, stderr_tail) = {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.discovered_port.or_else(|| match &self.readiness {
                    ReadinessProbe::TcpPort { port } => Some(*port),
                    ReadinessProbe::HttpLoopback { port, .. } => Some(*port),
                    _ => None,
                }),
                st.last_activity_epoch_secs,
                st.stdout.iter().cloned().rev().take(20).rev().collect(),
                st.stderr.iter().cloned().rev().take(20).rev().collect(),
            )
        };
        let inactivity_timed_out = running
            && self
                .inactivity_timeout
                .is_some_and(|t| now.saturating_sub(last_activity) >= t.as_secs().max(1));
        let healthy = running
            && !inactivity_timed_out
            && match &self.readiness {
                ReadinessProbe::None | ReadinessProbe::StdoutPattern { .. } => true,
                ReadinessProbe::TcpPort { port } => {
                    probe_tcp_port(*port, Duration::from_millis(250))
                }
                ReadinessProbe::HttpLoopback { port, path } => {
                    probe_http_loopback(*port, path, Duration::from_millis(400))
                }
            };
        let url = discovered_port.map(|p| format!("http://127.0.0.1:{p}/"));
        ManagedProcessInfo {
            id: self.id.clone(),
            pid: self.pid,
            pgid: self.pgid,
            discovered_port,
            url,
            owner: self.owner.clone(),
            retention: self.retention,
            running,
            healthy,
            started_epoch_secs: self.started_epoch_secs,
            last_activity_epoch_secs: last_activity,
            inactivity_timed_out,
            stdout_tail,
            stderr_tail,
            log_file: self.log_file.as_ref().map(|p| p.display().to_string()),
        }
    }
}

/// Супервизор управляемых процессов с автоматической очисткой `KillOnExit` при `Drop`.
#[derive(Clone, Default)]
pub struct ProcessSupervisor {
    entries: Arc<Mutex<HashMap<String, ManagedEntry>>>,
}

impl Drop for ProcessSupervisor {
    fn drop(&mut self) {
        // Очищаем процессы `KillOnExit`, только когда уходит последний владелец Arc.
        if Arc::strong_count(&self.entries) == 1 {
            self.cleanup_kill_on_exit();
        }
    }
}

impl ProcessSupervisor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn(&self, spec: ManagedProcessSpec, cancel: &Cancel) -> Result<ManagedProcessInfo> {
        if spec.id.trim().is_empty() {
            bail!("Идентификатор процесса супервизора не может быть пустым");
        }
        if spec.program.trim().is_empty() {
            bail!("Не указан исполняемый файл процесса");
        }
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .current_dir(&spec.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let keep_alive = spec.retention == RetentionPolicy::KeepAliveAfterVerified;
        unsafe {
            cmd.pre_exec(move || {
                if keep_alive {
                    if libc::setsid() < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                } else {
                    if libc::setpgid(0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    let _ = crate::platform::set_parent_death_signal();
                }
                Ok(())
            });
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Не удалось запустить процесс «{}»", spec.program))?;
        let pid = child.id();
        let pgid = pid as i32;
        let now = now_secs();
        let shared = Arc::new(Mutex::new(ProcessSharedLogs::new(now)));

        if let Some(log_path) = &spec.log_file
            && let Some(parent) = log_path.parent()
        {
            let _ = fs::create_dir_all(parent);
        }

        if let Some(stdout) = child.stdout.take() {
            spawn_log_reader(stdout, shared.clone(), spec.log_file.clone(), false);
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_log_reader(stderr, shared.clone(), spec.log_file.clone(), true);
        }

        let mut entry = ManagedEntry {
            id: spec.id.clone(),
            pid,
            pgid,
            owner: spec.owner,
            retention: spec.retention,
            readiness: spec.readiness.clone(),
            inactivity_timeout: spec.inactivity_timeout,
            started_epoch_secs: now,
            log_file: spec.log_file,
            child,
            shared,
        };

        let deadline = Instant::now() + spec.startup_timeout.max(Duration::from_millis(200));
        let ready = loop {
            if cancel.is_cancelled() {
                terminate_process_group(entry.pgid, Some(&mut entry.child));
                bail!("Запуск процесса «{}» отменён", entry.id);
            }
            if !entry.is_running() {
                let snap = entry.snapshot();
                bail!(
                    "Процесс «{}» (pid={}) завершился до готовности.\nstdout: {}\nstderr: {}",
                    entry.id,
                    entry.pid,
                    snap.stdout_tail.join(" | "),
                    snap.stderr_tail.join(" | ")
                );
            }
            let is_ready = match &spec.readiness {
                ReadinessProbe::None => true,
                ReadinessProbe::TcpPort { port } => {
                    probe_tcp_port(*port, Duration::from_millis(120))
                }
                ReadinessProbe::HttpLoopback { port, path } => {
                    probe_http_loopback(*port, path, Duration::from_millis(250))
                }
                ReadinessProbe::StdoutPattern { pattern } => {
                    let st = entry.shared.lock().unwrap_or_else(|e| e.into_inner());
                    st.stdout.iter().any(|l| l.contains(pattern))
                        || st.stderr.iter().any(|l| l.contains(pattern))
                }
            };
            if is_ready {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(50));
        };

        if !ready {
            let snap = entry.snapshot();
            terminate_process_group(entry.pgid, Some(&mut entry.child));
            bail!(
                "Таймаут ожидания готовности процесса «{}» (pid={}, {:?}).\nstdout: {}\nstderr: {}",
                entry.id,
                entry.pid,
                spec.startup_timeout,
                snap.stdout_tail.join(" | "),
                snap.stderr_tail.join(" | ")
            );
        }

        let info = entry.snapshot();
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut old) = map.remove(&spec.id) {
            terminate_process_group(old.pgid, Some(&mut old.child));
        }
        map.insert(spec.id, entry);
        Ok(info)
    }

    pub fn health_check(&self, id: &str) -> Result<ManagedProcessInfo> {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map
            .get_mut(id)
            .with_context(|| format!("Процесс «{id}» не найден в супервизоре"))?;
        Ok(entry.snapshot())
    }

    pub fn promote_retention(&self, id: &str, retention: RetentionPolicy) -> Result<()> {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map
            .get_mut(id)
            .with_context(|| format!("Процесс «{id}» не найден в супервизоре"))?;
        entry.retention = retention;
        Ok(())
    }

    pub fn stop(&self, id: &str) -> Result<bool> {
        let entry = {
            let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(id)
        };
        if let Some(mut e) = entry {
            terminate_process_group(e.pgid, Some(&mut e.child));
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn stop_by_owner(&self, owner: &ProcessOwner) -> usize {
        let removed: Vec<ManagedEntry> = {
            let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let ids: Vec<String> = map
                .iter()
                .filter(|(_, e)| &e.owner == owner)
                .map(|(k, _)| k.clone())
                .collect();
            ids.into_iter().filter_map(|id| map.remove(&id)).collect()
        };
        let count = removed.len();
        for mut e in removed {
            terminate_process_group(e.pgid, Some(&mut e.child));
        }
        count
    }

    pub fn reap_inactive(&self) -> Vec<String> {
        let timed_out_ids: Vec<String> = {
            let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            map.values_mut()
                .filter_map(|e| {
                    let s = e.snapshot();
                    s.inactivity_timed_out.then_some(s.id)
                })
                .collect()
        };
        for id in &timed_out_ids {
            let _ = self.stop(id);
        }
        timed_out_ids
    }

    pub fn cleanup_kill_on_exit(&self) -> usize {
        let to_stop: Vec<ManagedEntry> = {
            let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let ids: Vec<String> = map
                .iter()
                .filter(|(_, e)| e.retention == RetentionPolicy::KillOnExit)
                .map(|(k, _)| k.clone())
                .collect();
            ids.into_iter().filter_map(|id| map.remove(&id)).collect()
        };
        let n = to_stop.len();
        for mut e in to_stop {
            terminate_process_group(e.pgid, Some(&mut e.child));
        }
        n
    }

    pub fn list(&self) -> Vec<ManagedProcessInfo> {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.values_mut().map(ManagedEntry::snapshot).collect()
    }

    pub fn logs(&self, id: &str, tail_lines: usize) -> Result<String> {
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map
            .get(id)
            .with_context(|| format!("Процесс «{id}» не найден в супервизоре"))?;
        let st = entry.shared.lock().unwrap_or_else(|e| e.into_inner());
        let cap = tail_lines.clamp(1, MAX_LOG_RING_LINES);
        let mut out = Vec::new();
        for l in st.stdout.iter().rev().take(cap).rev() {
            out.push(format!("[stdout] {l}"));
        }
        for l in st.stderr.iter().rev().take(cap).rev() {
            out.push(format!("[stderr] {l}"));
        }
        Ok(out.join("\n"))
    }
}

fn spawn_log_reader<R: Read + Send + 'static>(
    stream: R,
    shared: Arc<Mutex<ProcessSharedLogs>>,
    log_file: Option<PathBuf>,
    is_stderr: bool,
) {
    std::thread::spawn(move || {
        let reader = BufReader::new(stream);
        let mut file =
            log_file.and_then(|p| OpenOptions::new().create(true).append(true).open(p).ok());
        for line in reader.lines().map_while(Result::ok) {
            if let Some(f) = file.as_mut() {
                let tag = if is_stderr { "ERR" } else { "OUT" };
                let _ = writeln!(f, "[{tag}] {line}");
            }
            if let Ok(mut st) = shared.lock() {
                st.push_line(is_stderr, line);
            }
        }
    });
}

/// Проверяет TCP-подключение на `127.0.0.1:<port>`.
pub fn probe_tcp_port(port: u16, timeout: Duration) -> bool {
    let Ok(addrs) = ("127.0.0.1", port).to_socket_addrs() else {
        return false;
    };
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return true;
        }
    }
    false
}

/// Проверяет HTTP-ответ на loopback (`127.0.0.1:<port>`).
pub fn probe_http_loopback(port: u16, path: &str, timeout: Duration) -> bool {
    let req_path = if path.trim().is_empty() {
        "/"
    } else if path.starts_with('/') {
        path
    } else {
        "/"
    };
    let Ok(addr) = format!("127.0.0.1:{port}").parse() else {
        return false;
    };
    let Ok(mut s) = TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    let req =
        format!("HEAD {req_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if s.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    s.read(&mut buf).unwrap_or(0) > 0
}

/// Гарантированно завершает POSIX-группу процессов (`SIGTERM`, затем `SIGKILL`).
pub fn terminate_process_group(pgid: i32, mut child: Option<&mut Child>) {
    if pgid <= 0 {
        return;
    }
    unsafe {
        libc::kill(-pgid, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_millis(1200);
    while Instant::now() < deadline {
        if let Some(c) = child.as_deref_mut() {
            if let Ok(Some(_)) = c.try_wait() {
                return;
            }
        } else if !crate::platform::process_alive(pgid as u32) {
            return;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
    if let Some(c) = child {
        let _ = c.wait();
    }
}

/// Извлекает loopback-порт из логов вида `http://127.0.0.1:5173/`, `localhost:8080`, `port 3000`.
pub fn discover_loopback_port(line: &str) -> Option<u16> {
    let lower = line.to_ascii_lowercase();
    for needle in ["127.0.0.1:", "localhost:", "[::1]:", "0.0.0.0:"] {
        if let Some(pos) = lower.find(needle) {
            let rest = &lower[pos + needle.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(port) = digits.parse::<u16>()
                && port >= 1024
            {
                return Some(port);
            }
        }
    }
    None
}

/// Обобщённая классификация долгоживущих foreground dev-серверов, которые нужно
/// запускать через `ProcessSupervisor` / `browser_check(serve_start)`, а не через `run_check`.
pub fn classify_long_running_server_command(
    program: &str,
    args: &[String],
) -> Option<&'static str> {
    let prog = program.trim().to_ascii_lowercase();
    let lower_args: Vec<String> = args.iter().map(|a| a.to_ascii_lowercase()).collect();
    if lower_args
        .iter()
        .any(|a| matches!(a.as_str(), "--help" | "-h" | "--version" | "-v"))
    {
        return None;
    }
    if matches!(prog.as_str(), "npm" | "pnpm" | "yarn") {
        let is_dev_script = lower_args
            .windows(2)
            .any(|w| w[0] == "run" && matches!(w[1].as_str(), "dev" | "preview" | "serve"));
        let is_start =
            lower_args.iter().any(|a| a == "start") && !lower_args.iter().any(|a| a == "build");
        if is_dev_script || is_start {
            return Some("node dev/preview server");
        }
    }
    if prog == "vite" && !lower_args.iter().any(|a| a == "build") {
        return Some("vite dev server");
    }
    if prog == "webpack-dev-server" {
        return Some("webpack dev server");
    }
    if prog == "next" && lower_args.first().map(String::as_str) == Some("dev") {
        return Some("next dev server");
    }
    if prog == "cargo" && lower_args.first().map(String::as_str) == Some("watch") {
        return Some("cargo watch loop");
    }
    if prog == "npx"
        && lower_args.iter().any(|a| {
            matches!(a.as_str(), "serve" | "http-server" | "webpack-dev-server")
                || (a == "vite" && !lower_args.iter().any(|x| x == "build"))
        })
    {
        return Some("npx static/dev server");
    }
    if matches!(prog.as_str(), "python" | "python3")
        && lower_args
            .windows(2)
            .any(|w| w[0] == "-m" && w[1] == "http.server")
    {
        return Some("python http.server");
    }
    if matches!(prog.as_str(), "bash" | "sh" | "/bin/bash" | "/bin/sh")
        && lower_args.len() >= 2
        && lower_args[0] == "-c"
    {
        let script = lower_args[1].trim();
        let backgrounded = script.ends_with('&') && !script.ends_with("&&");
        if backgrounded {
            return None;
        }
        if script.contains("npm run dev")
            || script.contains("npm run preview")
            || script.contains("pnpm dev")
            || script.contains("http.server")
            || script.contains("webpack-dev-server")
            || script.contains("next dev")
            || (script.contains("vite") && !script.contains("vite build"))
        {
            return Some("shell foreground dev server");
        }
    }
    None
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn clip_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_loopback_port_and_classifies_servers() {
        assert_eq!(
            discover_loopback_port("  ➜  Local:   http://localhost:5173/"),
            Some(5173)
        );
        assert_eq!(
            discover_loopback_port("Serving on 127.0.0.1:8765"),
            Some(8765)
        );
        assert_eq!(discover_loopback_port("no port here"), None);
        assert!(
            classify_long_running_server_command("npm", &["run".into(), "dev".into()]).is_some()
        );
        assert!(
            classify_long_running_server_command("npm", &["run".into(), "build".into()]).is_none()
        );
        assert!(classify_long_running_server_command("vite", &["build".into()]).is_none());
        assert!(classify_long_running_server_command("vite", &[]).is_some());
    }

    #[test]
    fn supervisor_spawns_waits_for_stdout_discovers_port_and_cleans_up_on_drop() {
        let sup = ProcessSupervisor::new();
        let pid_to_check;
        {
            let scoped = sup.clone();
            let info = scoped
                .spawn(
                    ManagedProcessSpec {
                        id: "test-srv".into(),
                        program: "sh".into(),
                        args: vec![
                            "-c".into(),
                            "echo 'listening on http://127.0.0.1:9123/'; sleep 30".into(),
                        ],
                        cwd: std::env::temp_dir(),
                        owner: ProcessOwner::Task("t1".into()),
                        retention: RetentionPolicy::KillOnExit,
                        readiness: ReadinessProbe::StdoutPattern {
                            pattern: "listening on".into(),
                        },
                        startup_timeout: Duration::from_secs(3),
                        inactivity_timeout: Some(Duration::from_secs(10)),
                        log_file: None,
                    },
                    &Cancel::default(),
                )
                .expect("spawn ok");
            assert!(info.running);
            assert_eq!(info.discovered_port, Some(9123));
            pid_to_check = info.pid;
            assert!(crate::platform::process_alive(pid_to_check));
            let logs = scoped.logs("test-srv", 10).unwrap();
            assert!(logs.contains("listening on http://127.0.0.1:9123/"));
        }
        // `sup` still holds Arc so KillOnExit stays alive until explicit stop or final drop.
        assert!(sup.stop("test-srv").unwrap());
        std::thread::sleep(Duration::from_millis(80));
        assert!(!crate::platform::process_alive(pid_to_check));
    }

    #[test]
    fn supervisor_startup_timeout_kills_process_tree() {
        let sup = ProcessSupervisor::new();
        let err = sup.spawn(
            ManagedProcessSpec {
                id: "never-ready".into(),
                program: "sh".into(),
                args: vec!["-c".into(), "sleep 30".into()],
                cwd: std::env::temp_dir(),
                owner: ProcessOwner::Subagent("sub-1".into()),
                retention: RetentionPolicy::KillOnExit,
                readiness: ReadinessProbe::StdoutPattern {
                    pattern: "READY_NOW".into(),
                },
                startup_timeout: Duration::from_millis(250),
                inactivity_timeout: None,
                log_file: None,
            },
            &Cancel::default(),
        );
        assert!(err.is_err());
        assert!(sup.list().is_empty());
    }

    #[test]
    fn supervisor_drop_kills_kill_on_exit_but_keeps_keep_alive() {
        let kept_pid;
        let killed_pid;
        {
            let sup = ProcessSupervisor::new();
            let k = sup
                .spawn(
                    ManagedProcessSpec {
                        id: "kill-me".into(),
                        program: "sleep".into(),
                        args: vec!["30".into()],
                        cwd: std::env::temp_dir(),
                        owner: ProcessOwner::Task("t".into()),
                        retention: RetentionPolicy::KillOnExit,
                        readiness: ReadinessProbe::None,
                        startup_timeout: Duration::from_secs(2),
                        inactivity_timeout: None,
                        log_file: None,
                    },
                    &Cancel::default(),
                )
                .unwrap();
            let keep = sup
                .spawn(
                    ManagedProcessSpec {
                        id: "keep-me".into(),
                        program: "sleep".into(),
                        args: vec!["30".into()],
                        cwd: std::env::temp_dir(),
                        owner: ProcessOwner::Task("t".into()),
                        retention: RetentionPolicy::KeepAliveAfterVerified,
                        readiness: ReadinessProbe::None,
                        startup_timeout: Duration::from_secs(2),
                        inactivity_timeout: None,
                        log_file: None,
                    },
                    &Cancel::default(),
                )
                .unwrap();
            killed_pid = k.pid;
            kept_pid = keep.pid;
        }
        std::thread::sleep(Duration::from_millis(80));
        assert!(!crate::platform::process_alive(killed_pid));
        assert!(crate::platform::process_alive(kept_pid));
        // Подчищаем тестовый keep-alive процесс.
        terminate_process_group(kept_pid as i32, None);
        std::thread::sleep(Duration::from_millis(80));
        assert!(!crate::platform::process_alive(kept_pid));
    }
}

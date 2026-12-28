//! Интеграционные тесты реального бинарника `kaic-studio tui` через настоящий POSIX PTY (`openpty` + `TIOCSWINSZ`).
//! Проверяет inline-архитектуру (без `\x1b[?1049h` alt-screen), нативный scrollback,
//! приветственную секцию с официальным знаком KAIC (без Кича), интерактивные меню команд и выбора модели,
//! реальное выполнение инструмента `apply_patch` с цветным diff, потоковый ответ с подсветкой синтаксиса,
//! сворачивание инструментов (`Ctrl+O`) и адаптацию при нескольких размерах терминала (`120×36`, `80×24`, `60×20`).
//! Все сетевые обращения идут строго на локальный loopback HTTP-мок (GPU не используется).

#![cfg(unix)]

use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::io::{FromRawFd, RawFd},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

struct PtySession {
    master_fd: RawFd,
    child: Child,
}

impl PtySession {
    fn spawn(
        cols: u16,
        rows: u16,
        workspace: &Path,
        data_dir: &Path,
        endpoint: &str,
        extra_env: &[(&str, &str)],
        extra_args: &[&str],
    ) -> Self {
        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        let mut ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        };
        assert_eq!(rc, 0, "openpty failed");

        unsafe {
            let flags = libc::fcntl(master, libc::F_GETFL);
            libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }

        let bin = env!("CARGO_BIN_EXE_kaic");
        let mut cmd = Command::new(bin);
        cmd.arg("tui")
            .arg("--workspace")
            .arg(workspace)
            .arg("--data-dir")
            .arg(data_dir)
            .arg("--provider")
            .arg("ollama")
            .arg("--endpoint")
            .arg(endpoint)
            .arg("--model")
            .arg("qwen2.5-coder:14b");
        for a in extra_args {
            cmd.arg(a);
        }

        cmd.env("TERM", "xterm-256color")
            .env("KAIC_LANG", "ru")
            .env("COLORTERM", "truecolor")
            .env_remove("NO_COLOR")
            .env_remove("KITTY_WINDOW_ID")
            .env_remove("TERM_PROGRAM")
            .env_remove("SSH_CONNECTION")
            .env_remove("SSH_TTY")
            .env_remove("TMUX")
            .env_remove("KAIC_TUI_GRAPHICS");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }

        let slave_in = unsafe { Stdio::from_raw_fd(libc::dup(slave)) };
        let slave_out = unsafe { Stdio::from_raw_fd(libc::dup(slave)) };
        let slave_err = unsafe { Stdio::from_raw_fd(libc::dup(slave)) };
        cmd.stdin(slave_in).stdout(slave_out).stderr(slave_err);

        unsafe {
            cmd.pre_exec(move || {
                libc::setsid();
                let _ = libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }

        let child = cmd.spawn().expect("spawn kaic tui in PTY");
        unsafe {
            libc::close(slave);
        }

        Self {
            master_fd: master,
            child,
        }
    }

    fn write_input(&self, bytes: &[u8]) {
        let mut written = 0usize;
        while written < bytes.len() {
            let n = unsafe {
                libc::write(
                    self.master_fd,
                    bytes[written..].as_ptr() as *const libc::c_void,
                    bytes.len() - written,
                )
            };
            if n > 0 {
                written += n as usize;
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn resize(&self, cols: u16, rows: u16) {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            libc::ioctl(self.master_fd, libc::TIOCSWINSZ, &ws);
        }
    }

    fn read_available(&self, dst: &mut Vec<u8>, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 4096];
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remain_ms = (deadline - now).as_millis().min(50) as i32;
            let mut pfd = libc::pollfd {
                fd: self.master_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, remain_ms) };
            if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
                let n = unsafe {
                    libc::read(
                        self.master_fd,
                        buf.as_mut_ptr() as *mut libc::c_void,
                        buf.len(),
                    )
                };
                if n > 0 {
                    dst.extend_from_slice(&buf[..n as usize]);
                } else {
                    break;
                }
            } else if rc > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR)) != 0 {
                break;
            }
        }
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status.code();
            }
            thread::sleep(Duration::from_millis(15));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        None
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        unsafe {
            libc::close(self.master_fd);
        }
    }
}

/// Лёгкий эмулятор основного экрана терминала + scrollback для точной проверки inline-отрисовки.
struct VirtualTerm {
    cols: usize,
    rows: usize,
    scrollback: Vec<String>,
    grid: Vec<Vec<char>>,
    cur_row: usize,
    cur_col: usize,
    saw_alt_screen: bool,
    raw_log: String,
    pending: Vec<u8>,
}

impl VirtualTerm {
    fn new(cols: u16, rows: u16) -> Self {
        let c = cols as usize;
        let r = rows as usize;
        Self {
            cols: c,
            rows: r,
            scrollback: Vec::new(),
            grid: vec![vec![' '; c]; r],
            cur_row: 0,
            cur_col: 0,
            saw_alt_screen: false,
            raw_log: String::new(),
            pending: Vec::new(),
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let new_c = cols as usize;
        let new_r = rows as usize;
        let mut new_grid = vec![vec![' '; new_c]; new_r];
        for r in 0..self.rows.min(new_r) {
            for c in 0..self.cols.min(new_c) {
                new_grid[r][c] = self.grid[r][c];
            }
        }
        self.cols = new_c;
        self.rows = new_r;
        self.grid = new_grid;
        self.cur_row = self.cur_row.min(new_r.saturating_sub(1));
        self.cur_col = self.cur_col.min(new_c.saturating_sub(1));
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.raw_log.push_str(&String::from_utf8_lossy(bytes));
        if self.raw_log.contains("\x1b[?1049h") || self.raw_log.contains("\x1b[?1049l") {
            self.saw_alt_screen = true;
        }
        self.pending.extend_from_slice(bytes);
        let data = std::mem::take(&mut self.pending);
        let mut i = 0usize;
        while i < data.len() {
            let b = data[i];
            if b == 0x1b {
                if i + 1 >= data.len() {
                    self.pending.extend_from_slice(&data[i..]);
                    break;
                }
                match data[i + 1] {
                    b'[' => {
                        let mut j = i + 2;
                        while j < data.len() && !(0x40..=0x7e).contains(&data[j]) {
                            j += 1;
                        }
                        if j >= data.len() {
                            self.pending.extend_from_slice(&data[i..]);
                            break;
                        }
                        let params = String::from_utf8_lossy(&data[i + 2..j]).to_string();
                        let final_b = data[j];
                        self.apply_csi(&params, final_b);
                        i = j + 1;
                        continue;
                    }
                    b']' | b'_' | b'P' => {
                        let mut j = i + 2;
                        let mut found = None;
                        while j < data.len() {
                            if data[j] == 0x07 {
                                found = Some(j + 1);
                                break;
                            }
                            if data[j] == 0x1b && j + 1 < data.len() && data[j + 1] == b'\\' {
                                found = Some(j + 2);
                                break;
                            }
                            j += 1;
                        }
                        if let Some(next_i) = found {
                            i = next_i;
                            continue;
                        } else {
                            self.pending.extend_from_slice(&data[i..]);
                            break;
                        }
                    }
                    _ => {
                        i += 2;
                        continue;
                    }
                }
            }
            if b == b'\r' {
                self.cur_col = 0;
                i += 1;
                continue;
            }
            if b == b'\n' {
                if self.cur_row + 1 < self.rows {
                    self.cur_row += 1;
                } else {
                    let evicted: String = self.grid.remove(0).into_iter().collect();
                    self.scrollback.push(evicted.trim_end().to_string());
                    self.grid.push(vec![' '; self.cols]);
                }
                i += 1;
                continue;
            }
            if b < 0x20 {
                i += 1;
                continue;
            }
            let seq_len = if b < 0x80 {
                1
            } else if b & 0xE0 == 0xC0 {
                2
            } else if b & 0xF0 == 0xE0 {
                3
            } else if b & 0xF8 == 0xF0 {
                4
            } else {
                i += 1;
                continue;
            };
            if i + seq_len > data.len() {
                self.pending.extend_from_slice(&data[i..]);
                break;
            }
            if let Ok(s) = std::str::from_utf8(&data[i..i + seq_len])
                && let Some(ch) = s.chars().next()
            {
                if self.cur_col < self.cols {
                    self.grid[self.cur_row][self.cur_col] = ch;
                    self.cur_col += 1;
                }
            }
            i += seq_len;
        }
    }

    fn apply_csi(&mut self, params: &str, final_b: u8) {
        let num = |default: usize| -> usize {
            params
                .split(';')
                .next()
                .and_then(|p| p.parse::<usize>().ok())
                .unwrap_or(default)
        };
        match final_b {
            b'A' => {
                let n = num(1).max(1);
                self.cur_row = self.cur_row.saturating_sub(n);
            }
            b'B' => {
                let n = num(1).max(1);
                self.cur_row = (self.cur_row + n).min(self.rows.saturating_sub(1));
            }
            b'H' | b'f' => {
                let mut parts = params.split(';');
                let r = parts
                    .next()
                    .and_then(|p| p.parse::<usize>().ok())
                    .unwrap_or(1)
                    .saturating_sub(1);
                let c = parts
                    .next()
                    .and_then(|p| p.parse::<usize>().ok())
                    .unwrap_or(1)
                    .saturating_sub(1);
                self.cur_row = r.min(self.rows.saturating_sub(1));
                self.cur_col = c.min(self.cols.saturating_sub(1));
            }
            b'J' => {
                let mode = num(0);
                if mode == 2 {
                    for row in &mut self.grid {
                        row.fill(' ');
                    }
                } else if mode == 0 {
                    for c in self.cur_col..self.cols {
                        self.grid[self.cur_row][c] = ' ';
                    }
                    for r in (self.cur_row + 1)..self.rows {
                        self.grid[r].fill(' ');
                    }
                }
            }
            b'K' => {
                let mode = num(0);
                if mode == 2 {
                    self.grid[self.cur_row].fill(' ');
                } else if mode == 0 {
                    for c in self.cur_col..self.cols {
                        self.grid[self.cur_row][c] = ' ';
                    }
                }
            }
            _ => {}
        }
    }

    fn visible_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .grid
            .iter()
            .map(|row| row.iter().collect::<String>().trim_end().to_string())
            .collect();
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines
    }

    fn full_lines(&self) -> Vec<String> {
        let mut all = self.scrollback.clone();
        all.extend(self.visible_lines());
        all
    }
}

fn spawn_mock_ollama() -> (String, Arc<AtomicBool>, thread::JoinHandle<()>) {
    spawn_mock_ollama_with_first_tool(None)
}

fn spawn_mock_ollama_with_first_tool(
    first_tool: Option<serde_json::Value>,
) -> (String, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock ollama");
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let turn_counter = Arc::new(AtomicUsize::new(0));

    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    handle_mock_ollama_conn(stream, &turn_counter, first_tool.as_ref());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    (format!("http://{addr}"), stop, handle)
}

fn handle_mock_ollama_conn(
    mut stream: TcpStream,
    turn_counter: &AtomicUsize,
    first_tool: Option<&serde_json::Value>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut req_buf = vec![0u8; 65536];
    let n = stream.read(&mut req_buf).unwrap_or(0);
    let req_head = String::from_utf8_lossy(&req_buf[..n]);

    // Живой опрос установленных моделей `GET /api/tags` (не расходует счётчик диалога)
    if req_head.starts_with("GET /api/tags") {
        let body = serde_json::json!({
            "models": [
                { "name": "qwen2.5-coder:14b", "size": 9_663_676_416u64 },
                { "name": "codestral:22b", "size": 14_495_514_624u64 }
            ]
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
        return;
    }

    let turn_idx = turn_counter.fetch_add(1, Ordering::SeqCst);

    let header = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.flush();

    let send_chunk = |s: &mut TcpStream, line: &str| {
        let payload = format!("{line}\n");
        let frame = format!("{:x}\r\n{payload}\r\n", payload.len());
        let _ = s.write_all(frame.as_bytes());
        let _ = s.flush();
    };

    if turn_idx == 0 {
        // Небольшая задержка (~220 мс), чтобы спиннер активности реально сделал несколько кадров
        thread::sleep(Duration::from_millis(220));
        let patch = "--- a/calc.rs\n+++ b/calc.rs\n@@ -1,3 +1,3 @@\n pub fn add(a: i32, b: i32) -> i32 {\n-    a - b\n+    a + b\n }\n";
        let tc_json = serde_json::json!({
            "message": {
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "function": {
                        "name": "apply_patch",
                        "arguments": { "patch": patch }
                    }
                }]
            },
            "done": false
        });
        let mut tc_json = tc_json;
        if let Some(tool) = first_tool {
            tc_json["message"]["tool_calls"][0]["function"] = tool.clone();
        }
        send_chunk(&mut stream, &tc_json.to_string());
        send_chunk(
            &mut stream,
            r#"{"message":{"role":"assistant","content":""},"done":true}"#,
        );
    } else if req_head.contains("APPROVE") && req_head.contains("UNVERIFIED") {
        send_chunk(
            &mut stream,
            r#"{"message":{"role":"assistant","content":"APPROVE"},"done":true}"#,
        );
    } else {
        let chunks = [
            "Исправил ошибку знака в `calc.rs`:\n\n",
            "```rust\npub fn add(a: i32, b: i32) -> i32 {\n",
            "    a + b\n}\n```\n",
            "Патч применён и проверен.",
        ];
        for part in chunks {
            thread::sleep(Duration::from_millis(25));
            let line = serde_json::json!({
                "message": { "role": "assistant", "content": part },
                "done": false
            });
            send_chunk(&mut stream, &line.to_string());
        }
        send_chunk(
            &mut stream,
            r#"{"message":{"role":"assistant","content":""},"done":true}"#,
        );
    }
    let _ = stream.write_all(b"0\r\n\r\n");
    let _ = stream.flush();
}

fn drain_until(pty: &PtySession, vt: &mut VirtualTerm, needle: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut chunk = Vec::new();
    while Instant::now() < deadline {
        chunk.clear();
        pty.read_available(&mut chunk, Duration::from_millis(40));
        if !chunk.is_empty() {
            vt.feed(&chunk);
        }
        let combined = vt.full_lines().join("\n");
        if combined.contains(needle) {
            // Догоняем остаток кадра
            chunk.clear();
            pty.read_available(&mut chunk, Duration::from_millis(80));
            if !chunk.is_empty() {
                vt.feed(&chunk);
            }
            return true;
        }
    }
    false
}

#[test]
fn provider_command_opens_searchable_picker_and_saves_selection() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let data = tmp.path().join("data");
    let (endpoint, stop, server) = spawn_mock_ollama();
    let mut pty = PtySession::spawn(60, 18, &workspace, &data, &endpoint, &[], &["--no-color"]);
    let mut vt = VirtualTerm::new(60, 18);
    assert!(drain_until(&pty, &mut vt, "❯", Duration::from_secs(5)));
    pty.write_input(b"/provider\r");
    assert!(drain_until(
        &pty,
        &mut vt,
        "Провайдеры",
        Duration::from_secs(3)
    ));
    assert!(vt.visible_lines().join("\n").contains("▸ ● Ollama"));
    assert!(
        !vt.full_lines()
            .join("\n")
            .contains("Облачные провайдеры моделей")
    );
    pty.write_input(b"deep");
    assert!(drain_until(
        &pty,
        &mut vt,
        "DeepSeek",
        Duration::from_secs(3)
    ));
    pty.write_input(b"\r");
    assert!(drain_until(
        &pty,
        &mut vt,
        "Провайдер: DeepSeek",
        Duration::from_secs(3)
    ));
    pty.write_input(b"/quit\r");
    assert_eq!(pty.wait_exit(Duration::from_secs(5)), Some(0));
    let prefs: serde_json::Value =
        serde_json::from_slice(&fs::read(data.join("tui-prefs.json")).unwrap()).unwrap();
    assert_eq!(prefs["last_endpoint"], "https://api.deepseek.com/v1");
    assert_eq!(prefs["last_model"], "");
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap();
}

#[test]
fn swarm_from_pty_keeps_child_read_only_and_shows_review() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    let data = tmp.path().join("data");
    fs::create_dir(&ws).unwrap();
    let (endpoint, stop, server) = spawn_mock_ollama_with_first_tool(Some(serde_json::json!({
        "name": "write_file", "arguments": {"path":"must_not_write.txt", "content":"no"}
    })));
    let mut pty = PtySession::spawn(120, 35, &ws, &data, &endpoint, &[], &["--no-color"]);
    let mut vt = VirtualTerm::new(120, 35);
    assert!(drain_until(&pty, &mut vt, "❯", Duration::from_secs(5)));
    pty.write_input(b"/swarm 3\r");
    assert!(drain_until(
        &pty,
        &mut vt,
        "3 агента",
        Duration::from_secs(4)
    ));
    pty.write_input(b"Review the fixture.\r");
    assert!(drain_until(
        &pty,
        &mut vt,
        "Патч применён и проверен.",
        Duration::from_secs(8)
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let saved = fs::read(data.join("state.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
        if saved.is_some_and(|s| s["chats"][0]["messages"][1]["state"] == "готов") {
            break;
        }
        pty.read_available(&mut Vec::new(), Duration::from_millis(40));
    }
    assert!(Instant::now() < deadline, "swarm result was not saved");
    pty.write_input(b"/agents\r");
    assert!(
        drain_until(&pty, &mut vt, "Подзадачи хода", Duration::from_secs(5)),
        "{}",
        vt.full_lines().join("\n")
    );
    assert!(drain_until(
        &pty,
        &mut vt,
        "#3 · Проверка результата",
        Duration::from_secs(4)
    ));
    pty.write_input(b"/quit\r");
    assert_eq!(pty.wait_exit(Duration::from_secs(5)), Some(0));
    assert!(!ws.join("must_not_write.txt").exists());
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(data.join("state.json")).unwrap()).unwrap();
    let workers = saved["chats"][0]["messages"][1]["subtasks"]
        .as_array()
        .unwrap();
    assert_eq!(workers.len(), 3);
    assert!(
        workers
            .iter()
            .all(|w| w["effective_policy"] == "read_only" && w["verified"] == false)
    );
    assert_eq!(workers[0]["title"], "Распределение работы");
    assert_eq!(workers[1]["title"], "Основной результат");
    assert_eq!(workers[2]["title"], "Проверка результата");
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap();
}

#[test]
fn esc_and_dinamic_off_cancel_active_action_with_distinct_preferences() {
    for (input, still_enabled) in [
        (b"\x1b".as_slice(), true),
        (b"/dinamic off\r".as_slice(), false),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("ws");
        let data = tmp.path().join("data");
        fs::create_dir_all(&workspace).unwrap();
        let (endpoint, stop, server) = spawn_mock_ollama_with_first_tool(Some(serde_json::json!({
            "name": "os_input",
            "arguments": {"action":"sleep", "ms": 10_000}
        })));
        let mut pty =
            PtySession::spawn(120, 32, &workspace, &data, &endpoint, &[], &["--no-color"]);
        let mut vt = VirtualTerm::new(120, 32);
        assert!(drain_until(&pty, &mut vt, "❯", Duration::from_secs(5)));
        pty.write_input(b"/dinamic on\r");
        assert!(drain_until(
            &pty,
            &mut vt,
            "Динамический режим включён",
            Duration::from_secs(5)
        ));
        pty.write_input(b"Run the fixture action\r");
        assert!(drain_until(
            &pty,
            &mut vt,
            "os_input",
            Duration::from_secs(5)
        ));
        pty.write_input(input);
        assert!(
            drain_until(
                &pty,
                &mut vt,
                "Остановлено во время инструмента",
                Duration::from_secs(3)
            ),
            "{}",
            vt.full_lines().join("\n")
        );
        pty.write_input(b"/quit\r");
        assert_eq!(pty.wait_exit(Duration::from_secs(5)), Some(0));
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(data.join("state.json")).unwrap()).unwrap();
        let prefs: serde_json::Value =
            serde_json::from_slice(&fs::read(data.join("tui-prefs.json")).unwrap()).unwrap();
        assert_eq!(saved["chats"][0]["messages"][1]["state"], "остановлено");
        assert_eq!(
            saved["chats"][0]["options"]["dynamic_interaction_enabled"],
            still_enabled
        );
        assert_eq!(prefs["dynamic_interaction"], still_enabled);
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }
}

#[test]
fn real_pty_inline_welcome_menus_tool_diff_and_scrollback_across_dimensions() {
    let (endpoint, stop_srv, srv_handle) = spawn_mock_ollama();

    // 1. Проверяем компактное приветствие и композер на трёх реальных размерах PTY: 120×36, 80×24, 60×20
    for (cols, rows) in [(120u16, 36u16), (80, 24), (60, 20)] {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let data = tmp.path().join("data");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&data).unwrap();

        let mut pty = PtySession::spawn(cols, rows, &ws, &data, &endpoint, &[], &[]);
        let mut vt = VirtualTerm::new(cols, rows);
        assert!(
            drain_until(&pty, &mut vt, "❯", Duration::from_secs(5)),
            "PTY {cols}x{rows} did not render welcome + composer; got:\n{}",
            vt.visible_lines().join("\n")
        );

        let vis = vt.visible_lines();
        let joined = vis.join("\n");
        println!(
            "\n=== PTY CAPTURE WELCOME ({cols}x{rows}) ===\n{joined}\n=========================================="
        );

        assert!(!vt.saw_alt_screen, "TUI must NOT enter alt-screen (?1049h)");
        assert_eq!(
            joined.matches("KAIC").count(),
            1,
            "KAIC label must appear exactly once in {cols}x{rows}"
        );
        assert!(
            !joined.to_lowercase().contains("кич") && !joined.to_lowercase().contains("kich"),
            "Kich must be completely absent from TUI"
        );
        assert!(
            !joined.contains("f:rw") && !joined.contains("[DYN:OFF]") && !joined.contains("ctx:—"),
            "Cryptic abbreviations must not appear"
        );
        // Компактная секция вверху: композер ❯ должен быть в первых 12 строках (никакого вертикального центрирования!)
        let composer_row = vis
            .iter()
            .position(|l| l.contains('❯'))
            .expect("composer line missing");
        assert!(
            composer_row <= 10,
            "Composer row {composer_row} too low on {cols}x{rows}; expected compact top layout"
        );
        // Официальный акцент kiln-500 (#D2602C -> 210;96;44) присутствует в сыром выводе
        assert!(vt.raw_log.contains("210;96;44"));
        assert!(
            !vt.raw_log.contains("95;194;176") && !vt.raw_log.contains("143;180;242"),
            "Синие и голубые оттенки не должны появляться в выводе PTY"
        );

        // Проверяем чистый выход по /quit
        pty.write_input(b"/quit\r");
        let code = pty.wait_exit(Duration::from_secs(5));
        assert_eq!(
            code,
            Some(0),
            "kaic-studio tui did not exit cleanly on /quit"
        );
    }

    // 2. Полный интерактивный сценарий в PTY 100×30:
    //    - Меню slash-команд (`/`)
    //    - Интерактивное меню выбора модели (`/model` -> фильтрация -> выбор -> Esc/Enter)
    //    - Реальный диалог с задержкой (спиннер) + инструмент `apply_patch` + цветной diff + подсветка Rust + `Ctrl+O` + resize (72×22) + `/quit`
    {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let data = tmp.path().join("data");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(
            ws.join("calc.rs"),
            "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
        )
        .unwrap();

        let mut pty = PtySession::spawn(100, 30, &ws, &data, &endpoint, &[], &[]);
        let mut vt = VirtualTerm::new(100, 30);
        assert!(drain_until(&pty, &mut vt, "❯", Duration::from_secs(5)));

        // A. Открываем меню slash-команд `/`
        pty.write_input(b"/");
        assert!(drain_until(&pty, &mut vt, "/model", Duration::from_secs(3)));
        let slash_snap = vt.visible_lines().join("\n");
        println!(
            "\n=== PTY CAPTURE SLASH MENU (100x30) ===\n{slash_snap}\n========================================"
        );
        assert!(slash_snap.contains("/theme"));
        assert!(slash_snap.contains("/config"));

        // B. Нажимаем Enter (выбран первый пункт `/model`) -> открывается интерактивное меню выбора модели с вкладками и live Ollama!
        pty.write_input(b"\r");
        assert!(drain_until(
            &pty,
            &mut vt,
            "Ollama live: 2",
            Duration::from_secs(3)
        ));
        let picker_snap = vt.visible_lines().join("\n");
        println!(
            "\n=== PTY CAPTURE MODEL PICKER (100x30) ===\n{picker_snap}\n=========================================="
        );
        assert!(picker_snap.contains("qwen2.5-coder:14b"));
        assert!(picker_snap.contains("codestral:22b"));
        assert!(picker_snap.contains("★ Избранное"));
        // Нажимаем Enter — подтверждаем текущую модель `qwen2.5-coder:14b`
        pty.write_input(b"\r");
        assert!(drain_until(
            &pty,
            &mut vt,
            "Активна модель: qwen2.5-coder:14b",
            Duration::from_secs(3)
        ));

        // B2. Открываем интерактивный выбор тем (Ctrl+G = 0x07), проверяем live-предпросмотр и закрываем Esc
        pty.write_input(&[0x07]);
        assert!(drain_until(
            &pty,
            &mut vt,
            "Выбор темы",
            Duration::from_secs(3)
        ));
        let theme_snap = vt.visible_lines().join("\n");
        println!(
            "\n=== PTY CAPTURE THEME PICKER (100x30) ===\n{theme_snap}\n=========================================="
        );
        assert!(theme_snap.contains("Carbon"));
        assert!(theme_snap.contains("Bone"));
        assert!(theme_snap.contains("Kiln Ember"));
        assert!(theme_snap.contains("Ceramic"));
        pty.write_input(b"\x1b");
        assert!(drain_until(&pty, &mut vt, "❯", Duration::from_secs(3)));

        // B3. Открываем интерактивный центр настроек (Ctrl+S = 0x13) и закрываем Esc
        pty.write_input(&[0x13]);
        assert!(drain_until(
            &pty,
            &mut vt,
            "Настройки сессии",
            Duration::from_secs(3)
        ));
        let config_snap = vt.visible_lines().join("\n");
        println!(
            "\n=== PTY CAPTURE CONFIG MENU (100x30) ===\n{config_snap}\n========================================="
        );
        assert!(config_snap.contains("Стиль логотипа"));
        assert!(config_snap.contains("Окно контекста"));
        pty.write_input(b"\x1b");
        assert!(drain_until(&pty, &mut vt, "❯", Duration::from_secs(3)));

        // C. Отправляем реальную задачу агенту -> mock вызывает `apply_patch` -> проверяем diff, код и файл на диске!
        pty.write_input("Исправь calc.rs\r".as_bytes());
        assert!(
            drain_until(
                &pty,
                &mut vt,
                "Патч применён и проверен.",
                Duration::from_secs(10)
            ),
            "Agent turn did not complete in PTY; got:\n{}",
            vt.full_lines().join("\n")
        );

        let conv_snap = vt.full_lines().join("\n");
        println!(
            "\n=== PTY CAPTURE CONVERSATION + TOOL + DIFF (100x30) ===\n{conv_snap}\n========================================================"
        );

        // Проверяем: реальный файл на диске исправлен, diff и Rust-блок отображены, спиннер прокрутился!
        let patched_file = fs::read_to_string(ws.join("calc.rs")).unwrap();
        assert!(patched_file.contains("a + b"));
        assert!(conv_snap.contains("apply_patch"));
        assert!(conv_snap.contains("-    a - b"));
        assert!(conv_snap.contains("+    a + b"));
        assert!(conv_snap.contains("┌─ rust"));
        assert!(
            vt.raw_log.contains("93;181;122"),
            "Expected signal-ok green diff"
        );
        assert!(
            vt.raw_log.contains("242;100;95"),
            "Expected signal-error red diff"
        );
        assert!(
            ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]
                .iter()
                .any(|sp| vt.raw_log.contains(sp)),
            "Expected smooth Braille activity spinner in raw PTY stream"
        );

        // D. Проверяем сворачивание блока инструмента по Ctrl+O (`0x0f`)
        pty.write_input(&[0x0f]);
        assert!(
            drain_until(&pty, &mut vt, "▸ ✓ apply_patch", Duration::from_secs(3)),
            "Ctrl+O did not collapse apply_patch tool block; visible:\n{}",
            vt.visible_lines().join("\n")
        );

        // E. Динамическое изменение размера PTY (`TIOCSWINSZ` -> `SIGWINCH`: 72×22)
        pty.resize(72, 22);
        vt.resize(72, 22);
        let mut after_resize = Vec::new();
        pty.read_available(&mut after_resize, Duration::from_millis(250));
        vt.feed(&after_resize);
        assert!(vt.visible_lines().iter().any(|l| l.contains('❯')));

        // F. Чистый выход по `/quit` — диалог остаётся в нативном scrollback, alt-screen не включался!
        pty.write_input(b"/quit\r");
        let mut tail = Vec::new();
        pty.read_available(&mut tail, Duration::from_millis(300));
        vt.feed(&tail);
        let code = pty.wait_exit(Duration::from_secs(5));
        assert_eq!(code, Some(0));
        assert!(!vt.saw_alt_screen);
        let final_scrollback = vt.full_lines().join("\n");
        assert!(final_scrollback.contains("KAIC"));
        assert!(final_scrollback.contains("Патч применён и проверен."));
    }

    // 3. Проверяем graceful fallback для --no-color (голый TTY) и графических протоколов (Kitty)
    {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let data = tmp.path().join("data");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&data).unwrap();

        let mut pty_plain = PtySession::spawn(80, 24, &ws, &data, &endpoint, &[], &["--no-color"]);
        let mut vt_plain = VirtualTerm::new(80, 24);
        assert!(drain_until(
            &pty_plain,
            &mut vt_plain,
            "[▸▸▸] KAIC",
            Duration::from_secs(5)
        ));
        pty_plain.write_input(b"/quit\r");
        assert_eq!(pty_plain.wait_exit(Duration::from_secs(5)), Some(0));
        assert!(!vt_plain.saw_alt_screen);

        let mut pty_kitty = PtySession::spawn(
            90,
            24,
            &ws,
            &data,
            &endpoint,
            &[("KAIC_TUI_GRAPHICS", "kitty")],
            &[],
        );
        let mut vt_kitty = VirtualTerm::new(90, 24);
        assert!(drain_until(
            &pty_kitty,
            &mut vt_kitty,
            "❯",
            Duration::from_secs(5)
        ));
        assert!(vt_kitty.raw_log.contains("\x1b_Ga=T,f=100"));
        pty_kitty.write_input(b"/quit\r");
        assert_eq!(pty_kitty.wait_exit(Duration::from_secs(5)), Some(0));
    }

    stop_srv.store(true, Ordering::Relaxed);
    let _ = srv_handle.join();
}

#[test]
fn console_profiles_fit_short_windows_and_use_supported_controls() {
    for profile in [
        "linux", "cons25", "cons25-m", "wsvt25", "wsvt25m", "vt100", "vt220",
    ] {
        check_console_profile(profile);
    }
}

fn check_console_profile(profile: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("ws");
    let data = tmp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&data).unwrap();
    let mut pty = PtySession::spawn(
        36,
        8,
        &workspace,
        &data,
        "http://127.0.0.1:9",
        &[("TERM", profile), ("KAIC_TUI_GRAPHICS", "kitty")],
        &[],
    );
    let mut vt = VirtualTerm::new(36, 8);
    assert!(drain_until(&pty, &mut vt, "Запрос", Duration::from_secs(5)));
    assert!(
        !vt.raw_log.contains("\x1b_G"),
        "{profile} received Kitty graphics"
    );
    assert!(
        !vt.raw_log.contains("38;2;"),
        "{profile} received truecolor"
    );
    assert!(
        !vt.raw_log.contains('╭'),
        "Console chrome needs simple borders"
    );

    assert!(
        !vt.raw_log.contains("\x1b[?2004"),
        "{profile} enabled bracketed paste"
    );
    if matches!(profile, "cons25" | "cons25-m" | "vt100" | "vt220") {
        assert!(
            !vt.raw_log.contains("\x1b[?25l"),
            "{profile} sent a cursor mode"
        );
    }

    pty.write_input(b"\x13"); // Ctrl+S
    assert!(
        drain_until(
            &pty,
            &mut vt,
            "> Модель и провайдер",
            Duration::from_secs(3)
        ),
        "{}",
        vt.visible_lines().join("\n")
    );
    pty.write_input(b"\x1b[A"); // wraps from the first to last option
    assert!(
        drain_until(&pty, &mut vt, "> Динамический", Duration::from_secs(3)),
        "{}",
        vt.visible_lines().join("\n")
    );

    pty.write_input(b"\x1b");
    assert!(drain_until(&pty, &mut vt, "Запрос", Duration::from_secs(3)));
    if profile.starts_with("cons25") {
        pty.write_input(b"abc\x1b[D\x7f");
        assert!(drain_until(&pty, &mut vt, "ab|", Duration::from_secs(3)));
        pty.write_input(b"\x08");
        assert!(drain_until(&pty, &mut vt, "> a|", Duration::from_secs(3)));
        pty.write_input(b"\x1b");
        assert!(drain_until(
            &pty,
            &mut vt,
            "Введите",
            Duration::from_secs(3)
        ));
    }
    pty.write_input(b"/quit\r");
    assert_eq!(pty.wait_exit(Duration::from_secs(5)), Some(0));
    assert!(!vt.saw_alt_screen);
}

#[test]
fn multiline_composer_keeps_cursor_in_view_when_editing_first_line() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("ws");
    let data = tmp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&data).unwrap();
    let mut pty = PtySession::spawn(38, 9, &workspace, &data, "http://127.0.0.1:9", &[], &[]);
    let mut vt = VirtualTerm::new(38, 9);
    assert!(drain_until(&pty, &mut vt, "❯", Duration::from_secs(5)));
    let draft =
        "first-row\nline-two\nline-three\nline-four\nline-five\nline-six\nline-seven\nlast-row";
    pty.write_input(format!("\x1b[200~{draft}\x1b[201~").as_bytes());
    assert!(drain_until(
        &pty,
        &mut vt,
        "last-row",
        Duration::from_secs(3)
    ));
    pty.write_input("\x1b[D".repeat(draft.len() - "first-row".len()).as_bytes());
    assert!(
        drain_until(&pty, &mut vt, "first-row▏", Duration::from_secs(3)),
        "{}",
        vt.visible_lines().join("\n")
    );
    assert!(
        vt.visible_lines()
            .iter()
            .any(|line| line.contains("Запрос"))
    );
    pty.write_input(b"\x1b"); // clear draft
    std::thread::sleep(Duration::from_millis(95));
    pty.write_input(b"/quit\r");
    assert_eq!(pty.wait_exit(Duration::from_secs(5)), Some(0));
}

#[test]
fn dumb_terminal_runs_line_commands_without_screen_control() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("ws");
    let data = tmp.path().join("data");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&data).unwrap();
    let mut pty = PtySession::spawn(
        36,
        8,
        &workspace,
        &data,
        "http://127.0.0.1:9",
        &[("TERM", "dumb")],
        &[],
    );
    let mut vt = VirtualTerm::new(36, 8);
    pty.write_input("/memory list\n".as_bytes());
    assert!(drain_until(
        &pty,
        &mut vt,
        "Заметок не найдено.",
        Duration::from_secs(3)
    ));
    assert!(!vt.raw_log.contains('\x1b'), "{}", vt.raw_log);
    pty.write_input(b"/quit\n");
    assert_eq!(pty.wait_exit(Duration::from_secs(5)), Some(0));
}

#[test]
fn subscription_connect_does_not_echo_or_save_cancelled_go_key() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir(&ws).unwrap();
    let data = tmp.path().join("data");
    let (endpoint, stop, server) = spawn_mock_ollama();
    let mut pty = PtySession::spawn(100, 30, &ws, &data, &endpoint, &[], &["--no-color"]);
    let mut vt = VirtualTerm::new(100, 30);
    let timeout = Duration::from_secs(5);
    assert!(drain_until(&pty, &mut vt, "❯", timeout));
    pty.write_input(b"/subscriptions connect go\r");
    assert!(drain_until(&pty, &mut vt, "скрытом поле", timeout));
    pty.write_input(b"\x1b[200~fixture-private-key-pty\x1b[201~");
    let mut bytes = Vec::new();
    pty.read_available(&mut bytes, Duration::from_millis(180));
    assert!(!String::from_utf8_lossy(&bytes).contains("fixture-private-key"));
    vt.feed(&bytes);
    pty.write_input(b"\x1b");
    thread::sleep(Duration::from_millis(150));
    pty.write_input(b"/subscriptions status go\r");
    assert!(drain_until(&pty, &mut vt, "Нужен персональный", timeout));
    assert!(!vt.full_lines().join("\n").contains("fixture-private-key"));
    pty.write_input(b"/quit\r");
    assert_eq!(pty.wait_exit(timeout), Some(0));
    assert!(!data.join("subscription-go.json").exists());
    for name in ["state.json", "tui-prefs.json"] {
        let saved = fs::read_to_string(data.join(name)).unwrap_or_default();
        assert!(!saved.contains("fixture-private-key"));
    }
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap();
}

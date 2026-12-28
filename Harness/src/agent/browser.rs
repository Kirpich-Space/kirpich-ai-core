//! Нативная браузерная проверка KAIC (`browser_check`) на чистом Rust без новых зависимостей:
//! - Loopback-only HTTP-сервер статики (`kaic serve-static`, откреплённый, с безопасной проверкой пути).
//! - Firefox WebDriver BiDi клиент (RFC 6455 WebSocket поверх `TcpStream`):
//!   загрузка страницы, перехват `console.error` / `console.warn` / uncaught JS exceptions,
//!   инспекция WebGL/canvas, замер FPS, тест перетаскивания камеры и колеса мыши,
//!   проверка слайдеров/управления, тест изменения размера окна и реальные PNG-скриншоты.
//! - Снятие пиксельных метрик скриншота (обнаружение пустого/чёрного/одноцветного кадра).
//! - Безопасное открытие готовой loopback-страницы пользователю (`xdg-open`).

use super::policy::WorkspaceGuard;
use super::providers::find_in_path;
use super::vision::{compute_frame_thumb, frame_diff_percent};
use crate::network::Cancel;
use anyhow::{Context, Result, bail};
use image::{DynamicImage, ImageFormat, imageops::FilterType};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream, ToSocketAddrs},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use url::Url;

const MAX_VLM_SCREENSHOT_DIM: u32 = 1280;
const DEV_SERVERS_REL: &str = ".kaic/dev-servers.json";
const BROWSER_SHOTS_REL: &str = ".kaic/browser-checks";
const MAX_STATIC_LOG_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DevServerRecord {
    pub id: String,
    pub pid: u32,
    pub port: u16,
    pub url: String,
    pub dir: String,
    pub started_epoch_secs: u64,
    #[serde(default)]
    pub log_file: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PixelStats {
    pub width: u32,
    pub height: u32,
    pub mean_luma: f32,
    pub luma_std: f32,
    pub non_black_pct: f32,
    pub bright_pct: f32,
    pub warm_pct: f32,
    pub looks_blank: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CanvasRect {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CanvasVisualDiagnostics {
    pub css_rect: (f32, f32, f32, f32),
    pub backing_size: (u32, u32),
    pub dpr: f32,
    pub css_opacity: f32,
    pub css_visible: bool,
    pub offscreen: bool,
    pub transparent_or_hidden: bool,
    pub incorrect_size: bool,
    pub mean_luma: f32,
    pub luma_std: f32,
    pub p05_luma: f32,
    pub p50_luma: f32,
    pub p95_luma: f32,
    pub p99_luma: f32,
    pub dynamic_range: f32,
    pub spatial_gradient_mean: f32,
    pub non_black_pct: f32,
    pub bright_pct: f32,
    pub very_bright_pct: f32,
    #[serde(default)]
    pub clipped_white_pct: f32,
    pub warm_pct: f32,
    pub saturated_pct: f32,
    pub center_mean_luma: f32,
    pub center_dark_pct: f32,
    pub inner_ring_mean_luma: f32,
    pub inner_ring_p95_luma: f32,
    pub inner_ring_bright_pct: f32,
    pub outer_mean_luma: f32,
    pub outer_p95_luma: f32,
    pub center_to_ring_contrast: f32,
    pub uniform_color: bool,
    pub dark_scene_valid: bool,
    pub looks_blank: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas_drag_diff_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas_wheel_diff_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas_control_diff_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_control_diff_pct: Option<f32>,
    #[serde(default)]
    pub ui_only_activity_detected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas_screenshot_rel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas_vlm_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostic_notes: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResizeCheck {
    pub width: u32,
    pub height: u32,
    pub inner_width: u32,
    pub inner_height: u32,
    pub scroll_width: u32,
    pub horizontal_overflow: bool,
    pub canvas_width: f32,
    pub canvas_height: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas_looks_blank: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas_diff_after_resize_pct: Option<f32>,
    pub screenshot_rel: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrowserInspectReport {
    pub ok: bool,
    pub url: String,
    pub title: String,
    pub ready_state: String,
    pub console_errors: Vec<String>,
    pub console_warnings: Vec<String>,
    #[serde(default)]
    pub console_logs: Vec<String>,
    pub js_errors: Vec<String>,
    #[serde(default)]
    pub network_errors: Vec<String>,
    #[serde(default)]
    pub server_log_tail: Vec<String>,
    pub issues: Vec<String>,
    pub canvas_count: usize,
    #[serde(default)]
    pub root_html_len: Option<usize>,
    #[serde(default)]
    pub canvas_backing_size: Option<(u32, u32)>,
    pub webgl_version: Option<String>,
    pub webgl_renderer: Option<String>,
    pub fps_measured: Option<f64>,
    pub drag_diff_pct: Option<f32>,
    pub wheel_diff_pct: Option<f32>,
    pub control_diff_pct: Option<f32>,
    pub controls_found: usize,
    pub body_text_sample: String,
    pub pixel_stats: Option<PixelStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas_diagnostics: Option<CanvasVisualDiagnostics>,
    pub resize_checks: Vec<ResizeCheck>,
    pub screenshot_rel: Option<String>,
    pub screenshot_vlm_path: Option<PathBuf>,
    pub summary_ru: String,
}

/// Проверяет, что URL строго указывает на loopback (`http://127.0.0.1`, `http://localhost`, `http://[::1]`).
pub fn validate_loopback_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw.trim()).with_context(|| format!("Некорректный URL: {raw}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!(
            "browser_check разрешает только http/https на loopback (получена схема `{}`)",
            url.scheme()
        );
    }
    let Some(host) = url.host_str() else {
        bail!("В URL отсутствует host: {raw}");
    };
    let clean = host.trim_start_matches('[').trim_end_matches(']');
    let is_loopback = clean.eq_ignore_ascii_case("localhost")
        || clean == "127.0.0.1"
        || clean == "::1"
        || clean
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !is_loopback {
        bail!(
            "browser_check блокирует внешние адреса (`{host}`). Разрешён только loopback (127.0.0.1 / localhost / [::1])."
        );
    }
    Ok(url)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn pick_free_port() -> Result<u16> {
    let l = TcpListener::bind(("127.0.0.1", 0))
        .context("Не удалось выделить свободный loopback-порт")?;
    Ok(l.local_addr()?.port())
}

fn dev_servers_path(root: &Path) -> PathBuf {
    root.join(DEV_SERVERS_REL)
}

pub fn load_dev_servers(root: &Path) -> Vec<DevServerRecord> {
    let p = dev_servers_path(root);
    let Ok(bytes) = fs::read(&p) else {
        return Vec::new();
    };
    let mut list: Vec<DevServerRecord> = serde_json::from_slice(&bytes).unwrap_or_default();
    list.retain(|r| crate::platform::process_alive(r.pid) && is_kaic_static_server_pid(r.pid));
    list
}

fn save_dev_servers(root: &Path, list: &[DevServerRecord]) -> Result<()> {
    let p = dev_servers_path(root);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&p, serde_json::to_string_pretty(list)?)?;
    Ok(())
}

fn is_kaic_static_server_pid(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        if let Ok(cmd) = fs::read(format!("/proc/{pid}/cmdline")) {
            let text = String::from_utf8_lossy(&cmd);
            return text.contains("serve-static");
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        crate::platform::process_alive(pid)
    }
}

/// Запускает откреплённый pure-Rust HTTP-сервер статики (`kaic serve-static`) на `127.0.0.1`.
pub fn serve_start(
    guard: &WorkspaceGuard,
    dir_rel: &str,
    requested_port: Option<u16>,
) -> Result<DevServerRecord> {
    let (dir_abs, rel) = guard.resolve_existing(if dir_rel.trim().is_empty() {
        "."
    } else {
        dir_rel
    })?;
    if !dir_abs.is_dir() {
        bail!("Путь для сервера не является каталогом: {rel}");
    }
    let existing = load_dev_servers(guard.root());
    if let Some(found) = existing
        .iter()
        .find(|r| r.dir == rel && requested_port.is_none_or(|p| p == r.port))
    {
        return Ok(found.clone());
    }
    let port = match requested_port {
        Some(p) if p >= 1024 => p,
        _ => pick_free_port()?,
    };
    let log_rel = format!(".kaic/serve-static-{port}.log");
    let log_abs = guard.root().join(&log_rel);
    if let Some(parent) = log_abs.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let exe = std::env::current_exe().context("Не удалось определить путь к бинарнику kaic")?;
    let mut cmd = Command::new(exe);
    cmd.args([
        "serve-static",
        "--dir",
        &dir_abs.display().to_string(),
        "--port",
        &port.to_string(),
        "--log-file",
        &log_abs.display().to_string(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .context("Не удалось запустить локальный HTTP-сервер kaic serve-static")?;
    let pid = child.id();

    let mut ready = false;
    for _ in 0..40 {
        if super::supervisor::probe_http_loopback(port, "/", Duration::from_millis(400)) {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(75));
    }
    if !ready {
        super::supervisor::terminate_process_group(pid as i32, None);
        bail!("Локальный сервер serve-static (pid={pid}) не ответил на 127.0.0.1:{port}");
    }

    let url = format!("http://127.0.0.1:{port}/");
    let rec = DevServerRecord {
        id: format!("srv-{port}"),
        pid,
        port,
        url,
        dir: rel,
        started_epoch_secs: now_secs(),
        log_file: Some(log_rel),
    };
    let mut list = load_dev_servers(guard.root());
    list.retain(|x| x.port != port);
    list.push(rec.clone());
    let _ = save_dev_servers(guard.root(), &list);
    Ok(rec)
}

pub fn serve_stop(
    guard: &WorkspaceGuard,
    server_id: Option<&str>,
    port: Option<u16>,
) -> Result<String> {
    let mut list = load_dev_servers(guard.root());
    let mut stopped = Vec::new();
    list.retain(|r| {
        let matched = server_id.is_some_and(|id| r.id == id)
            || port.is_some_and(|p| r.port == p)
            || (server_id.is_none() && port.is_none());
        if matched && is_kaic_static_server_pid(r.pid) {
            super::supervisor::terminate_process_group(r.pid as i32, None);
            stopped.push(format!("{} (pid={}, port={})", r.id, r.pid, r.port));
            false
        } else {
            true
        }
    });
    let _ = save_dev_servers(guard.root(), &list);
    if stopped.is_empty() {
        Ok("Активных серверов по указанному фильтру не найдено.".into())
    } else {
        Ok(format!("Остановлены серверы: {}", stopped.join(", ")))
    }
}

/// Открывает проверенный loopback URL в браузере пользователя (`xdg-open`, без shell).
pub fn open_in_user_browser(raw_url: &str) -> Result<String> {
    let url = validate_loopback_url(raw_url)?;
    let url_s = url.to_string();
    let opener = find_in_path("xdg-open")
        .or_else(|| find_in_path("zen-browser"))
        .or_else(|| find_in_path("firefox"))
        .context("Не найден xdg-open / браузер для открытия страницы")?;
    let mut cmd = Command::new(opener);
    cmd.arg(&url_s)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("Не удалось открыть {url_s} в браузере пользователя"))?;
    Ok(format!(
        "Открыто в браузере пользователя: {url_s} (launcher pid={})",
        child.id()
    ))
}

fn append_static_log(log_file: Option<&Path>, line: &str) {
    let Some(path) = log_file else {
        return;
    };
    if let Ok(meta) = fs::metadata(path)
        && meta.len() > MAX_STATIC_LOG_BYTES
        && let Ok(bytes) = fs::read(path)
    {
        let keep_from = bytes
            .len()
            .saturating_sub((MAX_STATIC_LOG_BYTES / 2) as usize);
        let tail = &bytes[keep_from..];
        let trimmed = match tail.iter().position(|&b| b == b'\n') {
            Some(pos) => &tail[pos + 1..],
            None => tail,
        };
        let _ = fs::write(path, trimmed);
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "[{}] {line}", now_secs());
    }
}

/// Читает хвост логов `kaic serve-static` внутри `.kaic/serve-static-*.log`.
pub fn read_server_logs(
    guard: &WorkspaceGuard,
    port: Option<u16>,
    max_lines: usize,
) -> Result<String> {
    let kaic_dir = guard.root().join(".kaic");
    if !kaic_dir.is_dir() {
        return Ok("Логи локального сервера отсутствуют (.kaic не создан).".into());
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(p) = port {
        let exact = kaic_dir.join(format!("serve-static-{p}.log"));
        if exact.is_file() {
            paths.push(exact);
        }
    } else if let Ok(rd) = fs::read_dir(&kaic_dir) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.starts_with("serve-static-") && name.ends_with(".log") && ent.path().is_file() {
                paths.push(ent.path());
            }
        }
        paths.sort();
    }
    if paths.is_empty() {
        return Ok("Файлы логов serve-static не найдены.".into());
    }
    let limit = max_lines.max(1);
    let mut sections = Vec::new();
    for path in paths {
        let label = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("serve-static.log");
        let text = fs::read_to_string(&path).unwrap_or_default();
        let all: Vec<&str> = text.lines().collect();
        let start = all.len().saturating_sub(limit);
        let tail = all[start..].join("\n");
        sections.push(format!("=== {label} ===\n{tail}"));
    }
    Ok(sections.join("\n\n"))
}

fn read_server_log_tail_for_url(root: &Path, url: &Url, max_lines: usize) -> Vec<String> {
    let Some(port) = url.port_or_known_default() else {
        return Vec::new();
    };
    let path = root.join(format!(".kaic/serve-static-{port}.log"));
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let start = lines.len().saturating_sub(max_lines.max(1));
    lines[start..].to_vec()
}

/// Встроенный pure-Rust HTTP/1.1 сервер статики (`kaic serve-static`) — строго loopback.
pub fn run_static_server(dir: &Path, port: u16) -> Result<()> {
    run_static_server_with_log(dir, port, None)
}

pub fn run_static_server_with_log(dir: &Path, port: u16, log_file: Option<&Path>) -> Result<()> {
    let root = dir
        .canonicalize()
        .with_context(|| format!("Каталог статики недоступен: {}", dir.display()))?;
    if !root.is_dir() {
        bail!("Не является каталогом: {}", root.display());
    }
    let listener = TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("Не удалось занять 127.0.0.1:{port}"))?;
    let log_owned = log_file.map(Path::to_path_buf);
    append_static_log(
        log_owned.as_deref(),
        &format!("START 127.0.0.1:{port} dir={}", root.display()),
    );
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            continue;
        };
        let root_clone = root.clone();
        let log_clone = log_owned.clone();
        std::thread::spawn(move || {
            let _ = handle_static_conn(stream, &root_clone, log_clone.as_deref());
        });
    }
    Ok(())
}

fn handle_static_conn(mut stream: TcpStream, root: &Path, log_file: Option<&Path>) -> Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line)? == 0 {
        return Ok(());
    }
    // Consume headers up to blank line.
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h == "\r\n" || h == "\n" {
            break;
        }
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    if !matches!(method, "GET" | "HEAD") {
        append_static_log(log_file, &format!("405 {method} {raw_target}"));
        write_http_bytes(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain",
            b"Method Not Allowed",
            method == "HEAD",
        )?;
        return Ok(());
    }
    let path_only = raw_target
        .split('?')
        .next()
        .unwrap_or("/")
        .split('#')
        .next()
        .unwrap_or("/");
    let decoded = percent_decode_path(path_only);
    if decoded.contains('\0') || decoded.contains("..") {
        append_static_log(log_file, &format!("403 {method} {raw_target}"));
        write_http_bytes(
            &mut stream,
            "403 Forbidden",
            "text/plain",
            b"Forbidden",
            method == "HEAD",
        )?;
        return Ok(());
    }
    let rel = decoded.trim_start_matches('/');
    let mut candidate = if rel.is_empty() {
        root.join("index.html")
    } else {
        root.join(rel)
    };
    if candidate.is_dir() {
        candidate = candidate.join("index.html");
    }
    let resolved = if candidate.exists() {
        candidate.canonicalize().ok()
    } else if !Path::new(rel).extension().is_some() {
        // SPA fallback for extension-less routes.
        let idx = root.join("index.html");
        idx.canonicalize().ok()
    } else {
        None
    };
    let Some(file_path) = resolved else {
        append_static_log(log_file, &format!("404 {method} {raw_target}"));
        write_http_bytes(
            &mut stream,
            "404 Not Found",
            "text/plain",
            b"Not Found",
            method == "HEAD",
        )?;
        return Ok(());
    };
    if !file_path.starts_with(root) || !file_path.is_file() {
        append_static_log(log_file, &format!("403 {method} {raw_target}"));
        write_http_bytes(
            &mut stream,
            "403 Forbidden",
            "text/plain",
            b"Forbidden",
            method == "HEAD",
        )?;
        return Ok(());
    }
    let bytes = fs::read(&file_path)?;
    let mime = guess_mime(&file_path);
    write_http_bytes(&mut stream, "200 OK", mime, &bytes, method == "HEAD")?;
    Ok(())
}

fn write_http_bytes(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()?;
    Ok(())
}

fn guess_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs" | "cjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("wasm") => "application/wasm",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("glsl" | "vert" | "frag" | "txt" | "md") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn percent_decode_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Minimal pure-Rust RFC 6455 WebSocket client for Firefox WebDriver BiDi
// ---------------------------------------------------------------------------

struct WsClient {
    stream: TcpStream,
    buf: Vec<u8>,
    rng_state: u64,
}

impl WsClient {
    fn connect(host: &str, port: u16, path: &str) -> Result<Self> {
        let addr = (host, port)
            .to_socket_addrs()?
            .next()
            .context("Не удалось разрешить адрес WebDriver BiDi")?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
        stream.set_read_timeout(Some(Duration::from_secs(15)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e3779b97f4a7c15);
        let key_bytes = seed.to_le_bytes().repeat(2);
        let key = crate::attachments::base64_encode(&key_bytes);
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes())?;
        stream.flush()?;

        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                bail!("WebSocket EOF во время handshake");
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() > 64 * 1024 {
                bail!("Слишком большой HTTP-заголовок WebSocket");
            }
        };
        let header = String::from_utf8_lossy(&buf[..header_end]);
        let status_line = header.lines().next().unwrap_or("");
        if !status_line.contains("101") {
            bail!("Ожидался 101 Switching Protocols, получено: {status_line}");
        }
        let rest = buf[header_end..].to_vec();
        Ok(Self {
            stream,
            buf: rest,
            rng_state: seed ^ 0xd1b54a32d192ed03,
        })
    }

    fn next_mask(&mut self) -> [u8; 4] {
        // SplitMix64 mask byte generator (RFC 6455 client frame masking).
        let mut z = self.rng_state.wrapping_add(0x9e3779b97f4a7c15);
        self.rng_state = z;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^= z >> 31;
        (z as u32).to_le_bytes()
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<()> {
        let mut hdr = Vec::with_capacity(14);
        hdr.push(0x80 | (opcode & 0x0f));
        let n = payload.len();
        if n < 126 {
            hdr.push(0x80 | n as u8);
        } else if n < 65536 {
            hdr.push(0x80 | 126);
            hdr.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            hdr.push(0x80 | 127);
            hdr.extend_from_slice(&(n as u64).to_be_bytes());
        }
        let mask = self.next_mask();
        hdr.extend_from_slice(&mask);
        self.stream.write_all(&hdr)?;
        let masked: Vec<u8> = payload
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ mask[i % 4])
            .collect();
        self.stream.write_all(&masked)?;
        self.stream.flush()?;
        Ok(())
    }

    fn send_text(&mut self, text: &str) -> Result<()> {
        self.send_frame(0x1, text.as_bytes())
    }

    fn read_exact_buf(&mut self, k: usize) -> Result<Vec<u8>> {
        let mut tmp = [0u8; 16 * 1024];
        while self.buf.len() < k {
            let n = self.stream.read(&mut tmp)?;
            if n == 0 {
                bail!("WebSocket соединение закрыто");
            }
            self.buf.extend_from_slice(&tmp[..n]);
        }
        let out: Vec<u8> = self.buf.drain(..k).collect();
        Ok(out)
    }

    fn recv_text(&mut self) -> Result<String> {
        let mut frag_buf: Vec<u8> = Vec::new();
        loop {
            let head = self.read_exact_buf(2)?;
            let fin = (head[0] & 0x80) != 0;
            let op = head[0] & 0x0f;
            let masked = (head[1] & 0x80) != 0;
            let mut ln = (head[1] & 0x7f) as usize;
            if ln == 126 {
                let b = self.read_exact_buf(2)?;
                ln = u16::from_be_bytes([b[0], b[1]]) as usize;
            } else if ln == 127 {
                let b = self.read_exact_buf(8)?;
                ln = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as usize;
            }
            if ln > 48 * 1024 * 1024 {
                bail!("Слишком большой кадр WebSocket: {ln} байт");
            }
            let mask = if masked {
                Some(self.read_exact_buf(4)?)
            } else {
                None
            };
            let mut payload = self.read_exact_buf(ln)?;
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }
            match op {
                0x8 => bail!("Сервер WebDriver BiDi закрыл соединение"),
                0x9 => {
                    let _ = self.send_frame(0xA, &payload);
                }
                0xA => {}
                0x1 | 0x0 => {
                    frag_buf.extend_from_slice(&payload);
                    if fin {
                        return Ok(String::from_utf8_lossy(&frag_buf).into_owned());
                    }
                }
                _ => {}
            }
        }
    }
}

struct BidiSession {
    ws: WsClient,
    next_id: u64,
    console_errors: Vec<String>,
    console_warnings: Vec<String>,
    console_logs: Vec<String>,
    js_errors: Vec<String>,
    network_errors: Vec<String>,
}

impl BidiSession {
    fn new(port: u16) -> Result<Self> {
        let mut last_err = None;
        for _ in 0..45 {
            match WsClient::connect("127.0.0.1", port, "/session") {
                Ok(ws) => {
                    return Ok(Self {
                        ws,
                        next_id: 1,
                        console_errors: Vec::new(),
                        console_warnings: Vec::new(),
                        console_logs: Vec::new(),
                        js_errors: Vec::new(),
                        network_errors: Vec::new(),
                    });
                }
                Err(e) => {
                    last_err = Some(e);
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Не удалось подключиться к Firefox BiDi")))
    }

    fn record_event_into(
        console_errors: &mut Vec<String>,
        console_warnings: &mut Vec<String>,
        console_logs: &mut Vec<String>,
        js_errors: &mut Vec<String>,
        network_errors: &mut Vec<String>,
        msg: &Value,
    ) {
        let method = msg["method"].as_str().unwrap_or("");
        let p = &msg["params"];
        match method {
            "log.entryAdded" => {
                let kind = p["type"].as_str().unwrap_or("");
                let level = p["level"].as_str().unwrap_or("");
                let text = p["text"].as_str().unwrap_or("").trim().to_string();
                if text.is_empty() {
                    return;
                }
                let clipped = if text.len() > 360 {
                    let mut end = 360;
                    while end > 0 && !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("{}…", &text[..end])
                } else {
                    text
                };
                if kind == "javascript" && level == "error" {
                    if !js_errors.contains(&clipped) {
                        js_errors.push(clipped);
                    }
                } else if level == "error" {
                    if !console_errors.contains(&clipped) {
                        console_errors.push(clipped);
                    }
                } else if level == "warn" {
                    if console_warnings.len() < 12 && !console_warnings.contains(&clipped) {
                        console_warnings.push(clipped);
                    }
                } else if matches!(level, "info" | "log" | "debug")
                    && console_logs.len() < 20
                    && !console_logs.contains(&clipped)
                {
                    console_logs.push(clipped);
                }
            }
            "network.responseCompleted" => {
                let status = p["response"]["status"].as_u64().unwrap_or(0);
                if status >= 400 && network_errors.len() < 20 {
                    let req_url = p["response"]["url"]
                        .as_str()
                        .or_else(|| p["request"]["url"].as_str())
                        .unwrap_or("unknown");
                    let req_method = p["request"]["method"].as_str().unwrap_or("GET");
                    let entry = format!("HTTP {status} {req_method} {req_url}");
                    if !network_errors.contains(&entry) {
                        network_errors.push(entry);
                    }
                }
            }
            "network.fetchError" => {
                if network_errors.len() < 20 {
                    let req_url = p["request"]["url"].as_str().unwrap_or("unknown");
                    let err_text = p["errorText"].as_str().unwrap_or("fetch error");
                    let entry = format!("FETCH_ERROR {req_url}: {err_text}");
                    if !network_errors.contains(&entry) {
                        network_errors.push(entry);
                    }
                }
            }
            _ => {}
        }
    }

    fn record_event(&mut self, msg: &Value) {
        Self::record_event_into(
            &mut self.console_errors,
            &mut self.console_warnings,
            &mut self.console_logs,
            &mut self.js_errors,
            &mut self.network_errors,
            msg,
        );
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        self.ws.send_text(&payload.to_string())?;
        loop {
            let raw = self.ws.recv_text()?;
            let msg: Value = serde_json::from_str(&raw)?;
            if msg["id"].as_u64() == Some(id) {
                if msg["type"].as_str() == Some("error") {
                    bail!(
                        "BiDi `{method}` error: {}",
                        msg["message"].as_str().unwrap_or("unknown error")
                    );
                }
                return Ok(msg["result"].clone());
            }
            self.record_event(&msg);
        }
    }

    fn eval_json(&mut self, ctx: &str, expression: &str, await_promise: bool) -> Result<Value> {
        let res = self.call(
            "script.evaluate",
            json!({
                "expression": expression,
                "target": { "context": ctx },
                "awaitPromise": await_promise,
            }),
        )?;
        if res["type"].as_str() == Some("exception") {
            let desc = res["exceptionDetails"]["text"]
                .as_str()
                .unwrap_or("script exception");
            bail!("JS exception during probe: {desc}");
        }
        let s = res["result"]["value"].as_str().unwrap_or("null");
        let parsed: Value = serde_json::from_str(s).unwrap_or(Value::String(s.to_string()));
        Ok(parsed)
    }

    fn capture_png(&mut self, ctx: &str) -> Result<Vec<u8>> {
        let res = self.call(
            "browsingContext.captureScreenshot",
            json!({ "context": ctx }),
        )?;
        let b64 = res["data"]
            .as_str()
            .context("BiDi screenshot не вернул поле data")?;
        base64_decode(b64)
    }
}

struct FirefoxGuard {
    child: Child,
    profile_dir: PathBuf,
}

impl Drop for FirefoxGuard {
    fn drop(&mut self) {
        let pid = self.child.id() as libc::pid_t;
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Ok(None) = self.child.try_wait() {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            let _ = self.child.wait();
        }
        let _ = fs::remove_dir_all(&self.profile_dir);
    }
}

/// Вырезает область `<canvas>` из полного скриншота страницы (работает даже при `preserveDrawingBuffer: false`).
pub fn crop_canvas_from_png(
    png_bytes: &[u8],
    rect: &CanvasRect,
    viewport_css: (u32, u32),
) -> Result<(image::RgbImage, Vec<u8>)> {
    let dyn_img = image::load_from_memory(png_bytes)
        .context("Не удалось декодировать PNG-скриншот для кропа <canvas>")?;
    let (img_w, img_h) = (dyn_img.width(), dyn_img.height());
    if img_w == 0 || img_h == 0 {
        bail!("Пустое изображение при кропе <canvas>");
    }
    let scale_x = if viewport_css.0 > 0 {
        img_w as f32 / viewport_css.0 as f32
    } else {
        1.0
    };
    let scale_y = if viewport_css.1 > 0 {
        img_h as f32 / viewport_css.1 as f32
    } else {
        1.0
    };
    let x0 = (rect.left.max(0.0) * scale_x).floor() as u32;
    let y0 = (rect.top.max(0.0) * scale_y).floor() as u32;
    let x1 = ((rect.left + rect.width).max(0.0) * scale_x).ceil() as u32;
    let y1 = ((rect.top + rect.height).max(0.0) * scale_y).ceil() as u32;
    let cx = x0.min(img_w.saturating_sub(1));
    let cy = y0.min(img_h.saturating_sub(1));
    let cw = x1.min(img_w).saturating_sub(cx).max(1);
    let ch = y1.min(img_h).saturating_sub(cy).max(1);
    let cropped = dyn_img.crop_imm(cx, cy, cw, ch).to_rgb8();
    let mut out_png = Vec::new();
    DynamicImage::ImageRgb8(cropped.clone())
        .write_to(&mut std::io::Cursor::new(&mut out_png), ImageFormat::Png)
        .context("Не удалось кодировать кроп <canvas> в PNG")?;
    Ok((cropped, out_png))
}

fn percentile_sorted(sorted: &[f32], pct: f32) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f32) * pct.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Детерминированный анализ области `<canvas>`: распределение яркости, градиент,
/// радиальный профиль (центр / внутреннее кольцо / периферия), защита от ложного
/// срабатывания на намеренно тёмные космические сцены.
pub fn analyze_canvas_image(
    img: &image::RgbImage,
    rect: &CanvasRect,
    backing_size: (u32, u32),
    dpr: f32,
    css_opacity: f32,
    css_visible: bool,
    offscreen: bool,
) -> (CanvasVisualDiagnostics, Vec<u8>) {
    let (w, h) = img.dimensions();
    let total = (w as u64) * (h as u64);
    let step = ((total / 40_000).max(1) as f64).sqrt().ceil() as u32;
    let step = step.max(1);

    let mut lumas: Vec<f32> = Vec::new();
    let mut center_lumas: Vec<f32> = Vec::new();
    let mut ring_lumas: Vec<f32> = Vec::new();
    let mut outer_lumas: Vec<f32> = Vec::new();
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut non_black = 0u64;
    let mut bright = 0u64;
    let mut very_bright = 0u64;
    let mut clipped_white = 0u64;
    let mut warm = 0u64;
    let mut saturated = 0u64;
    let mut grad_sum = 0.0f64;
    let mut grad_cnt = 0u64;
    let mut center_dark = 0u64;
    let mut center_cnt = 0u64;
    let mut ring_bright = 0u64;
    let mut ring_cnt = 0u64;

    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let r_norm_base = (w.min(h) as f32 * 0.5).max(1.0);

    for y in (0..h).step_by(step as usize) {
        for x in (0..w).step_by(step as usize) {
            let p = img.get_pixel(x, y);
            let r = p[0] as f32;
            let g = p[1] as f32;
            let b = p[2] as f32;
            let luma = 0.299 * r + 0.587 * g + 0.114 * b;
            lumas.push(luma);
            sum += luma as f64;
            sum_sq += (luma as f64) * (luma as f64);
            if luma > 10.0 {
                non_black += 1;
            }
            if luma > 140.0 {
                bright += 1;
            }
            if luma > 190.0 {
                very_bright += 1;
            }
            if r >= 250.0 && g >= 250.0 && b >= 250.0 {
                clipped_white += 1;
            }
            if r > 120.0 && r > b * 1.35 && g > 35.0 {
                warm += 1;
            }
            let maxc = r.max(g).max(b);
            let minc = r.min(g).min(b);
            if maxc > 30.0 && (maxc - minc) / maxc > 0.45 {
                saturated += 1;
            }
            if x + step < w && y + step < h {
                let px = img.get_pixel(x + step, y);
                let py = img.get_pixel(x, y + step);
                let lx = 0.299 * px[0] as f32 + 0.587 * px[1] as f32 + 0.114 * px[2] as f32;
                let ly = 0.299 * py[0] as f32 + 0.587 * py[1] as f32 + 0.114 * py[2] as f32;
                grad_sum += ((lx - luma).abs() + (ly - luma).abs()) as f64 * 0.5;
                grad_cnt += 1;
            }

            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let rn = (dx * dx + dy * dy).sqrt() / r_norm_base;
            if rn <= 0.18 {
                center_lumas.push(luma);
                center_cnt += 1;
                if luma < 28.0 {
                    center_dark += 1;
                }
            } else if rn <= 0.58 {
                ring_lumas.push(luma);
                ring_cnt += 1;
                if luma > 130.0 {
                    ring_bright += 1;
                }
            } else if rn <= 0.98 {
                outer_lumas.push(luma);
            }
        }
    }

    let n = lumas.len().max(1) as f64;
    let mean = sum / n;
    let var = (sum_sq / n - mean * mean).max(0.0);
    let std_dev = var.sqrt() as f32;
    let spatial_gradient_mean = (grad_sum / grad_cnt.max(1) as f64) as f32;

    lumas.sort_by(|a, b| a.total_cmp(b));
    ring_lumas.sort_by(|a, b| a.total_cmp(b));
    outer_lumas.sort_by(|a, b| a.total_cmp(b));

    let p05_luma = percentile_sorted(&lumas, 0.05);
    let p50_luma = percentile_sorted(&lumas, 0.50);
    let p95_luma = percentile_sorted(&lumas, 0.95);
    let p99_luma = percentile_sorted(&lumas, 0.99);
    let dynamic_range = (p99_luma - p05_luma).max(0.0);

    let center_mean_luma = if center_lumas.is_empty() {
        0.0
    } else {
        center_lumas.iter().sum::<f32>() / center_lumas.len() as f32
    };
    let center_dark_pct = center_dark as f32 * 100.0 / center_cnt.max(1) as f32;
    let inner_ring_mean_luma = if ring_lumas.is_empty() {
        0.0
    } else {
        ring_lumas.iter().sum::<f32>() / ring_lumas.len() as f32
    };
    let inner_ring_p95_luma = percentile_sorted(&ring_lumas, 0.95);
    let inner_ring_bright_pct = ring_bright as f32 * 100.0 / ring_cnt.max(1) as f32;
    let outer_mean_luma = if outer_lumas.is_empty() {
        0.0
    } else {
        outer_lumas.iter().sum::<f32>() / outer_lumas.len() as f32
    };
    let outer_p95_luma = percentile_sorted(&outer_lumas, 0.95);
    let center_to_ring_contrast = inner_ring_p95_luma - center_mean_luma;

    let transparent_or_hidden = !css_visible || css_opacity <= 0.02;
    let incorrect_size =
        rect.width < 120.0 || rect.height < 90.0 || backing_size.0 < 120 || backing_size.1 < 90;
    let uniform_color = dynamic_range < 8.0 && spatial_gradient_mean < 0.45 && std_dev < 2.2;
    // Намеренно тёмная сцена (космос / чёрная дыра со звёздами или диском) НЕ считается пустой!
    let dark_scene_valid = (mean as f32) < 35.0
        && (p99_luma >= 45.0 || dynamic_range >= 35.0)
        && spatial_gradient_mean >= 0.35;
    let non_black_pct = non_black as f32 * 100.0 / n as f32;
    let clipped_white_pct = clipped_white as f32 * 100.0 / n as f32;
    let looks_blank = uniform_color || (!dark_scene_valid && std_dev < 2.0 && non_black_pct < 0.25);

    let mut notes = Vec::new();
    if offscreen {
        notes.push("canvas находится вне видимой области экрана (offscreen)".into());
    }
    if transparent_or_hidden {
        notes.push(format!(
            "canvas прозрачен или скрыт (opacity={css_opacity:.2}, visible={css_visible})"
        ));
    }
    if incorrect_size {
        notes.push(format!(
            "некорректный размер canvas (css={:.0}×{:.0}, backing={}×{})",
            rect.width, rect.height, backing_size.0, backing_size.1
        ));
    }
    if uniform_color {
        notes.push(format!(
            "canvas одноцветный (dynamic_range={dynamic_range:.1}, grad={spatial_gradient_mean:.2})"
        ));
    } else if dark_scene_valid {
        notes.push(format!(
            "обнаружена корректная тёмная сцена (mean={mean:.1}, p99={p99_luma:.1}, grad={spatial_gradient_mean:.2})"
        ));
    }
    if clipped_white_pct > 6.0 {
        notes.push(format!(
            "сильный пересвет/выбитые белые пиксели ({clipped_white_pct:.1}% > 6%) — добавь ACES/Reinhard tone mapping и уменьши толщину/яркость фотонного кольца"
        ));
    }

    let thumb = compute_frame_thumb(img);
    (
        CanvasVisualDiagnostics {
            css_rect: (rect.left, rect.top, rect.width, rect.height),
            backing_size,
            dpr,
            css_opacity,
            css_visible,
            offscreen,
            transparent_or_hidden,
            incorrect_size,
            mean_luma: mean as f32,
            luma_std: std_dev,
            p05_luma,
            p50_luma,
            p95_luma,
            p99_luma,
            dynamic_range,
            spatial_gradient_mean,
            non_black_pct,
            bright_pct: bright as f32 * 100.0 / n as f32,
            very_bright_pct: very_bright as f32 * 100.0 / n as f32,
            clipped_white_pct,
            warm_pct: warm as f32 * 100.0 / n as f32,
            saturated_pct: saturated as f32 * 100.0 / n as f32,
            center_mean_luma,
            center_dark_pct,
            inner_ring_mean_luma,
            inner_ring_p95_luma,
            inner_ring_bright_pct,
            outer_mean_luma,
            outer_p95_luma,
            center_to_ring_contrast,
            uniform_color,
            dark_scene_valid,
            looks_blank,
            canvas_drag_diff_pct: None,
            canvas_wheel_diff_pct: None,
            canvas_control_diff_pct: None,
            ui_control_diff_pct: None,
            ui_only_activity_detected: false,
            canvas_screenshot_rel: None,
            canvas_vlm_path: None,
            diagnostic_notes: notes,
        },
        thumb,
    )
}

pub fn analyze_screenshot_pixels(png_bytes: &[u8]) -> Result<(PixelStats, Vec<u8>)> {
    let img = image::load_from_memory(png_bytes)
        .context("Не удалось декодировать PNG-скриншот браузера")?
        .to_rgb8();
    let (w, h) = img.dimensions();
    let total = (w as u64) * (h as u64);
    if total == 0 {
        bail!("Пустое изображение скриншота (0×0)");
    }
    let step = ((total / 40_000).max(1) as f64).sqrt().ceil() as u32;
    let mut count = 0u64;
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut non_black = 0u64;
    let mut bright = 0u64;
    let mut warm = 0u64;
    for y in (0..h).step_by(step.max(1) as usize) {
        for x in (0..w).step_by(step.max(1) as usize) {
            let p = img.get_pixel(x, y);
            let r = p[0] as f64;
            let g = p[1] as f64;
            let b = p[2] as f64;
            let luma = 0.299 * r + 0.587 * g + 0.114 * b;
            count += 1;
            sum += luma;
            sum_sq += luma * luma;
            if luma > 10.0 {
                non_black += 1;
            }
            if luma > 140.0 {
                bright += 1;
            }
            if r > 120.0 && r > b * 1.4 && g > 40.0 {
                warm += 1;
            }
        }
    }
    let n = count.max(1) as f64;
    let mean = sum / n;
    let var = (sum_sq / n - mean * mean).max(0.0);
    let std_dev = var.sqrt();
    let non_black_pct = (non_black as f64 * 100.0 / n) as f32;
    let bright_pct = (bright as f64 * 100.0 / n) as f32;
    let warm_pct = (warm as f64 * 100.0 / n) as f32;
    let looks_blank = std_dev < 2.0 || (non_black_pct < 0.25 && mean < 4.0);
    let thumb = compute_frame_thumb(&img);
    Ok((
        PixelStats {
            width: w,
            height: h,
            mean_luma: mean as f32,
            luma_std: std_dev as f32,
            non_black_pct,
            bright_pct,
            warm_pct,
            looks_blank,
        },
        thumb,
    ))
}

fn save_browser_screenshots(
    guard: &WorkspaceGuard,
    tag: &str,
    png_bytes: &[u8],
) -> Result<(String, PathBuf)> {
    let dir = guard.root().join(BROWSER_SHOTS_REL);
    fs::create_dir_all(&dir)?;
    let ts = now_secs();
    let safe_tag: String = tag
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let rel = format!("{BROWSER_SHOTS_REL}/{ts}-{safe_tag}.png");
    let png_path = guard.root().join(&rel);
    fs::write(&png_path, png_bytes)?;

    // Подготовим компактный JPEG (<=1280 px) для быстрой передачи локальной VLM.
    let img = image::load_from_memory(png_bytes)?;
    let (w, h) = (img.width(), img.height());
    let resized = if w > MAX_VLM_SCREENSHOT_DIM || h > MAX_VLM_SCREENSHOT_DIM {
        let scale = (MAX_VLM_SCREENSHOT_DIM as f32 / w as f32)
            .min(MAX_VLM_SCREENSHOT_DIM as f32 / h as f32);
        let nw = ((w as f32 * scale).round() as u32).max(1);
        let nh = ((h as f32 * scale).round() as u32).max(1);
        DynamicImage::ImageRgb8(img.resize_exact(nw, nh, FilterType::Triangle).to_rgb8())
    } else {
        DynamicImage::ImageRgb8(img.to_rgb8())
    };
    let vlm_path = guard
        .root()
        .join(format!("{BROWSER_SHOTS_REL}/{ts}-{safe_tag}-vlm.jpg"));
    let mut f = fs::File::create(&vlm_path)?;
    resized.write_to(&mut f, ImageFormat::Jpeg)?;
    Ok((rel, vlm_path))
}

#[derive(Clone, Debug)]
pub struct BrowserInspectOptions {
    pub url: String,
    pub width: u32,
    pub height: u32,
    pub wait_ms: u64,
    pub drag_test: bool,
    pub wheel_test: bool,
    pub controls_test: bool,
    pub fps_probe: bool,
    pub expect_canvas: bool,
    pub resize_viewports: Vec<(u32, u32)>,
}

impl Default for BrowserInspectOptions {
    fn default() -> Self {
        Self {
            url: String::new(),
            width: 1280,
            height: 720,
            wait_ms: 1800,
            drag_test: true,
            wheel_test: true,
            controls_test: true,
            fps_probe: true,
            expect_canvas: true,
            resize_viewports: vec![(800, 600)],
        }
    }
}

pub fn inspect_page(
    guard: &WorkspaceGuard,
    opts: &BrowserInspectOptions,
    cancel: &Cancel,
) -> Result<BrowserInspectReport> {
    let url = validate_loopback_url(&opts.url)?;
    let firefox = find_in_path("firefox").context(
        "Для browser_check требуется установленный Firefox (поддерживает WebDriver BiDi и WebGL 2.0)",
    )?;
    let port = pick_free_port()?;
    let profile_dir =
        std::env::temp_dir().join(format!("kaic-firefox-bidi-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&profile_dir)?;

    let mut cmd = Command::new(firefox);
    cmd.args([
        "--headless",
        "--new-instance",
        "--profile",
        &profile_dir.display().to_string(),
        &format!("--remote-debugging-port={port}"),
        "about:blank",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let _ = crate::platform::set_parent_death_signal();
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .context("Не удалось запустить headless Firefox")?;
    let _guard = FirefoxGuard { child, profile_dir };

    if cancel.is_cancelled() {
        bail!("Проверка в браузере отменена");
    }

    let mut bidi = BidiSession::new(port)?;
    bidi.call("session.new", json!({ "capabilities": {} }))?;
    if bidi
        .call(
            "session.subscribe",
            json!({ "events": ["log.entryAdded", "network.responseCompleted", "network.fetchError"] }),
        )
        .is_err()
    {
        bidi.call("session.subscribe", json!({ "events": ["log.entryAdded"] }))?;
    }
    let tree = bidi.call("browsingContext.getTree", json!({}))?;
    let ctx = tree["contexts"][0]["context"]
        .as_str()
        .context("Не получен browsingContext из Firefox BiDi")?
        .to_string();

    let w = opts.width.clamp(320, 3840);
    let h = opts.height.clamp(240, 2160);
    bidi.call(
        "browsingContext.setViewport",
        json!({ "context": ctx, "viewport": { "width": w, "height": h } }),
    )?;
    bidi.call(
        "browsingContext.navigate",
        json!({ "context": ctx, "url": url.as_str(), "wait": "complete" }),
    )?;
    std::thread::sleep(Duration::from_millis(opts.wait_ms.clamp(200, 12_000)));
    if cancel.is_cancelled() {
        bail!("Проверка в браузере отменена");
    }

    let probe_js = r#"(function(){
      const canvases = Array.from(document.querySelectorAll('canvas')).map(c => {
        const r = c.getBoundingClientRect();
        const cs = getComputedStyle(c);
        const opacity = parseFloat(cs.opacity || '1');
        const cssVisible = cs.display !== 'none' && cs.visibility !== 'hidden';
        let ver = null, ren = null, glErr = null;
        try {
          const gl = c.getContext('webgl2') || c.getContext('webgl');
          if (gl) {
            ver = gl.getParameter(gl.VERSION);
            ren = gl.getParameter(gl.RENDERER);
            glErr = gl.getError();
          }
        } catch(e) {}
        const offscreen = (r.bottom <= 0 || r.right <= 0 || r.top >= window.innerHeight || r.left >= window.innerWidth);
        return {
          left: r.left, top: r.top, w: r.width, h: r.height,
          bw: c.width || 0, bh: c.height || 0,
          dpr: window.devicePixelRatio || 1,
          opacity: isNaN(opacity) ? 1 : opacity,
          cssVisible,
          cx: Math.round(r.left + r.width / 2), cy: Math.round(r.top + r.height / 2),
          offscreen, ver, ren, glErr
        };
      });
      const sliders = document.querySelectorAll('input[type="range"]').length;
      const buttons = document.querySelectorAll('button').length;
      const bodyText = (document.body ? document.body.innerText : '').trim();
      const rootEl = document.getElementById('root');
      return JSON.stringify({
        title: document.title || '',
        readyState: document.readyState || '',
        innerWidth: window.innerWidth,
        innerHeight: window.innerHeight,
        scrollWidth: document.documentElement.scrollWidth,
        rootHtmlLen: rootEl ? rootEl.innerHTML.length : null,
        canvases,
        controlsFound: sliders + buttons,
        hasFpsText: /fps/i.test(bodyText),
        bodyTextSample: bodyText.slice(0, 500)
      });
    })()"#;
    let probe = bidi.eval_json(&ctx, probe_js, false)?;

    let title = probe["title"].as_str().unwrap_or("").to_string();
    let ready_state = probe["readyState"].as_str().unwrap_or("").to_string();
    let body_text_sample = probe["bodyTextSample"].as_str().unwrap_or("").to_string();
    let controls_found = probe["controlsFound"].as_u64().unwrap_or(0) as usize;
    let canvases = probe["canvases"].as_array().cloned().unwrap_or_default();
    let canvas_count = canvases.len();
    let root_html_len = probe["rootHtmlLen"].as_u64().map(|v| v as usize);
    let canvas_backing_size = canvases.first().map(|c| {
        (
            c["bw"].as_u64().unwrap_or(0) as u32,
            c["bh"].as_u64().unwrap_or(0) as u32,
        )
    });
    let webgl_version = canvases
        .iter()
        .find_map(|c| c["ver"].as_str().map(str::to_string));
    let webgl_renderer = canvases
        .iter()
        .find_map(|c| c["ren"].as_str().map(str::to_string));

    let shot_png = bidi.capture_png(&ctx)?;
    let (pixel_stats, base_thumb) = analyze_screenshot_pixels(&shot_png)?;
    let (screenshot_rel, screenshot_vlm_path) =
        save_browser_screenshots(guard, &format!("main-{w}x{h}"), &shot_png)?;

    let primary_canvas_rect = canvases.first().map(|c| CanvasRect {
        left: c["left"].as_f64().unwrap_or(0.0) as f32,
        top: c["top"].as_f64().unwrap_or(0.0) as f32,
        width: c["w"].as_f64().unwrap_or(0.0) as f32,
        height: c["h"].as_f64().unwrap_or(0.0) as f32,
    });
    let mut canvas_diagnostics: Option<CanvasVisualDiagnostics> = None;
    let mut base_canvas_thumb: Option<Vec<u8>> = None;
    if let (Some(c0), Some(rect)) = (canvases.first(), primary_canvas_rect.as_ref()) {
        let offscreen = c0["offscreen"].as_bool().unwrap_or(false);
        let dpr = c0["dpr"].as_f64().unwrap_or(1.0) as f32;
        let opacity = c0["opacity"].as_f64().unwrap_or(1.0) as f32;
        let css_visible = c0["cssVisible"].as_bool().unwrap_or(true);
        let backing = canvas_backing_size.unwrap_or((0, 0));
        if rect.width >= 8.0
            && rect.height >= 8.0
            && !offscreen
            && let Ok((crop_img, crop_png)) = crop_canvas_from_png(&shot_png, rect, (w, h))
        {
            let (mut diag, cthumb) = analyze_canvas_image(
                &crop_img,
                rect,
                backing,
                dpr,
                opacity,
                css_visible,
                offscreen,
            );
            if let Ok((crel, cvlm)) =
                save_browser_screenshots(guard, &format!("canvas-{w}x{h}"), &crop_png)
            {
                diag.canvas_screenshot_rel = Some(crel);
                diag.canvas_vlm_path = Some(cvlm);
            }
            base_canvas_thumb = Some(cthumb);
            canvas_diagnostics = Some(diag);
        } else {
            let mut diag = CanvasVisualDiagnostics {
                css_rect: (rect.left, rect.top, rect.width, rect.height),
                backing_size: backing,
                dpr,
                css_opacity: opacity,
                css_visible,
                offscreen,
                transparent_or_hidden: !css_visible || opacity <= 0.02,
                incorrect_size: rect.width < 120.0
                    || rect.height < 90.0
                    || backing.0 < 120
                    || backing.1 < 90,
                looks_blank: true,
                ..Default::default()
            };
            if offscreen {
                diag.diagnostic_notes
                    .push("canvas находится вне видимой области экрана (offscreen)".into());
            }
            canvas_diagnostics = Some(diag);
        }
    }

    let fps_measured = if opts.fps_probe {
        let fps_js = r#"new Promise(resolve => {
          let frames = 0;
          const t0 = performance.now();
          function tick() {
            frames++;
            const dt = performance.now() - t0;
            if (dt >= 1200) {
              resolve(JSON.stringify({ fps: frames * 1000 / dt, frames, dt }));
            } else {
              requestAnimationFrame(tick);
            }
          }
          requestAnimationFrame(tick);
        })"#;
        bidi.eval_json(&ctx, fps_js, true)
            .ok()
            .and_then(|v| v["fps"].as_f64())
    } else {
        None
    };

    let mut drag_diff_pct = None;
    let mut wheel_diff_pct = None;
    let mut control_diff_pct = None;
    let cx = canvases
        .first()
        .and_then(|c| c["cx"].as_i64())
        .map(|v| v.clamp(20, (w as i64).saturating_sub(20).max(20)) as i32)
        .unwrap_or((w / 2) as i32);
    let cy = canvases
        .first()
        .and_then(|c| c["cy"].as_i64())
        .map(|v| v.clamp(20, (h as i64).saturating_sub(20).max(20)) as i32)
        .unwrap_or((h / 2) as i32);

    if opts.drag_test && canvas_count > 0 {
        let _ = bidi.call(
            "input.performActions",
            json!({
                "context": ctx,
                "actions": [{
                    "type": "pointer",
                    "id": "kaic-mouse",
                    "parameters": { "pointerType": "mouse" },
                    "actions": [
                        { "type": "pointerMove", "x": cx, "y": cy, "duration": 20 },
                        { "type": "pointerDown", "button": 0 },
                        { "type": "pointerMove", "x": (cx + 160).min(w as i32 - 20), "y": (cy - 90).max(20), "duration": 140 },
                        { "type": "pointerUp", "button": 0 }
                    ]
                }]
            }),
        );
        std::thread::sleep(Duration::from_millis(350));
        if let Ok(after_png) = bidi.capture_png(&ctx)
            && let Ok((_, after_thumb)) = analyze_screenshot_pixels(&after_png)
        {
            drag_diff_pct = Some(frame_diff_percent(&base_thumb, &after_thumb));
            if let (Some(diag), Some(rect), Some(bct)) = (
                canvas_diagnostics.as_mut(),
                primary_canvas_rect.as_ref(),
                base_canvas_thumb.as_ref(),
            ) && let Ok((crop_img, _)) = crop_canvas_from_png(&after_png, rect, (w, h))
            {
                let after_ct = compute_frame_thumb(&crop_img);
                diag.canvas_drag_diff_pct = Some(frame_diff_percent(bct, &after_ct));
            }
        }
    }

    if opts.wheel_test && canvas_count > 0 {
        let before_wheel_png = bidi.capture_png(&ctx).ok();
        let before_wheel = before_wheel_png
            .as_deref()
            .and_then(|b| analyze_screenshot_pixels(b).ok())
            .map(|(_, t)| t);
        let before_wheel_canvas = before_wheel_png.as_deref().and_then(|b| {
            primary_canvas_rect
                .as_ref()
                .and_then(|rect| crop_canvas_from_png(b, rect, (w, h)).ok())
                .map(|(img, _)| compute_frame_thumb(&img))
        });
        let _ = bidi.call(
            "input.performActions",
            json!({
                "context": ctx,
                "actions": [{
                    "type": "wheel",
                    "id": "kaic-wheel",
                    "actions": [
                        { "type": "scroll", "x": cx, "y": cy, "deltaX": 0, "deltaY": 360, "duration": 40 },
                        { "type": "scroll", "x": cx, "y": cy, "deltaX": 0, "deltaY": 360, "duration": 40 }
                    ]
                }]
            }),
        );
        std::thread::sleep(Duration::from_millis(350));
        if let Some(bt) = before_wheel
            && let Ok(after_png) = bidi.capture_png(&ctx)
            && let Ok((_, after_thumb)) = analyze_screenshot_pixels(&after_png)
        {
            wheel_diff_pct = Some(frame_diff_percent(&bt, &after_thumb));
            if let (Some(diag), Some(rect), Some(bct)) = (
                canvas_diagnostics.as_mut(),
                primary_canvas_rect.as_ref(),
                before_wheel_canvas.as_ref(),
            ) && let Ok((crop_img, _)) = crop_canvas_from_png(&after_png, rect, (w, h))
            {
                let after_ct = compute_frame_thumb(&crop_img);
                diag.canvas_wheel_diff_pct = Some(frame_diff_percent(bct, &after_ct));
            }
        }
    }

    if opts.controls_test && controls_found > 0 {
        let before_ctrl_png = bidi.capture_png(&ctx).ok();
        let before_ctrl = before_ctrl_png
            .as_deref()
            .and_then(|b| analyze_screenshot_pixels(b).ok())
            .map(|(_, t)| t);
        let before_ctrl_canvas = before_ctrl_png.as_deref().and_then(|b| {
            primary_canvas_rect
                .as_ref()
                .and_then(|rect| crop_canvas_from_png(b, rect, (w, h)).ok())
                .map(|(img, _)| compute_frame_thumb(&img))
        });
        let adjust_js = r#"(function(){
          const sliders = Array.from(document.querySelectorAll('input[type="range"]'));
          if (!sliders.length) return JSON.stringify({changed:0});
          let changed = 0;
          for (const s of sliders.slice(0, 2)) {
            const min = parseFloat(s.min || '0');
            const max = parseFloat(s.max || '100');
            const cur = parseFloat(s.value || '0');
            const next = Math.abs(cur - max) > Math.abs(cur - min) ? max : min;
            const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
            if (setter) setter.call(s, String(next)); else s.value = String(next);
            s.dispatchEvent(new Event('input', { bubbles: true }));
            s.dispatchEvent(new Event('change', { bubbles: true }));
            changed++;
          }
          return JSON.stringify({changed});
        })()"#;
        let _ = bidi.eval_json(&ctx, adjust_js, false);
        std::thread::sleep(Duration::from_millis(450));
        if let Some(bt) = before_ctrl
            && let Ok(after_png) = bidi.capture_png(&ctx)
            && let Ok((_, after_thumb)) = analyze_screenshot_pixels(&after_png)
        {
            let full_diff = frame_diff_percent(&bt, &after_thumb);
            control_diff_pct = Some(full_diff);
            if let Some(diag) = canvas_diagnostics.as_mut() {
                diag.ui_control_diff_pct = Some(full_diff);
                if let (Some(rect), Some(bct)) =
                    (primary_canvas_rect.as_ref(), before_ctrl_canvas.as_ref())
                    && let Ok((crop_img, _)) = crop_canvas_from_png(&after_png, rect, (w, h))
                {
                    let after_ct = compute_frame_thumb(&crop_img);
                    let cdiff = frame_diff_percent(bct, &after_ct);
                    diag.canvas_control_diff_pct = Some(cdiff);
                    if full_diff > 0.3 && cdiff < 0.05 {
                        diag.ui_only_activity_detected = true;
                        diag.diagnostic_notes.push(format!(
                            "UI обновился ({full_diff:.2}%), но <canvas> НЕ перерисовался ({cdiff:.2}%) — проверь привязку uniforms/состояния контролов к WebGL-рендеру"
                        ));
                    }
                }
            }
            let _ = save_browser_screenshots(guard, "after-controls", &after_png);
        }
    }

    let mut resize_checks = Vec::new();
    for &(rw, rh) in opts.resize_viewports.iter().take(4) {
        let rw = rw.clamp(320, 3840);
        let rh = rh.clamp(240, 2160);
        let _ = bidi.call(
            "browsingContext.setViewport",
            json!({ "context": ctx, "viewport": { "width": rw, "height": rh } }),
        );
        std::thread::sleep(Duration::from_millis(350));
        let rprobe = bidi.eval_json(
            &ctx,
            r#"(function(){
              const c = document.querySelector('canvas');
              const cr = c ? c.getBoundingClientRect() : { left: 0, top: 0, width: 0, height: 0 };
              return JSON.stringify({
                innerWidth: window.innerWidth,
                innerHeight: window.innerHeight,
                scrollWidth: document.documentElement.scrollWidth,
                cl: cr.left, ct: cr.top, cw: cr.width, ch: cr.height
              });
            })()"#,
            false,
        )?;
        let iw = rprobe["innerWidth"].as_u64().unwrap_or(0) as u32;
        let ih = rprobe["innerHeight"].as_u64().unwrap_or(0) as u32;
        let sw = rprobe["scrollWidth"].as_u64().unwrap_or(0) as u32;
        let cl = rprobe["cl"].as_f64().unwrap_or(0.0) as f32;
        let ct = rprobe["ct"].as_f64().unwrap_or(0.0) as f32;
        let cw = rprobe["cw"].as_f64().unwrap_or(0.0) as f32;
        let ch = rprobe["ch"].as_f64().unwrap_or(0.0) as f32;
        let mut canvas_looks_blank = None;
        let mut canvas_diff_after_resize_pct = None;
        let rshot = bidi
            .capture_png(&ctx)
            .ok()
            .and_then(|png| {
                if cw >= 8.0 && ch >= 8.0 {
                    let rrect = CanvasRect {
                        left: cl,
                        top: ct,
                        width: cw,
                        height: ch,
                    };
                    if let Ok((crop_img, _)) = crop_canvas_from_png(&png, &rrect, (rw, rh)) {
                        let (rdiag, rthumb) = analyze_canvas_image(
                            &crop_img,
                            &rrect,
                            (cw as u32, ch as u32),
                            1.0,
                            1.0,
                            true,
                            false,
                        );
                        canvas_looks_blank = Some(rdiag.looks_blank);
                        if let Some(bct) = base_canvas_thumb.as_ref() {
                            canvas_diff_after_resize_pct = Some(frame_diff_percent(bct, &rthumb));
                        }
                    }
                }
                save_browser_screenshots(guard, &format!("resize-{rw}x{rh}"), &png).ok()
            })
            .map(|(rel, _)| rel);
        resize_checks.push(ResizeCheck {
            width: rw,
            height: rh,
            inner_width: iw,
            inner_height: ih,
            scroll_width: sw,
            horizontal_overflow: sw > iw.saturating_add(4),
            canvas_width: cw,
            canvas_height: ch,
            canvas_looks_blank,
            canvas_diff_after_resize_pct,
            screenshot_rel: rshot,
        });
    }

    // Дренаж возможных поздних async log.entryAdded событий из JS.
    let _ = bidi.eval_json(&ctx, "JSON.stringify({flushed:true})", false);

    let mut issues = Vec::new();
    if !bidi.js_errors.is_empty() {
        issues.push(format!("Uncaught JS ошибок: {}", bidi.js_errors.len()));
    }
    if !bidi.console_errors.is_empty() {
        issues.push(format!("console.error: {}", bidi.console_errors.len()));
    }
    let blocking_net_errors = count_blocking_network_errors(&bidi.network_errors);
    if blocking_net_errors > 0 {
        issues.push(format!("Сетевых ошибок HTTP/fetch: {blocking_net_errors}"));
    }
    if opts.expect_canvas && canvas_count == 0 {
        issues.push("На странице не найден <canvas>".into());
    }
    if opts.expect_canvas && webgl_version.is_none() {
        issues.push("Контекст WebGL/WebGL2 на <canvas> не инициализирован".into());
    }
    if opts.expect_canvas
        && canvases
            .iter()
            .any(|c| c["ver"].as_str().is_some() && c["offscreen"].as_bool() == Some(true))
    {
        issues.push(
            "WebGL <canvas> находится вне видимой области viewport (offscreen) — монтируй renderer.domElement внутрь контейнера #root, а не в document.body после #root!".into(),
        );
    }
    if let Some(ref cdiag) = canvas_diagnostics {
        if opts.expect_canvas && cdiag.transparent_or_hidden {
            issues.push(format!(
                "WebGL <canvas> скрыт или прозрачен (opacity={:.2}, visible={})",
                cdiag.css_opacity, cdiag.css_visible
            ));
        }
        if opts.expect_canvas && cdiag.incorrect_size {
            issues.push(format!(
                "Некорректный размер <canvas> (css={:.0}×{:.0}, backing={}×{})",
                cdiag.css_rect.2, cdiag.css_rect.3, cdiag.backing_size.0, cdiag.backing_size.1
            ));
        }
        if opts.expect_canvas && cdiag.uniform_color {
            issues.push(format!(
                "<canvas> залит одним цветом без видимой геометрии (dynamic_range={:.1}, grad={:.2})",
                cdiag.dynamic_range, cdiag.spatial_gradient_mean
            ));
        } else if opts.expect_canvas && cdiag.looks_blank {
            issues.push(format!(
                "<canvas> выглядит пустым/чёрным (mean_luma={:.1}, p99={:.1}, grad={:.2})",
                cdiag.mean_luma, cdiag.p99_luma, cdiag.spatial_gradient_mean
            ));
        }
        if cdiag.ui_only_activity_detected {
            issues.push(format!(
                "После изменения контролов обновился только UI ({:.2}%), но <canvas> НЕ изменился ({:.2}%)",
                cdiag.ui_control_diff_pct.unwrap_or(0.0),
                cdiag.canvas_control_diff_pct.unwrap_or(0.0)
            ));
        }
    } else if pixel_stats.looks_blank {
        issues.push(format!(
            "Скриншот выглядит пустым/одноцветным (mean_luma={:.1}, std={:.1}, non_black={:.2}%)",
            pixel_stats.mean_luma, pixel_stats.luma_std, pixel_stats.non_black_pct
        ));
    }
    for rc in &resize_checks {
        if rc.horizontal_overflow {
            issues.push(format!(
                "Горизонтальное переполнение при {}x{} (scrollWidth={} > innerWidth={})",
                rc.width, rc.height, rc.scroll_width, rc.inner_width
            ));
        }
        if opts.expect_canvas && (rc.canvas_width < 200.0 || rc.canvas_height < 150.0) {
            issues.push(format!(
                "Canvas схлопнулся при {}x{} ({:.0}x{:.0})",
                rc.width, rc.height, rc.canvas_width, rc.canvas_height
            ));
        }
        if opts.expect_canvas && rc.canvas_looks_blank == Some(true) {
            issues.push(format!(
                "Canvas стал пустым/одноцветным после ресайза до {}x{}",
                rc.width, rc.height
            ));
        }
    }

    let ok = issues.is_empty();
    let summary_ru = if ok {
        format!(
            "browser_check OK: {} (WebGL={}, FPS={}, drag_diff={:?}, wheel_diff={:?}, controls={}, shot={})",
            url.as_str(),
            webgl_version.as_deref().unwrap_or("none"),
            fps_measured
                .map(|v| format!("{v:.1}"))
                .unwrap_or_else(|| "n/a".into()),
            drag_diff_pct.map(|v| format!("{v:.1}%")),
            wheel_diff_pct.map(|v| format!("{v:.1}%")),
            controls_found,
            screenshot_rel
        )
    } else {
        format!("browser_check FAIL: {}", issues.join("; "))
    };

    let server_log_tail = read_server_log_tail_for_url(guard.root(), &url, 15);
    Ok(BrowserInspectReport {
        ok,
        url: url.to_string(),
        title,
        ready_state,
        console_errors: bidi.console_errors,
        console_warnings: bidi.console_warnings,
        console_logs: bidi.console_logs,
        js_errors: bidi.js_errors,
        network_errors: bidi.network_errors,
        server_log_tail,
        issues,
        canvas_count,
        root_html_len,
        canvas_backing_size,
        webgl_version,
        webgl_renderer,
        fps_measured,
        drag_diff_pct,
        wheel_diff_pct,
        control_diff_pct,
        controls_found,
        body_text_sample,
        pixel_stats: Some(pixel_stats),
        canvas_diagnostics,
        resize_checks,
        screenshot_rel: Some(screenshot_rel),
        screenshot_vlm_path: Some(screenshot_vlm_path),
        summary_ru,
    })
}

fn count_blocking_network_errors(network_errors: &[String]) -> usize {
    network_errors
        .iter()
        .filter(|e| !e.contains("/favicon.ico"))
        .count()
}

fn base64_decode(input: &str) -> Result<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    let mut i = 0usize;
    while i + 3 < clean.len() {
        let a = val(clean[i]).context("Invalid base64")?;
        let b = val(clean[i + 1]).context("Invalid base64")?;
        let c = if clean[i + 2] == b'=' {
            None
        } else {
            Some(val(clean[i + 2]).context("Invalid base64")?)
        };
        let d = if clean[i + 3] == b'=' {
            None
        } else {
            Some(val(clean[i + 3]).context("Invalid base64")?)
        };
        out.push((a << 2) | (b >> 4));
        if let Some(cv) = c {
            out.push(((b & 0x0f) << 4) | (cv >> 2));
            if let Some(dv) = d {
                out.push(((cv & 0x03) << 6) | dv);
            }
        }
        i += 4;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    #[test]
    fn validates_loopback_urls_and_rejects_external_hosts() {
        assert!(validate_loopback_url("http://127.0.0.1:4173/").is_ok());
        assert!(validate_loopback_url("http://localhost:5173/app").is_ok());
        assert!(validate_loopback_url("http://[::1]:8080/").is_ok());
        assert!(validate_loopback_url("https://example.com/").is_err());
        assert!(validate_loopback_url("http://192.168.1.10:3000/").is_err());
        assert!(validate_loopback_url("file:///etc/passwd").is_err());
    }

    #[test]
    fn pixel_stats_detects_blank_vs_rendered_scene() {
        let blank = RgbImage::from_pixel(160, 90, Rgb([0, 0, 0]));
        let mut buf_blank = Vec::new();
        DynamicImage::ImageRgb8(blank)
            .write_to(&mut std::io::Cursor::new(&mut buf_blank), ImageFormat::Png)
            .unwrap();
        let (st_blank, _) = analyze_screenshot_pixels(&buf_blank).unwrap();
        assert!(st_blank.looks_blank);

        let mut scene = RgbImage::from_pixel(160, 90, Rgb([5, 7, 15]));
        for y in 30..60 {
            for x in 40..120 {
                scene.put_pixel(x, y, Rgb([250, 145, 40]));
            }
        }
        let mut buf_scene = Vec::new();
        DynamicImage::ImageRgb8(scene)
            .write_to(&mut std::io::Cursor::new(&mut buf_scene), ImageFormat::Png)
            .unwrap();
        let (st_scene, _) = analyze_screenshot_pixels(&buf_scene).unwrap();
        assert!(!st_scene.looks_blank);
        assert!(st_scene.warm_pct > 10.0);
        assert!(st_scene.non_black_pct > 10.0);
    }

    #[test]
    fn static_server_serves_files_and_blocks_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("index.html"), b"<h1>hello</h1>").unwrap();
        let port = pick_free_port().unwrap();
        let root = tmp.path().to_path_buf();
        std::thread::spawn(move || {
            let _ = run_static_server(&root, port);
        });
        std::thread::sleep(Duration::from_millis(120));

        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains("<h1>hello</h1>"));

        let mut s2 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s2.write_all(
            b"GET /../etc/passwd HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        let mut resp2 = String::new();
        s2.read_to_string(&mut resp2).unwrap();
        assert!(resp2.starts_with("HTTP/1.1 403 Forbidden"));
    }

    #[test]
    fn base64_decode_roundtrip_matches_attachments() {
        let sample = b"KAIC WebDriver BiDi screenshot payload \x00\xff\x7f";
        let enc = crate::attachments::base64_encode(sample);
        assert_eq!(base64_decode(&enc).unwrap(), sample);
    }

    #[test]
    fn bidi_records_console_logs_network_errors_and_ignores_favicon_blocker() {
        let mut errs = Vec::new();
        let mut warns = Vec::new();
        let mut logs = Vec::new();
        let mut js_errs = Vec::new();
        let mut net_errs = Vec::new();

        BidiSession::record_event_into(
            &mut errs,
            &mut warns,
            &mut logs,
            &mut js_errs,
            &mut net_errs,
            &json!({
                "method": "log.entryAdded",
                "params": { "type": "console", "level": "info", "text": "WebGL2 ready" }
            }),
        );
        BidiSession::record_event_into(
            &mut errs,
            &mut warns,
            &mut logs,
            &mut js_errs,
            &mut net_errs,
            &json!({
                "method": "network.responseCompleted",
                "params": {
                    "request": { "method": "GET", "url": "http://127.0.0.1:4173/favicon.ico" },
                    "response": { "status": 404, "url": "http://127.0.0.1:4173/favicon.ico" }
                }
            }),
        );
        BidiSession::record_event_into(
            &mut errs,
            &mut warns,
            &mut logs,
            &mut js_errs,
            &mut net_errs,
            &json!({
                "method": "network.responseCompleted",
                "params": {
                    "request": { "method": "GET", "url": "http://127.0.0.1:4173/assets/main.js" },
                    "response": { "status": 500, "url": "http://127.0.0.1:4173/assets/main.js" }
                }
            }),
        );
        BidiSession::record_event_into(
            &mut errs,
            &mut warns,
            &mut logs,
            &mut js_errs,
            &mut net_errs,
            &json!({
                "method": "network.fetchError",
                "params": {
                    "request": { "url": "http://127.0.0.1:4173/shader.frag" },
                    "errorText": "NS_ERROR_CONNECTION_REFUSED"
                }
            }),
        );

        assert_eq!(logs, vec!["WebGL2 ready"]);
        assert_eq!(net_errs.len(), 3);
        assert_eq!(count_blocking_network_errors(&net_errs), 2);
    }

    #[test]
    fn static_server_writes_404_log_and_read_server_logs_returns_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let dist = tmp.path().join("dist");
        fs::create_dir_all(&dist).unwrap();
        fs::write(dist.join("index.html"), b"ok").unwrap();
        let kaic_dir = tmp.path().join(".kaic");
        fs::create_dir_all(&kaic_dir).unwrap();
        let port = pick_free_port().unwrap();
        let log_file = kaic_dir.join(format!("serve-static-{port}.log"));
        let log_clone = log_file.clone();
        std::thread::spawn(move || {
            let _ = run_static_server_with_log(&dist, port, Some(&log_clone));
        });
        std::thread::sleep(Duration::from_millis(120));

        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(b"GET /missing.js HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 404 Not Found"));
        std::thread::sleep(Duration::from_millis(50));

        let guard = WorkspaceGuard::new(tmp.path()).unwrap();
        let tail = read_server_logs(&guard, Some(port), 20).unwrap();
        assert!(
            tail.contains("404 GET /missing.js"),
            "unexpected log: {tail}"
        );
    }

    #[test]
    fn canvas_diagnostics_distinguishes_dark_valid_scene_and_uniform_and_ui_only_diff() {
        // 1) Одноцветный тёмный canvas -> uniform_color & looks_blank.
        let flat = RgbImage::from_pixel(320, 180, Rgb([4, 4, 8]));
        let rect = CanvasRect {
            left: 0.0,
            top: 0.0,
            width: 320.0,
            height: 180.0,
        };
        let (d_flat, _) = analyze_canvas_image(&flat, &rect, (320, 180), 1.0, 1.0, true, false);
        assert!(d_flat.uniform_color);
        assert!(d_flat.looks_blank);

        // 2) Намеренно тёмная космическая сцена с чёрной тенью в центре и ярким оранжевым кольцом -> НЕ пустая!
        let mut bh = RgbImage::from_pixel(320, 180, Rgb([3, 4, 10]));
        let (cx, cy) = (160.0f32, 90.0f32);
        for y in 0..180u32 {
            for x in 0..320u32 {
                let r = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
                if r >= 24.0 && r <= 48.0 {
                    bh.put_pixel(x, y, Rgb([250, 155, 45]));
                }
            }
        }
        let (d_bh, _) = analyze_canvas_image(&bh, &rect, (320, 180), 1.0, 1.0, true, false);
        assert!(!d_bh.uniform_color);
        assert!(!d_bh.looks_blank);
        assert!(d_bh.dark_scene_valid);
        assert!(d_bh.center_dark_pct > 90.0);
        assert!(d_bh.inner_ring_bright_pct > 5.0);
        assert!(d_bh.center_to_ring_contrast > 100.0);
        assert!(d_bh.clipped_white_pct < 0.1);

        // 2b) Пересвеченный «белый бублик» детектируется по clipped_white_pct > 6%.
        let mut blown = RgbImage::from_pixel(320, 180, Rgb([2, 2, 4]));
        for y in 0..180u32 {
            for x in 0..320u32 {
                let r = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
                if r >= 24.0 && r <= 72.0 {
                    blown.put_pixel(x, y, Rgb([255, 255, 255]));
                }
            }
        }
        let (d_blown, _) = analyze_canvas_image(&blown, &rect, (320, 180), 1.0, 1.0, true, false);
        assert!(
            d_blown.clipped_white_pct > 6.0,
            "expected clipped_white_pct > 6%, got {}",
            d_blown.clipped_white_pct
        );
        assert!(
            d_blown
                .diagnostic_notes
                .iter()
                .any(|n| n.contains("пересвет")),
            "missing overexposure note: {:?}",
            d_blown.diagnostic_notes
        );

        // 3) Кроп canvas отдельно от яркой правой панели UI.
        let mut full = RgbImage::from_pixel(400, 200, Rgb([2, 2, 5]));
        for y in 0..200u32 {
            for x in 300..400u32 {
                full.put_pixel(x, y, Rgb([220, 220, 220]));
            }
        }
        let mut full_png = Vec::new();
        DynamicImage::ImageRgb8(full)
            .write_to(&mut std::io::Cursor::new(&mut full_png), ImageFormat::Png)
            .unwrap();
        let crect = CanvasRect {
            left: 0.0,
            top: 0.0,
            width: 300.0,
            height: 200.0,
        };
        let (cropped, _) = crop_canvas_from_png(&full_png, &crect, (400, 200)).unwrap();
        assert_eq!(cropped.dimensions(), (300, 200));
        let (d_crop, _) = analyze_canvas_image(&cropped, &crect, (300, 200), 1.0, 1.0, true, false);
        assert!(d_crop.uniform_color);
        assert!(d_crop.looks_blank);
    }
}

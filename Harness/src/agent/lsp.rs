//! Нативный LSP-клиент (JSON-RPC 2.0 по stdio) для KAIC Harness:
//! - Диагностика (`textDocument/publishDiagnostics`), определения (`definition`),
//!   ссылки (`references`), подсказки (`hover`);
//! - Инкрементальная синхронизация открытых документов (`didOpen` + `didChange` с UTF-16 range);
//! - Контроль жизненного цикла дочернего языкового сервера и мгновенная отмена по `Cancel`.

use super::policy::WorkspaceGuard;
use super::providers::find_in_path;
use crate::network::Cancel;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{Arc, Condvar, Mutex, OnceLock, mpsc},
    time::{Duration, Instant},
};

const LSP_REQUEST_TIMEOUT_MS: u64 = 5_000;
const LSP_DIAGNOSTICS_WAIT_MS: u64 = 1_500;
const MAX_LSP_DOC_BYTES: u64 = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LspAction {
    Diagnostics,
    Definition,
    References,
    Hover,
}

impl LspAction {
    pub fn parse_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "diagnostics" | "diag" | "diags" => Ok(Self::Diagnostics),
            "definition" | "def" | "goto_definition" => Ok(Self::Definition),
            "references" | "refs" | "find_references" => Ok(Self::References),
            "hover" | "type" | "info" => Ok(Self::Hover),
            other => bail!(
                "Неизвестное действие LSP «{other}» (ожидалось: diagnostics, definition, references, hover)"
            ),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Diagnostics => "diagnostics",
            Self::Definition => "definition",
            Self::References => "references",
            Self::Hover => "hover",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LspServerInfo {
    pub language: &'static str,
    pub program: &'static str,
    pub available: bool,
    pub binary_path: Option<String>,
}

/// Проверяет наличие поддерживаемых языковых серверов в `PATH`.
pub fn probe_lsp_servers() -> Vec<LspServerInfo> {
    [
        ("rust", "rust-analyzer"),
        ("c_cpp", "clangd"),
        ("python", "pyright-langserver"),
        ("python_fallback", "pylsp"),
        ("go", "gopls"),
        ("typescript_javascript", "typescript-language-server"),
    ]
    .into_iter()
    .map(|(language, program)| {
        let found = find_in_path(program);
        LspServerInfo {
            language,
            program,
            available: found.is_some(),
            binary_path: found.map(|p| p.display().to_string()),
        }
    })
    .collect()
}

fn server_spec_for_path(path: &Path) -> Result<(&'static str, String, Vec<String>)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "rs" => Ok(("rust", "rust-analyzer".into(), vec![])),
        "c" | "h" => Ok((
            "c",
            "clangd".into(),
            vec!["--background-index=false".into(), "--log=error".into()],
        )),
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => Ok((
            "cpp",
            "clangd".into(),
            vec!["--background-index=false".into(), "--log=error".into()],
        )),
        "py" | "pyi" => {
            if find_in_path("pyright-langserver").is_some() {
                Ok((
                    "python",
                    "pyright-langserver".into(),
                    vec!["--stdio".into()],
                ))
            } else {
                Ok(("python", "pylsp".into(), vec![]))
            }
        }
        "go" => Ok(("go", "gopls".into(), vec![])),
        "ts" | "tsx" => Ok((
            "typescript",
            "typescript-language-server".into(),
            vec!["--stdio".into()],
        )),
        "js" | "jsx" | "mjs" | "cjs" => Ok((
            "javascript",
            "typescript-language-server".into(),
            vec!["--stdio".into()],
        )),
        _ => bail!(
            "Нет конфигурации LSP для расширения файла «{}»",
            path.display()
        ),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspDiagnostic {
    pub severity: String,
    pub line: usize,
    pub character: usize,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspLocation {
    pub path: String,
    pub line: usize,
    pub character: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LspQueryRequest {
    pub action: LspAction,
    pub path: String,
    /// 1-based номер строки (для definition / references / hover)
    #[serde(default)]
    pub line: Option<usize>,
    /// 1-based колонка (для definition / references / hover)
    #[serde(default)]
    pub character: Option<usize>,
    #[serde(default)]
    pub max_results: Option<usize>,
    /// Опциональное переопределение сервера (для детерминированного мок-тестирования)
    #[serde(skip)]
    pub server_override: Option<(String, Vec<String>)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LspQueryResult {
    pub server_program: String,
    pub language_id: String,
    pub document_version: i32,
    pub sync_mode: String,
    pub diagnostics: Vec<LspDiagnostic>,
    pub locations: Vec<LspLocation>,
    pub hover_text: Option<String>,
}

fn path_to_file_uri(path: &Path) -> String {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    url::Url::from_file_path(&abs)
        .map(|u| u.to_string())
        .unwrap_or_else(|_| format!("file://{}", abs.display()))
}

fn file_uri_to_rel(uri: &str, ws_root: &Path) -> String {
    if let Ok(parsed) = url::Url::parse(uri)
        && parsed.scheme() == "file"
        && let Ok(fp) = parsed.to_file_path()
    {
        let canon = fp.canonicalize().unwrap_or(fp);
        let root_canon = ws_root
            .canonicalize()
            .unwrap_or_else(|_| ws_root.to_path_buf());
        if let Ok(rel) = canon.strip_prefix(&root_canon) {
            return rel.to_string_lossy().into_owned();
        }
        return canon.display().to_string();
    }
    uri.to_string()
}

/// Преобразует байтовое смещение в UTF-8 тексте в `(line_0based, utf16_col_0based)` по спецификации LSP.
fn byte_offset_to_lsp_pos(text: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(text.len());
    let slice = &text[..clamped];
    let mut line = 0usize;
    let mut col_utf16 = 0usize;
    for ch in slice.chars() {
        if ch == '\n' {
            line += 1;
            col_utf16 = 0;
        } else {
            col_utf16 += ch.len_utf16();
        }
    }
    (line, col_utf16)
}

/// Вычисляет минимальное инкрементальное изменение (`TextDocumentContentChangeEvent`) между двумя версиями файла.
pub fn compute_incremental_change(old_text: &str, new_text: &str) -> Value {
    let mut start_byte = 0usize;
    for (a, b) in old_text.chars().zip(new_text.chars()) {
        if a != b {
            break;
        }
        start_byte += a.len_utf8();
    }

    let old_tail = &old_text[start_byte..];
    let new_tail = &new_text[start_byte..];
    let mut common_suffix_bytes = 0usize;
    for (a, b) in old_tail.chars().rev().zip(new_tail.chars().rev()) {
        if a != b {
            break;
        }
        common_suffix_bytes += a.len_utf8();
    }

    let old_end = old_text
        .len()
        .saturating_sub(common_suffix_bytes)
        .max(start_byte);
    let new_end = new_text
        .len()
        .saturating_sub(common_suffix_bytes)
        .max(start_byte);

    let (start_line, start_char) = byte_offset_to_lsp_pos(old_text, start_byte);
    let (end_line, end_char) = byte_offset_to_lsp_pos(old_text, old_end);
    json!({
        "range": {
            "start": { "line": start_line, "character": start_char },
            "end": { "line": end_line, "character": end_char },
        },
        "text": &new_text[start_byte..new_end],
    })
}

fn write_lsp_message(writer: &mut BufWriter<ChildStdin>, msg: &Value) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

fn read_lsp_message(reader: &mut BufReader<ChildStdout>) -> Result<Value> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            bail!("LSP-сервер закрыл stdout");
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = val.trim().parse::<usize>().ok();
        }
    }
    let len = content_length.context("LSP-сообщение не содержит заголовок Content-Length")?;
    if len > 16 * 1024 * 1024 {
        bail!("LSP-сообщение превышает лимит 16 МиБ ({len} байт)");
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

#[derive(Default)]
struct ReaderSharedState {
    pending: HashMap<u64, mpsc::Sender<Value>>,
    diagnostics: HashMap<String, (u64, Vec<LspDiagnostic>)>,
    diag_seq: u64,
    closed: bool,
}

struct LspSession {
    program: String,
    child: Child,
    stdin: BufWriter<ChildStdin>,
    next_id: u64,
    incremental_sync: bool,
    open_docs: HashMap<String, (i32, String)>,
    shared: Arc<(Mutex<ReaderSharedState>, Condvar)>,
}

impl LspSession {
    fn start(workspace: &Path, program: &str, args: &[String]) -> Result<Self> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                let _ = libc::setpgid(0, 0);
                let _ = crate::platform::set_parent_death_signal();
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("Не удалось запустить LSP-сервер «{program}»"))?;
        let stdin = BufWriter::new(child.stdin.take().context("LSP stdin недоступен")?);
        let stdout = child.stdout.take().context("LSP stdout недоступен")?;
        let shared = Arc::new((Mutex::new(ReaderSharedState::default()), Condvar::new()));
        let reader_shared = shared.clone();

        std::thread::spawn(move || {
            let mut br = BufReader::new(stdout);
            while let Ok(msg) = read_lsp_message(&mut br) {
                if let Some(id) = msg.get("id").and_then(|v| v.as_u64())
                    && (msg.get("result").is_some() || msg.get("error").is_some())
                {
                    let (lock, _cv) = &*reader_shared;
                    let tx = lock.lock().unwrap().pending.remove(&id);
                    if let Some(tx) = tx {
                        let _ = tx.send(msg);
                    }
                    continue;
                }
                if msg["method"].as_str() == Some("textDocument/publishDiagnostics") {
                    let params = &msg["params"];
                    if let Some(uri) = params["uri"].as_str() {
                        let list = parse_diagnostics(params["diagnostics"].as_array());
                        let (lock, cv) = &*reader_shared;
                        let mut st = lock.lock().unwrap();
                        st.diag_seq += 1;
                        let seq = st.diag_seq;
                        st.diagnostics.insert(uri.to_string(), (seq, list));
                        cv.notify_all();
                    }
                }
            }
            let (lock, cv) = &*reader_shared;
            let mut st = lock.lock().unwrap();
            st.closed = true;
            st.pending.clear();
            cv.notify_all();
        });

        let mut sess = Self {
            program: program.to_string(),
            child,
            stdin,
            next_id: 1,
            incremental_sync: true,
            open_docs: HashMap::new(),
            shared,
        };
        sess.initialize(workspace)?;
        Ok(sess)
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        cancel: &Cancel,
        timeout_ms: u64,
    ) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let (tx, rx) = mpsc::channel();
        {
            let (lock, _) = &*self.shared;
            let mut st = lock.lock().unwrap();
            if st.closed {
                bail!("LSP-сервер «{}» завершил работу", self.program);
            }
            st.pending.insert(id, tx);
        }
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(e) = write_lsp_message(&mut self.stdin, &payload) {
            let (lock, _) = &*self.shared;
            lock.lock().unwrap().pending.remove(&id);
            return Err(e);
        }

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if cancel.is_cancelled() {
                let (lock, _) = &*self.shared;
                lock.lock().unwrap().pending.remove(&id);
                bail!("LSP-запрос {method} отменён пользователем");
            }
            let now = Instant::now();
            if now >= deadline {
                let (lock, _) = &*self.shared;
                lock.lock().unwrap().pending.remove(&id);
                bail!("Таймаут LSP-запроса {method} ({timeout_ms} мс)");
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            match rx.recv_timeout(wait) {
                Ok(resp) => {
                    if let Some(err) = resp.get("error") {
                        bail!("LSP {method}: ошибка сервера {err}");
                    }
                    return Ok(resp.get("result").cloned().unwrap_or(Value::Null));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let (lock, _) = &*self.shared;
                    if lock.lock().unwrap().closed {
                        bail!("LSP-сервер «{}» неожиданно завершился", self.program);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("LSP-сервер «{}» закрыл канал ответа", self.program);
                }
            }
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        write_lsp_message(&mut self.stdin, &payload)
    }

    fn initialize(&mut self, workspace: &Path) -> Result<()> {
        let root_uri = path_to_file_uri(workspace);
        let init_res = self.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "capabilities": {
                    "textDocument": {
                        "synchronization": {
                            "dynamicRegistration": false,
                            "didSave": true
                        },
                        "publishDiagnostics": {},
                        "hover": { "contentFormat": ["markdown", "plaintext"] },
                        "definition": {},
                        "references": {}
                    }
                }
            }),
            &Cancel::default(),
            LSP_REQUEST_TIMEOUT_MS,
        )?;
        let sync_kind = init_res["capabilities"]["textDocumentSync"]
            .as_i64()
            .or_else(|| init_res["capabilities"]["textDocumentSync"]["change"].as_i64())
            .unwrap_or(2);
        self.incremental_sync = sync_kind == 2;
        self.notify("initialized", json!({}))?;
        Ok(())
    }

    fn sync_document(
        &mut self,
        uri: &str,
        language_id: &str,
        text: &str,
    ) -> Result<(i32, &'static str, u64)> {
        let baseline_seq = {
            let (lock, _) = &*self.shared;
            let st = lock.lock().unwrap();
            st.diagnostics.get(uri).map(|(seq, _)| *seq).unwrap_or(0)
        };
        if let Some((ver, prev_text)) = self.open_docs.get(uri).cloned() {
            if prev_text == text {
                return Ok((ver, "unchanged", baseline_seq));
            }
            let next_ver = ver + 1;
            let (sync_mode, change_event) = if self.incremental_sync {
                ("incremental", compute_incremental_change(&prev_text, text))
            } else {
                ("full", json!({ "text": text }))
            };
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": next_ver },
                    "contentChanges": [change_event],
                }),
            )?;
            self.open_docs
                .insert(uri.to_string(), (next_ver, text.to_string()));
            Ok((next_ver, sync_mode, baseline_seq))
        } else {
            self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": language_id,
                        "version": 1,
                        "text": text,
                    }
                }),
            )?;
            self.open_docs
                .insert(uri.to_string(), (1, text.to_string()));
            Ok((1, "opened", baseline_seq))
        }
    }

    fn wait_for_diagnostics(
        &self,
        uri: &str,
        prev_seq: u64,
        expect_fresh: bool,
        cancel: &Cancel,
    ) -> Vec<LspDiagnostic> {
        let (lock, cv) = &*self.shared;
        let deadline = Instant::now()
            + Duration::from_millis(if expect_fresh {
                LSP_DIAGNOSTICS_WAIT_MS
            } else {
                150
            });
        let mut st = lock.lock().unwrap();
        loop {
            if let Some((seq, list)) = st.diagnostics.get(uri)
                && (!expect_fresh || *seq > prev_seq)
            {
                return list.clone();
            }
            let now = Instant::now();
            if cancel.is_cancelled() || st.closed || now >= deadline {
                return st
                    .diagnostics
                    .get(uri)
                    .map(|(_, list)| list.clone())
                    .unwrap_or_default();
            }
            let step_wait = (deadline - now).min(Duration::from_millis(50));
            let (guard, _) = cv.wait_timeout(st, step_wait).unwrap();
            st = guard;
        }
    }
}

impl Drop for LspSession {
    fn drop(&mut self) {
        let _ = self.notify("shutdown", Value::Null);
        let _ = self.notify("exit", Value::Null);
        let pid = self.child.id();
        if pid > 0 {
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
        let _ = self.child.wait();
    }
}

fn parse_diagnostics(arr: Option<&Vec<Value>>) -> Vec<LspDiagnostic> {
    let Some(arr) = arr else {
        return Vec::new();
    };
    arr.iter()
        .map(|d| {
            let severity = match d["severity"].as_u64() {
                Some(1) => "error",
                Some(2) => "warning",
                Some(3) => "info",
                Some(4) => "hint",
                _ => "diagnostic",
            }
            .to_string();
            let line = d["range"]["start"]["line"].as_u64().unwrap_or(0) as usize + 1;
            let character = d["range"]["start"]["character"].as_u64().unwrap_or(0) as usize + 1;
            let message = d["message"].as_str().unwrap_or("").trim().to_string();
            let code = d.get("code").and_then(|c| {
                c.as_str()
                    .map(str::to_string)
                    .or_else(|| c.as_i64().map(|n| n.to_string()))
            });
            LspDiagnostic {
                severity,
                line,
                character,
                message,
                code,
            }
        })
        .collect()
}

fn parse_locations(val: &Value, ws_root: &Path, limit: usize) -> Vec<LspLocation> {
    let items: Vec<&Value> = if let Some(arr) = val.as_array() {
        arr.iter().collect()
    } else if val.is_object() {
        vec![val]
    } else {
        vec![]
    };
    let mut out = Vec::new();
    for item in items.into_iter().take(limit) {
        let uri = item["uri"].as_str().or_else(|| item["targetUri"].as_str());
        let range = item
            .get("range")
            .or_else(|| item.get("targetSelectionRange"))
            .or_else(|| item.get("targetRange"));
        let Some(uri) = uri else {
            continue;
        };
        let line = range.and_then(|r| r["start"]["line"].as_u64()).unwrap_or(0) as usize + 1;
        let character = range
            .and_then(|r| r["start"]["character"].as_u64())
            .unwrap_or(0) as usize
            + 1;
        out.push(LspLocation {
            path: file_uri_to_rel(uri, ws_root),
            line,
            character,
            preview: None,
        });
    }
    out
}

fn extract_hover_text(val: &Value) -> Option<String> {
    let contents = val.get("contents")?;
    if let Some(s) = contents.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if let Some(s) = contents["value"].as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if let Some(arr) = contents.as_array() {
        let parts: Vec<String> = arr
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .or_else(|| item["value"].as_str().map(str::to_string))
            })
            .filter(|s| !s.trim().is_empty())
            .collect();
        if !parts.is_empty() {
            return Some(parts.join("\n"));
        }
    }
    None
}

type SessionKey = (PathBuf, String);
static LSP_SESSIONS: OnceLock<Mutex<HashMap<SessionKey, LspSession>>> = OnceLock::new();

fn session_pool() -> &'static Mutex<HashMap<SessionKey, LspSession>> {
    LSP_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Выполняет LSP-операцию (`diagnostics`, `definition`, `references`, `hover`) над файлом внутри workspace.
pub fn query_lsp(
    guard: &WorkspaceGuard,
    req: &LspQueryRequest,
    cancel: &Cancel,
) -> Result<LspQueryResult> {
    let (file, rel) = guard.open_read_no_follow(&req.path)?;
    let mut bytes = Vec::new();
    file.take(MAX_LSP_DOC_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_LSP_DOC_BYTES {
        bail!("Файл {rel} слишком велик для LSP ({} байт)", bytes.len());
    }
    if bytes.contains(&0) {
        bail!("Бинарный файл {rel} не поддерживается LSP");
    }
    let text = String::from_utf8(bytes).with_context(|| format!("Файл {rel} не UTF-8"))?;

    let (abs_path, _) = guard.resolve_existing(&rel)?;
    let uri = path_to_file_uri(&abs_path);
    let (language_id, program, args) = match &req.server_override {
        Some((p, a)) => {
            let lang = server_spec_for_path(Path::new(&rel))
                .map(|(l, _, _)| l)
                .unwrap_or("text");
            (lang, p.clone(), a.clone())
        }
        None => {
            let (lang, prog, a) = server_spec_for_path(Path::new(&rel))?;
            if find_in_path(&prog).is_none() {
                bail!("LSP-сервер «{prog}» для языка {lang} не установлен в PATH");
            }
            (lang, prog, a)
        }
    };

    let ws_canon = guard
        .root()
        .canonicalize()
        .unwrap_or_else(|_| guard.root().to_path_buf());
    let key = (ws_canon.clone(), program.clone());
    let max_results = req.max_results.unwrap_or(30).clamp(1, 100);

    let mut pool = session_pool().lock().unwrap_or_else(|p| p.into_inner());
    if !pool.contains_key(&key) {
        let sess = LspSession::start(&ws_canon, &program, &args)?;
        pool.insert(key.clone(), sess);
    }

    let exec_res = (|| -> Result<LspQueryResult> {
        let sess = pool.get_mut(&key).unwrap();
        let (doc_ver, sync_mode, prev_seq) = sess.sync_document(&uri, language_id, &text)?;
        let line0 = req.line.unwrap_or(1).saturating_sub(1);
        let char0 = req.character.unwrap_or(1).saturating_sub(1);
        let pos_params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line0, "character": char0 },
        });

        let mut diagnostics = Vec::new();
        let mut locations = Vec::new();
        let mut hover_text = None;

        match req.action {
            LspAction::Diagnostics => {
                let expect_fresh = sync_mode != "unchanged";
                diagnostics = sess.wait_for_diagnostics(&uri, prev_seq, expect_fresh, cancel);
                diagnostics.truncate(max_results);
            }
            LspAction::Definition => {
                let res = sess.request(
                    "textDocument/definition",
                    pos_params,
                    cancel,
                    LSP_REQUEST_TIMEOUT_MS,
                )?;
                locations = parse_locations(&res, guard.root(), max_results);
            }
            LspAction::References => {
                let mut ref_params = pos_params;
                ref_params["context"] = json!({ "includeDeclaration": true });
                let res = sess.request(
                    "textDocument/references",
                    ref_params,
                    cancel,
                    LSP_REQUEST_TIMEOUT_MS,
                )?;
                locations = parse_locations(&res, guard.root(), max_results);
            }
            LspAction::Hover => {
                let res = sess.request(
                    "textDocument/hover",
                    pos_params,
                    cancel,
                    LSP_REQUEST_TIMEOUT_MS,
                )?;
                hover_text = extract_hover_text(&res);
            }
        }

        Ok(LspQueryResult {
            server_program: program.clone(),
            language_id: language_id.to_string(),
            document_version: doc_ver,
            sync_mode: sync_mode.to_string(),
            diagnostics,
            locations,
            hover_text,
        })
    })();

    if exec_res.is_err() {
        pool.remove(&key);
    }
    exec_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn incremental_change_computes_minimal_utf16_range() {
        let old = "fn main() {\n    let x = 1;\n}\n";
        let new = "fn main() {\n    let x = 42;\n}\n";
        let delta = compute_incremental_change(old, new);
        assert_eq!(delta["range"]["start"]["line"], 1);
        assert_eq!(delta["range"]["start"]["character"], 12);
        assert_eq!(delta["range"]["end"]["line"], 1);
        assert_eq!(delta["range"]["end"]["character"], 13);
        assert_eq!(delta["text"], "42");

        // Проверка UTF-16 колонок для кириллицы и суррогатной пары
        let utf16_old = "// Тест 🚀 a\nlet v = 1;\n";
        let utf16_new = "// Тест 🚀 b\nlet v = 1;\n";
        let u_delta = compute_incremental_change(utf16_old, utf16_new);
        assert_eq!(u_delta["range"]["start"]["line"], 0);
        // "// Тест " = 8 UTF-16, "🚀" = 2 UTF-16, " " = 1 UTF-16 => 11
        assert_eq!(u_delta["range"]["start"]["character"], 11);
        assert_eq!(u_delta["text"], "b");
    }

    #[test]
    fn mock_lsp_supports_initialize_incremental_sync_diagnostics_def_refs_hover() {
        let ws = tempfile::tempdir().unwrap();
        let script_path = ws.path().join("mock_lsp.py");
        fs::write(
            &script_path,
            r#"import sys, json

docs = {}

def send(obj):
    raw = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(raw)}\r\n\r\n".encode("ascii") + raw)
    sys.stdout.buffer.flush()

def publish(uri, text):
    diags = []
    for idx, line in enumerate(text.splitlines()):
        if "BROKEN" in line:
            diags.append({
                "severity": 1,
                "range": {"start": {"line": idx, "character": 0}, "end": {"line": idx, "character": len(line)}},
                "message": "Found BROKEN token",
                "code": "E001",
            })
    send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": uri, "diagnostics": diags}})

while True:
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            sys.exit(0)
        s = line.decode("ascii", errors="ignore").strip()
        if not s:
            break
        if ":" in s:
            k, v = s.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    clen = int(headers.get("content-length", "0"))
    msg = json.loads(sys.stdin.buffer.read(clen).decode("utf-8"))
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {"textDocumentSync": 2}}})
    elif method == "textDocument/didOpen":
        td = msg["params"]["textDocument"]
        docs[td["uri"]] = td["text"]
        publish(td["uri"], td["text"])
    elif method == "textDocument/didChange":
        uri = msg["params"]["textDocument"]["uri"]
        ch = msg["params"]["contentChanges"][0]
        if "range" in ch:
            docs[uri] = "patched: " + ch["text"]
        else:
            docs[uri] = ch["text"]
        publish(uri, docs[uri])
    elif method == "textDocument/definition":
        uri = msg["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "id": msg["id"], "result": [{"uri": uri, "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 10}}}]})
    elif method == "textDocument/references":
        uri = msg["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "id": msg["id"], "result": [
            {"uri": uri, "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 10}}},
            {"uri": uri, "range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 10}}},
        ]})
    elif method == "textDocument/hover":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"contents": {"kind": "markdown", "value": "fn ok_sym() -> i32"}}})
    elif method == "shutdown":
        if "id" in msg:
            send({"jsonrpc": "2.0", "id": msg["id"], "result": None})
    elif method == "exit":
        sys.exit(0)
"#,
        )
        .unwrap();

        let src_path = ws.path().join("sample.rs");
        fs::write(&src_path, "fn ok_sym() -> i32 { 1 }\nlet bad = BROKEN;\n").unwrap();
        let guard = WorkspaceGuard::new(ws.path()).unwrap();
        let ov = Some((
            "python3".to_string(),
            vec![script_path.display().to_string()],
        ));

        // 1. Первый diagnostics -> didOpen + 1 ошибка E001
        let d1 = query_lsp(
            &guard,
            &LspQueryRequest {
                action: LspAction::Diagnostics,
                path: "sample.rs".into(),
                line: None,
                character: None,
                max_results: None,
                server_override: ov.clone(),
            },
            &Cancel::default(),
        )
        .unwrap();
        assert_eq!(d1.document_version, 1);
        assert_eq!(d1.sync_mode, "opened");
        assert_eq!(d1.diagnostics.len(), 1);
        assert_eq!(d1.diagnostics[0].code.as_deref(), Some("E001"));

        // 2. Правка файла -> инкрементальный didChange (v2) и очистка диагностики
        fs::write(&src_path, "fn ok_sym() -> i32 { 1 }\nlet bad = 42;\n").unwrap();
        let d2 = query_lsp(
            &guard,
            &LspQueryRequest {
                action: LspAction::Diagnostics,
                path: "sample.rs".into(),
                line: None,
                character: None,
                max_results: None,
                server_override: ov.clone(),
            },
            &Cancel::default(),
        )
        .unwrap();
        assert_eq!(d2.document_version, 2);
        assert_eq!(d2.sync_mode, "incremental");
        assert!(
            d2.diagnostics.is_empty(),
            "expected 0 diags after fix, got {:?}",
            d2.diagnostics
        );

        // 3. definition, references, hover
        let def = query_lsp(
            &guard,
            &LspQueryRequest {
                action: LspAction::Definition,
                path: "sample.rs".into(),
                line: Some(1),
                character: Some(5),
                max_results: None,
                server_override: ov.clone(),
            },
            &Cancel::default(),
        )
        .unwrap();
        assert_eq!(def.locations.len(), 1);
        assert_eq!(def.locations[0].path, "sample.rs");

        let refs = query_lsp(
            &guard,
            &LspQueryRequest {
                action: LspAction::References,
                path: "sample.rs".into(),
                line: Some(1),
                character: Some(5),
                max_results: None,
                server_override: ov.clone(),
            },
            &Cancel::default(),
        )
        .unwrap();
        assert_eq!(refs.locations.len(), 2);

        let hov = query_lsp(
            &guard,
            &LspQueryRequest {
                action: LspAction::Hover,
                path: "sample.rs".into(),
                line: Some(1),
                character: Some(5),
                max_results: None,
                server_override: ov,
            },
            &Cancel::default(),
        )
        .unwrap();
        assert!(hov.hover_text.unwrap().contains("ok_sym"));
    }

    #[test]
    fn live_clangd_diagnostics_definition_hover_and_incremental_fix() {
        if find_in_path("clangd").is_none() {
            return;
        }
        let ws = tempfile::tempdir().unwrap();
        let c_file = ws.path().join("demo.c");
        fs::write(
            &c_file,
            "int add_vals(int a, int b) { return a + b; }\nint main(void) {\n    int r = add_vals(1, 2);\n    return unknown_symbol_xyz;\n}\n",
        )
        .unwrap();
        let guard = WorkspaceGuard::new(ws.path()).unwrap();

        let d1 = query_lsp(
            &guard,
            &LspQueryRequest {
                action: LspAction::Diagnostics,
                path: "demo.c".into(),
                line: None,
                character: None,
                max_results: None,
                server_override: None,
            },
            &Cancel::default(),
        )
        .unwrap();
        assert_eq!(d1.server_program, "clangd");
        assert!(
            !d1.diagnostics.is_empty(),
            "clangd must report undeclared identifier"
        );

        let def = query_lsp(
            &guard,
            &LspQueryRequest {
                action: LspAction::Definition,
                path: "demo.c".into(),
                line: Some(3),
                character: Some(14),
                max_results: None,
                server_override: None,
            },
            &Cancel::default(),
        )
        .unwrap();
        assert!(
            !def.locations.is_empty(),
            "clangd definition should resolve add_vals"
        );
        assert_eq!(def.locations[0].line, 1);

        let hov = query_lsp(
            &guard,
            &LspQueryRequest {
                action: LspAction::Hover,
                path: "demo.c".into(),
                line: Some(3),
                character: Some(14),
                max_results: None,
                server_override: None,
            },
            &Cancel::default(),
        )
        .unwrap();
        assert!(
            hov.hover_text
                .as_deref()
                .is_some_and(|t| t.contains("add_vals")),
            "expected clangd hover text, got {:?}",
            hov.hover_text
        );

        // Чиним файл и проверяем инкрементальную синхронизацию + снятие ошибок clangd
        fs::write(
            &c_file,
            "int add_vals(int a, int b) { return a + b; }\nint main(void) {\n    int r = add_vals(1, 2);\n    return r;\n}\n",
        )
        .unwrap();
        let d2 = query_lsp(
            &guard,
            &LspQueryRequest {
                action: LspAction::Diagnostics,
                path: "demo.c".into(),
                line: None,
                character: None,
                max_results: None,
                server_override: None,
            },
            &Cancel::default(),
        )
        .unwrap();
        assert_eq!(d2.document_version, 2);
        assert_eq!(d2.sync_mode, "incremental");
        assert!(
            d2.diagnostics.is_empty(),
            "clangd should clear errors after fix, got {:?}",
            d2.diagnostics
        );
    }
}

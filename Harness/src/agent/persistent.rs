//! Нативное `Persistent Execution` без искусственных дедлайнов, таймеров длительности
//! и обратного отсчёта.
//!
//! В режиме `ExecutionMode::Persistent` выполнение продолжается 24 часа и дольше до:
//! - подтверждённого завершения задачи (`CompletedVerified`);
//! - ручной паузы (`ManualPause`) или остановки (`ManualStop`);
//! - исчерпания квот провайдера (`QuotaExhausted`) или настроенных бюджетов (`ResourceBudgetExhausted`);
//! - необходимости подтверждения пользователя (`ApprovalRequired`);
//! - заблокированного цикла действий (`LoopBlocked`) или неисправимой ошибки (`UnrecoverableError`).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    #[default]
    Standard,
    Persistent,
}

impl ExecutionMode {
    pub fn id(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Persistent => "persistent",
        }
    }

    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::Persistent => "Persistent (без лимита времени)",
        }
    }

    pub fn short_badge(self) -> &'static str {
        match self {
            Self::Standard => "STD",
            Self::Persistent => "PERSISTENT",
        }
    }

    pub fn is_persistent(self) -> bool {
        matches!(self, Self::Persistent)
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "standard" | "std" | "normal" | "default" => Some(Self::Standard),
            "persistent" | "persist" | "continuous" | "long" => Some(Self::Persistent),
            _ => None,
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::Standard => Self::Persistent,
            Self::Persistent => Self::Standard,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistentStopReason {
    CompletedVerified,
    ManualPause,
    ManualStop,
    QuotaExhausted,
    ResourceBudgetExhausted,
    ApprovalRequired,
    UnrecoverableError,
    LoopBlocked,
}

impl PersistentStopReason {
    pub fn id(self) -> &'static str {
        match self {
            Self::CompletedVerified => "completed_verified",
            Self::ManualPause => "manual_pause",
            Self::ManualStop => "manual_stop",
            Self::QuotaExhausted => "quota_exhausted",
            Self::ResourceBudgetExhausted => "resource_budget_exhausted",
            Self::ApprovalRequired => "approval_required",
            Self::UnrecoverableError => "unrecoverable_error",
            Self::LoopBlocked => "loop_blocked",
        }
    }

    pub fn label_ru(self) -> &'static str {
        match self {
            Self::CompletedVerified => "задача выполнена и проверена",
            Self::ManualPause => "пауза пользователя (чекпоинт сохранён)",
            Self::ManualStop => "остановлено пользователем",
            Self::QuotaExhausted => "исчерпана квота провайдера",
            Self::ResourceBudgetExhausted => "исчерпан бюджет ресурсов",
            Self::ApprovalRequired => "требуется подтверждение пользователя",
            Self::UnrecoverableError => "неисправимая ошибка",
            Self::LoopBlocked => "обнаружен неустранимый цикл действий",
        }
    }
}

/// Необязательный бюджет ресурсов для выполнения.
/// Все поля `None` означают отсутствие искусственного ограничения.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResourceBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_model_calls: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
}

impl ResourceBudget {
    pub fn is_empty(&self) -> bool {
        self.max_total_tokens.is_none()
            && self.max_model_calls.is_none()
            && self.max_cost_usd.is_none()
    }

    pub fn check_exceeded(
        &self,
        total_tokens: u64,
        model_calls: usize,
        cost_usd: f64,
    ) -> Option<String> {
        if let Some(limit) = self.max_total_tokens
            && limit > 0
            && total_tokens >= limit
        {
            return Some(format!(
                "Достигнут бюджет токенов ({total_tokens} / {limit}). Выполнение остановлено с сохранением чекпоинта."
            ));
        }
        if let Some(limit) = self.max_model_calls
            && limit > 0
            && model_calls >= limit
        {
            return Some(format!(
                "Достигнут бюджет вызовов модели ({model_calls} / {limit}). Выполнение остановлено с сохранением чекпоинта."
            ));
        }
        if let Some(limit) = self.max_cost_usd
            && limit.is_finite()
            && limit > 0.0
            && cost_usd >= limit
        {
            return Some(format!(
                "Достигнут денежный бюджет (${cost_usd:.4} / ${limit:.4}). Выполнение остановлено с сохранением чекпоинта."
            ));
        }
        None
    }
}

/// Потокобезопасный сигнал мягкой паузы с сохранением чекпоинта.
#[derive(Clone, Debug, Default)]
pub struct PauseSignal(Arc<AtomicBool>);

impl PauseSignal {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn request_pause(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    pub fn clear(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopDecision {
    Continue,
    InjectCorrection(String),
    Stop(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActionEntry {
    tool_name: String,
    args_digest: String,
    semantic_key: String,
    ok: bool,
}

fn normalize_digits_and_ws(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_ws = false;
    let mut in_digits = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !in_ws && !out.is_empty() {
                out.push(' ');
            }
            in_ws = true;
            in_digits = false;
        } else if ch.is_ascii_digit() {
            if !in_digits {
                out.push('#');
            }
            in_digits = true;
            in_ws = false;
        } else {
            out.push(ch);
            in_ws = false;
            in_digits = false;
        }
    }
    out.trim().to_string()
}

fn is_shell_filter_stage(stage: &str) -> bool {
    let first = stage.split_whitespace().next().unwrap_or("");
    matches!(
        first,
        "grep"
            | "egrep"
            | "fgrep"
            | "rg"
            | "head"
            | "tail"
            | "sed"
            | "awk"
            | "wc"
            | "cut"
            | "sort"
            | "uniq"
            | "tr"
            | "jq"
            | "cat"
            | "tee"
    )
}

fn split_shell_pipeline(script: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = script.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if !in_single && b == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if !in_double && b == b'\'' {
            in_single = !in_single;
        } else if !in_single && b == b'"' {
            in_double = !in_double;
        } else if !in_single && !in_double && b == b'|' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'|' {
                i += 2;
                continue;
            }
            parts.push(&script[start..i]);
            start = i + 1;
        }
        i += 1;
    }
    parts.push(&script[start..]);
    parts
}

fn canonical_direct_command(prog: &str, cmd_args: &[&str]) -> String {
    let mut positional: Vec<String> = Vec::with_capacity(4);
    positional.push(normalize_digits_and_ws(prog));
    let mut skip_next = false;
    for arg in cmd_args {
        if skip_next {
            skip_next = false;
            continue;
        }
        let trimmed = arg.trim();
        if trimmed == "--" {
            continue;
        }
        if matches!(
            trimmed,
            "-C" | "--prefix"
                | "--registry"
                | "--loglevel"
                | "--template"
                | "--type"
                | "-o"
                | "-f"
                | "--dir"
                | "--config"
                | "--cwd"
        ) {
            skip_next = true;
            continue;
        }
        if trimmed.starts_with('-') {
            continue;
        }
        positional.push(normalize_digits_and_ws(trimmed));
        if positional.len() >= 4 {
            break;
        }
    }
    positional.join(" ")
}

fn sha256_short12(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    let digest = format!("{:x}", h.finalize());
    digest.chars().take(12).collect()
}

/// Строит семантический ключ действия для отлова вариаций одного и того же цикла
/// (например `curl ... | grep ... | tail -15` и `curl ... | grep ... | head -1`,
/// повторные `update_plan`, повторные `read_file` одного файла с разными диапазонами строк).
pub fn semantic_action_key(tool_name: &str, args: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(args).ok();
    match tool_name {
        "update_plan" => "update_plan".to_string(),
        "read_file" => {
            let path = parsed
                .as_ref()
                .and_then(|v| v["path"].as_str())
                .unwrap_or("")
                .trim();
            if path.is_empty() {
                format!(
                    "read_file:{}",
                    sha256_short12(&normalize_digits_and_ws(args))
                )
            } else {
                format!("read_file:{path}")
            }
        }
        "browser_check" => {
            let action = parsed
                .as_ref()
                .and_then(|v| v["action"].as_str())
                .unwrap_or("")
                .trim();
            let target = parsed
                .as_ref()
                .and_then(|v| v["url"].as_str().or_else(|| v["dir"].as_str()))
                .unwrap_or("")
                .trim();
            format!("browser_check:{action}:{target}")
        }
        "run_check" => {
            if let Some(ref v) = parsed {
                let prog = v["program"].as_str().unwrap_or("").trim();
                let cmd_args: Vec<&str> = v["args"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let is_shell = matches!(prog, "bash" | "sh" | "/bin/bash" | "/bin/sh");
                if is_shell && cmd_args.len() >= 2 && cmd_args[0] == "-c" {
                    let script = cmd_args[1];
                    let pipeline = split_shell_pipeline(script);
                    let mut parts = pipeline.into_iter();
                    let first_stage = parts.next().unwrap_or("").trim();
                    let norm_head = normalize_digits_and_ws(first_stage);
                    let mut has_filter = false;
                    let mut non_filter_tail: Vec<String> = Vec::new();
                    for stage in parts {
                        let st = stage.trim();
                        if st.is_empty() {
                            continue;
                        }
                        if is_shell_filter_stage(st) {
                            has_filter = true;
                        } else {
                            non_filter_tail.push(normalize_digits_and_ws(st));
                        }
                    }
                    let mut canonical = norm_head;
                    if !non_filter_tail.is_empty() {
                        canonical.push('|');
                        canonical.push_str(&non_filter_tail.join("|"));
                    }
                    if has_filter {
                        canonical.push_str("|filter");
                    }
                    return format!("run_check:{}", sha256_short12(&canonical));
                }
                let canonical = canonical_direct_command(prog, &cmd_args);
                return format!("run_check:{}", sha256_short12(&canonical));
            }
            format!(
                "run_check:{}",
                sha256_short12(&normalize_digits_and_ws(args))
            )
        }
        other => format!("{other}:{}", sha256_short12(&normalize_digits_and_ws(args))),
    }
}

/// Детектор повторяющихся неудач, семантических циклов и осцилляций `A→B→A→B`.
/// Сначала выдаёт `InjectCorrection` с реальными логами и советом сменить стратегию;
/// при продолжении цикла без прогресса — останавливает выполнение.
#[derive(Clone, Debug)]
pub struct ActionLoopDetector {
    window: VecDeque<ActionEntry>,
    max_window: usize,
    repeat_failure_threshold: usize,
    interventions: usize,
    max_interventions: usize,
}

impl Default for ActionLoopDetector {
    fn default() -> Self {
        Self::new(12, 3)
    }
}

impl ActionLoopDetector {
    pub fn new(max_window: usize, repeat_failure_threshold: usize) -> Self {
        Self {
            window: VecDeque::new(),
            max_window: max_window.max(6),
            repeat_failure_threshold: repeat_failure_threshold.max(2),
            interventions: 0,
            max_interventions: 1,
        }
    }

    pub fn with_max_interventions(mut self, n: usize) -> Self {
        self.max_interventions = n.max(1);
        self
    }

    pub fn interventions(&self) -> usize {
        self.interventions
    }

    pub fn note_progress(&mut self) {
        self.window.clear();
        self.interventions = 0;
    }

    pub fn record(&mut self, tool_name: &str, args: &str, ok: bool) -> LoopDecision {
        self.record_with_context(tool_name, args, ok, "")
    }

    pub fn record_with_context(
        &mut self,
        tool_name: &str,
        args: &str,
        ok: bool,
        recent_logs: &str,
    ) -> LoopDecision {
        let mut h = Sha256::new();
        h.update(tool_name.as_bytes());
        h.update(b"\0");
        h.update(args.trim().as_bytes());
        let digest = format!("{:x}", h.finalize());
        let short_digest = digest.chars().take(12).collect::<String>();
        let semantic_key = semantic_action_key(tool_name, args);

        let entry = ActionEntry {
            tool_name: tool_name.to_string(),
            args_digest: short_digest,
            semantic_key,
            ok,
        };
        if self.window.len() >= self.max_window {
            self.window.pop_front();
        }
        self.window.push_back(entry);

        let last = self.window.back().expect("non-empty window");
        let consecutive_same_fail = self
            .window
            .iter()
            .rev()
            .take_while(|e| {
                !e.ok && e.tool_name == last.tool_name && e.args_digest == last.args_digest
            })
            .count();
        let consecutive_tool_fail = self
            .window
            .iter()
            .rev()
            .take_while(|e| !e.ok && e.tool_name == last.tool_name)
            .count();
        let semantic_same_fail = self
            .window
            .iter()
            .filter(|e| !e.ok && e.semantic_key == last.semantic_key)
            .count();
        let total_same_fail = self
            .window
            .iter()
            .filter(|e| !e.ok && e.tool_name == last.tool_name && e.args_digest == last.args_digest)
            .count();
        let same_sig_total = self
            .window
            .iter()
            .filter(|e| e.tool_name == last.tool_name && e.args_digest == last.args_digest)
            .count();
        let same_semantic_total = self
            .window
            .iter()
            .filter(|e| e.semantic_key == last.semantic_key)
            .count();
        let oscillating = self.has_period_cycle(2, false)
            || self.has_period_cycle(3, false)
            || self.has_period_cycle(2, true)
            || self.has_period_cycle(3, true);

        let semantic_limit = if last.tool_name == "read_file" { 6 } else { 5 };

        let triggered_reason = if !last.ok
            && (consecutive_same_fail >= self.repeat_failure_threshold
                || semantic_same_fail >= self.repeat_failure_threshold
                || consecutive_tool_fail >= self.repeat_failure_threshold.max(3)
                || total_same_fail >= 4)
        {
            Some(format!(
                "инструмент «{}» повторно завершился ошибкой ({consecutive_same_fail} подряд точн., {consecutive_tool_fail} подряд инстр., {semantic_same_fail} семант., {total_same_fail} в окне)",
                last.tool_name
            ))
        } else if oscillating {
            Some(format!(
                "обнаружен циклический повтор операций с участием «{}»",
                last.tool_name
            ))
        } else if last.tool_name == "update_plan" && same_semantic_total >= 3 {
            Some(format!(
                "план (update_plan) перезаписывался {same_semantic_total} раз подряд без изменения файлов или новых проверок"
            ))
        } else if same_semantic_total >= semantic_limit {
            Some(format!(
                "семантически одинаковый вызов «{}» повторился {same_semantic_total} раз без прогресса (незначительные правки аргументов/фильтров)",
                last.tool_name
            ))
        } else if same_sig_total >= 4 {
            Some(format!(
                "одинаковый вызов «{}» повторился {same_sig_total} раз без изменения файлов",
                last.tool_name
            ))
        } else {
            None
        };

        let Some(reason) = triggered_reason else {
            return LoopDecision::Continue;
        };

        self.escalate(&reason, recent_logs)
    }

    pub fn record_repeated_failure_fingerprint(
        &mut self,
        tool_name: &str,
        fp_hash: &str,
        repeat_count: usize,
        excerpt: &str,
        recent_logs: &str,
    ) -> LoopDecision {
        let brief = clip_utf8_bytes(excerpt.trim(), 200);
        let reason = format!(
            "одна и та же ошибка в «{tool_name}» (отпечаток {fp_hash}) повторилась {repeat_count} раз(а), включая после правок: {brief}"
        );
        if repeat_count >= 6 {
            let log_tail = if recent_logs.trim().is_empty() {
                String::new()
            } else {
                format!(
                    "\nПоследние логи:\n{}",
                    clip_utf8_bytes(recent_logs.trim(), 900)
                )
            };
            return LoopDecision::Stop(format!(
                "Обнаружен зацикленный повтор (loop guard остановил выполнение): {reason}.{log_tail}"
            ));
        }
        if repeat_count == 3 || repeat_count == 5 {
            let log_block = if recent_logs.trim().is_empty() {
                String::new()
            } else {
                format!(
                    "\n\nФактические последние действия и логи:\n{}",
                    clip_utf8_bytes(recent_logs.trim(), 1400)
                )
            };
            return LoopDecision::InjectCorrection(format!(
                "[KAIC LOOP GUARD · ВМЕШАТЕЛЬСТВО] {reason}.\n\
Правки не устранили первопричину. Прочитай полный вывод ошибки/логов ниже, перепроверь затронутый файл целиком и смени гипотезу исправления.{log_block}"
            ));
        }
        LoopDecision::Continue
    }

    fn escalate(&mut self, reason: &str, recent_logs: &str) -> LoopDecision {
        if self.interventions < self.max_interventions {
            self.interventions += 1;
            // Очищаем старое окно, чтобы дать модели шанс применить новую стратегию.
            // Счётчик interventions НЕ сбрасываем до реального прогресса.
            self.window.clear();
            let log_block = if recent_logs.trim().is_empty() {
                String::new()
            } else {
                format!(
                    "\n\nФактические последние действия и логи:\n{}",
                    clip_utf8_bytes(recent_logs.trim(), 1400)
                )
            };
            let low_logs = recent_logs.to_ascii_lowercase();
            let scaffold_hint = if reason.contains("run_check")
                && ((low_logs.contains("npm") && low_logs.contains("create"))
                    || low_logs.contains("npx"))
            {
                " Если scaffolding-команда падает, создавай файлы проекта (package.json, конфиги, исходники) напрямую через write_file."
            } else {
                ""
            };
            LoopDecision::InjectCorrection(format!(
                "[KAIC LOOP GUARD · ВМЕШАТЕЛЬСТВО #{}/{}] {reason}. Не повторяй вызов; для веб-UI используй browser_check вместо curl | grep.{scaffold_hint} Смени стратегию.{log_block}",
                self.interventions, self.max_interventions
            ))
        } else {
            let log_tail = if recent_logs.trim().is_empty() {
                String::new()
            } else {
                format!(
                    "\nПоследние логи:\n{}",
                    clip_utf8_bytes(recent_logs.trim(), 900)
                )
            };
            LoopDecision::Stop(format!(
                "Обнаружен зацикленный повтор (loop guard остановил выполнение): {reason} (после предупреждения о смене стратегии прогресс не появился).{log_tail}"
            ))
        }
    }

    fn has_period_cycle(&self, period: usize, use_semantic: bool) -> bool {
        let needed = period * 2;
        if self.window.len() < needed {
            return false;
        }
        let len = self.window.len();
        let eq = |a: &ActionEntry, b: &ActionEntry| {
            if use_semantic {
                a.semantic_key == b.semantic_key
            } else {
                a.tool_name == b.tool_name && a.args_digest == b.args_digest
            }
        };
        for offset in 0..period {
            let a = &self.window[len - needed + offset];
            let b = &self.window[len - period + offset];
            if !eq(a, b) {
                return false;
            }
        }
        // Не считаем тривиальный повтор 1 элемента циклом периода 2/3 — его ловит repeat-проверка.
        if period >= 2 {
            let first = &self.window[len - period];
            if (1..period).all(|i| eq(&self.window[len - period + i], first)) {
                return false;
            }
        }
        true
    }
}

/// Форматирует исключительно ПРОШЕДШЕЕ время без обратного отсчёта и верхнего лимита (`26h 08m` и т.д.).
pub fn format_elapsed_duration(secs: u64) -> String {
    if secs < 60 {
        return format!("00:{secs:02}");
    }
    if secs < 3600 {
        let m = secs / 60;
        let s = secs % 60;
        return format!("{m}m {s:02}s");
    }
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    format!("{h}h {m:02}m")
}

/// Извлекает компактный хвост последних wire-сообщений (без system prompt) для чекпоинта.
pub fn compact_messages_tail(
    wire_messages: &[Value],
    max_items: usize,
    max_content_bytes: usize,
) -> Vec<Value> {
    if max_items == 0 || wire_messages.is_empty() {
        return Vec::new();
    }
    let non_system: Vec<&Value> = wire_messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) != Some("system"))
        .collect();
    let skip = non_system.len().saturating_sub(max_items);
    let mut out = Vec::with_capacity(non_system.len().saturating_sub(skip));
    for msg in &non_system[skip..] {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        let content_raw = msg.get("content").and_then(Value::as_str).unwrap_or("");
        let clipped = clip_utf8_bytes(content_raw, max_content_bytes);
        if role == "tool" {
            let mut obj = json!({
                "role": "tool",
                "content": clipped,
            });
            if let Some(id) = msg.get("tool_call_id").and_then(Value::as_str) {
                obj["tool_call_id"] = json!(id);
            }
            out.push(obj);
        } else if role == "assistant" {
            let mut obj = json!({
                "role": "assistant",
                "content": clipped,
            });
            if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
                let compact_tcs: Vec<Value> = tcs
                    .iter()
                    .take(8)
                    .map(|tc| {
                        let fn_name = tc
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let fn_args = tc
                            .pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        json!({
                            "id": tc.get("id").and_then(Value::as_str).unwrap_or(""),
                            "type": "function",
                            "function": {
                                "name": fn_name,
                                "arguments": clip_utf8_bytes(fn_args, 240),
                            }
                        })
                    })
                    .collect();
                if !compact_tcs.is_empty() {
                    obj["tool_calls"] = Value::Array(compact_tcs);
                }
            }
            out.push(obj);
        } else {
            out.push(json!({
                "role": role,
                "content": clipped,
            }));
        }
    }
    out
}

fn clip_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_string();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_elapsed_duration_formats_over_24h_without_countdown() {
        assert_eq!(format_elapsed_duration(0), "00:00");
        assert_eq!(format_elapsed_duration(42), "00:42");
        assert_eq!(format_elapsed_duration(725), "12m 05s");
        assert_eq!(format_elapsed_duration(3 * 3600 + 14 * 60 + 9), "3h 14m");
        assert_eq!(format_elapsed_duration(26 * 3600 + 8 * 60 + 55), "26h 08m");
        assert_eq!(format_elapsed_duration(72 * 3600), "72h 00m");
    }

    #[test]
    fn execution_mode_and_resource_budget_work_without_deadlines() {
        assert_eq!(
            ExecutionMode::parse_str("persistent"),
            Some(ExecutionMode::Persistent)
        );
        assert_eq!(
            ExecutionMode::parse_str("std"),
            Some(ExecutionMode::Standard)
        );
        assert_eq!(ExecutionMode::parse_str("24h"), None);
        assert_eq!(ExecutionMode::Persistent.short_badge(), "PERSISTENT");

        let unlimited = ResourceBudget::default();
        assert!(unlimited.is_empty());
        assert_eq!(unlimited.check_exceeded(1_000_000, 10_000, 500.0), None);

        let capped = ResourceBudget {
            max_total_tokens: Some(500),
            max_model_calls: Some(5),
            max_cost_usd: None,
        };
        assert!(capped.check_exceeded(499, 4, 0.0).is_none());
        assert!(capped.check_exceeded(500, 4, 0.0).is_some());
        assert!(capped.check_exceeded(100, 5, 0.0).is_some());
    }

    #[test]
    fn loop_detector_injects_correction_first_and_stops_on_second_loop() {
        let mut det = ActionLoopDetector::new(10, 3);
        assert_eq!(
            det.record("run_check", "{\"cmd\":\"a\"}", false),
            LoopDecision::Continue
        );
        assert_eq!(
            det.record("run_check", "{\"cmd\":\"a\"}", false),
            LoopDecision::Continue
        );
        match det.record("run_check", "{\"cmd\":\"a\"}", false) {
            LoopDecision::InjectCorrection(msg) => assert!(msg.contains("LOOP GUARD")),
            other => panic!("expected InjectCorrection, got {other:?}"),
        }
        assert_eq!(
            det.record("run_check", "{\"cmd\":\"a\"}", false),
            LoopDecision::Continue
        );
        assert_eq!(
            det.record("run_check", "{\"cmd\":\"a\"}", false),
            LoopDecision::Continue
        );
        match det.record("run_check", "{\"cmd\":\"a\"}", false) {
            LoopDecision::Stop(msg) => assert!(msg.contains("остановил")),
            other => panic!("expected Stop, got {other:?}"),
        }

        let mut osc = ActionLoopDetector::new(10, 3);
        assert_eq!(osc.record("read_file", "a", true), LoopDecision::Continue);
        assert_eq!(osc.record("search_text", "b", true), LoopDecision::Continue);
        assert_eq!(osc.record("read_file", "a", true), LoopDecision::Continue);
        match osc.record("search_text", "b", true) {
            LoopDecision::InjectCorrection(_) => {}
            other => panic!("expected oscillation InjectCorrection, got {other:?}"),
        }
        osc.note_progress();
        assert_eq!(osc.interventions(), 0);
    }

    #[test]
    fn compact_messages_tail_skips_system_and_clips_long_outputs() {
        let msgs = vec![
            json!({"role": "system", "content": "SECRET SYSTEM"}),
            json!({"role": "user", "content": "first"}),
            json!({"role": "assistant", "content": "thinking"}),
            json!({"role": "tool", "tool_call_id": "t1", "content": "x".repeat(1000)}),
        ];
        let tail = compact_messages_tail(&msgs, 2, 32);
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[0]["role"], "assistant");
        assert_eq!(tail[1]["role"], "tool");
        assert_eq!(tail[1]["tool_call_id"], "t1");
        assert!(tail[1]["content"].as_str().unwrap().len() <= 40);
    }

    #[test]
    fn semantic_action_key_collapses_curl_filter_variations_and_distinguishes_commands() {
        let k1 = semantic_action_key(
            "run_check",
            r#"{"program":"bash","args":["-c","curl -s http://127.0.0.1:3000/src/App.jsx | grep -E '(canvas|div)' | tail -15"]}"#,
        );
        let k2 = semantic_action_key(
            "run_check",
            r#"{"program":"bash","args":["-c","curl -s http://127.0.0.1:3000/src/App.jsx | grep -E '(canvas|div)' | tail -1"]}"#,
        );
        let k3 = semantic_action_key(
            "run_check",
            r#"{"program":"bash","args":["-c","curl -s http://127.0.0.1:3000/src/App.jsx | head -3"]}"#,
        );
        assert_eq!(k1, k2);
        assert_eq!(k2, k3);

        let build = semantic_action_key("run_check", r#"{"program":"npm","args":["run","build"]}"#);
        let test = semantic_action_key("run_check", r#"{"program":"npm","args":["test"]}"#);
        assert_ne!(build, test);
        assert_eq!(
            semantic_action_key("update_plan", r#"{"goal":"a"}"#),
            semantic_action_key("update_plan", r#"{"goal":"b"}"#)
        );
    }

    #[test]
    fn semantic_loop_detector_injects_logs_then_stops_and_catches_update_plan_loop() {
        let mut det = ActionLoopDetector::new(14, 3).with_max_interventions(2);
        let logs = "- [step 4] run_check -> ERR: error: WebGL shader compile failed";
        for n in [15, 10, 5, 3] {
            let args = format!(
                r#"{{"program":"bash","args":["-c","curl -s http://127.0.0.1:3000/src/App.jsx | grep canvas | tail -{n}"]}}"#
            );
            assert_eq!(
                det.record_with_context("run_check", &args, true, logs),
                LoopDecision::Continue
            );
        }
        let args5 = r#"{"program":"bash","args":["-c","curl -s http://127.0.0.1:3000/src/App.jsx | head -1"]}"#;
        match det.record_with_context("run_check", args5, true, logs) {
            LoopDecision::InjectCorrection(msg) => {
                assert!(msg.contains("ВМЕШАТЕЛЬСТВО #1/2"));
                assert!(msg.contains("browser_check"));
                assert!(msg.contains("WebGL shader compile failed"));
            }
            other => panic!("expected first InjectCorrection with logs, got {other:?}"),
        }

        // Повтор update_plan 3 раза без прогресса -> второе вмешательство с логами
        assert_eq!(
            det.record_with_context("update_plan", r#"{"goal":"g1"}"#, true, logs),
            LoopDecision::Continue
        );
        assert_eq!(
            det.record_with_context("update_plan", r#"{"goal":"g2"}"#, true, logs),
            LoopDecision::Continue
        );
        match det.record_with_context("update_plan", r#"{"goal":"g3"}"#, true, logs) {
            LoopDecision::InjectCorrection(msg) => {
                assert!(msg.contains("ВМЕШАТЕЛЬСТВО #2/2"));
            }
            other => panic!("expected second InjectCorrection, got {other:?}"),
        }

        // Игнорирование обоих вмешательств -> Stop
        det.record_with_context("update_plan", r#"{"goal":"g4"}"#, true, logs);
        det.record_with_context("update_plan", r#"{"goal":"g5"}"#, true, logs);
        match det.record_with_context("update_plan", r#"{"goal":"g6"}"#, true, logs) {
            LoopDecision::Stop(msg) => {
                assert!(msg.contains("зацикленный повтор"));
                assert!(msg.contains("остановил"));
            }
            other => panic!("expected Stop, got {other:?}"),
        }
    }

    #[test]
    fn semantic_action_key_collapses_npm_flag_growth_and_consecutive_tool_fail_triggers() {
        let a = semantic_action_key(
            "run_check",
            r#"{"program":"npm","args":["-C","/ws/black-hole-webgl","create","app","--template","react"]}"#,
        );
        let b = semantic_action_key(
            "run_check",
            r#"{"program":"npm","args":["-C","/ws/black-hole-webgl","create","app","--","--yes","--force","--verbose","--verbose","--registry","https://registry.npmjs.org/"]}"#,
        );
        assert_eq!(a, b);
        assert_ne!(
            semantic_action_key("run_check", r#"{"program":"npm","args":["run","build"]}"#),
            semantic_action_key("run_check", r#"{"program":"npm","args":["test"]}"#)
        );

        let mut det = ActionLoopDetector::new(14, 3).with_max_interventions(2);
        let logs = "- [step 3] run_check(npm -C /ws create app) -> ERR: unknown command";
        assert_eq!(
            det.record_with_context(
                "run_check",
                r#"{"program":"npm","args":["-C","/ws","create","app"]}"#,
                false,
                logs
            ),
            LoopDecision::Continue
        );
        assert_eq!(
            det.record_with_context(
                "run_check",
                r#"{"program":"cargo","args":["check"]}"#,
                false,
                logs
            ),
            LoopDecision::Continue
        );
        match det.record_with_context(
            "run_check",
            r#"{"program":"npx","args":["create-vite","app"]}"#,
            false,
            logs,
        ) {
            LoopDecision::InjectCorrection(msg) => {
                assert!(msg.contains("ВМЕШАТЕЛЬСТВО #1/2"));
                assert!(msg.contains("write_file"));
            }
            other => {
                panic!("expected InjectCorrection for consecutive run_check fails, got {other:?}")
            }
        }
    }
}

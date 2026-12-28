//! Единый слой наблюдаемости, классификации ошибок провайдеров,
//! редактирования секретов, структурированного плана задачи и JSONL-аудита.
use super::persistent::{ExecutionMode, PersistentStopReason};
use super::policy::IsolationLevel;
use super::providers::ProviderKind;
use super::router::WorkflowMode;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

/// Текущее время в миллисекундах от UNIX epoch.
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Классификация ошибок бэкенда моделей для предсказуемых повторных попыток.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendErrorKind {
    ContextOverflow,
    QuotaExhausted,
    RateLimited,
    TransientNetwork,
    Timeout,
    AuthFailure,
    MalformedResponse,
    Cancelled,
    Fatal,
}

impl BackendErrorKind {
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::TransientNetwork | Self::Timeout
        )
    }

    pub fn label_ru(self) -> &'static str {
        match self {
            Self::ContextOverflow => "переполнение контекста",
            Self::QuotaExhausted => "исчерпана квота провайдера",
            Self::RateLimited => "ограничение частоты (429/rate limit)",
            Self::TransientNetwork => "временный сбой сети/сервера",
            Self::Timeout => "таймаут запроса",
            Self::AuthFailure => "ошибка авторизации",
            Self::MalformedResponse => "повреждённый ответ модели",
            Self::Cancelled => "отменено",
            Self::Fatal => "неисправимая ошибка",
        }
    }
}

/// Классифицирует ошибку бэкенда без опоры на единственный формат одного провайдера.
pub fn classify_backend_error(err: &anyhow::Error, cancelled: bool) -> BackendErrorKind {
    if cancelled {
        return BackendErrorKind::Cancelled;
    }
    if err.is::<crate::llama::AgentContextOverflow>() {
        return BackendErrorKind::ContextOverflow;
    }
    let msg = format!("{err:#}").to_ascii_lowercase();
    if msg.contains("context overflow")
        || msg.contains("context length exceeded")
        || msg.contains("maximum context length")
        || msg.contains("exceeds the available context")
    {
        return BackendErrorKind::ContextOverflow;
    }
    if msg.contains("insufficient_quota")
        || msg.contains("quota exceeded")
        || msg.contains("credit balance is too low")
        || msg.contains("billing hard limit")
        || msg.contains("usage limit reached")
        || msg.contains("plan limit")
    {
        return BackendErrorKind::QuotaExhausted;
    }
    if msg.contains("http 429")
        || msg.contains("status 429")
        || msg.contains("429 too many")
        || msg.contains("rate limit")
        || msg.contains("rate_limit")
        || msg.contains("too many requests")
    {
        return BackendErrorKind::RateLimited;
    }
    if msg.contains("401")
        || msg.contains("403")
        || msg.contains("unauthorized")
        || msg.contains("invalid api key")
        || msg.contains("invalid_api_key")
        || msg.contains("authentication")
        || msg.contains("forbidden")
    {
        return BackendErrorKind::AuthFailure;
    }
    if msg.contains("timed out") || msg.contains("timeout") || msg.contains("deadline elapsed") {
        return BackendErrorKind::Timeout;
    }
    if msg.contains("http 502")
        || msg.contains("http 503")
        || msg.contains("http 504")
        || msg.contains("http 529")
        || msg.contains("status 502")
        || msg.contains("status 503")
        || msg.contains("status 504")
        || msg.contains("502 bad gateway")
        || msg.contains("503 service unavailable")
        || msg.contains("504 gateway timeout")
        || msg.contains("overloaded")
        || msg.contains("temporarily unavailable")
        || msg.contains("connection reset")
        || msg.contains("broken pipe")
        || msg.contains("unexpected eof")
        || msg.contains("connection refused")
        || msg.contains("transient")
    {
        return BackendErrorKind::TransientNetwork;
    }
    if msg.contains("malformed")
        || msg.contains("invalid json")
        || msg.contains("json parse")
        || msg.contains("expected value at line")
    {
        return BackendErrorKind::MalformedResponse;
    }
    BackendErrorKind::Fatal
}

/// Экспоненциальный backoff с потолком 4000 мс (для RateLimited коэффициент x2).
pub fn retry_backoff_ms(kind: BackendErrorKind, attempt: u32, base_ms: u64) -> u64 {
    if base_ms == 0 || !kind.is_retryable() {
        return 0;
    }
    let exp = 1u64 << attempt.min(6);
    let mult = if kind == BackendErrorKind::RateLimited {
        2
    } else {
        1
    };
    base_ms.saturating_mul(exp).saturating_mul(mult).min(4_000)
}

/// Экспоненциальный backoff для `Persistent` режима (потолок 60 000 мс, `RateLimited` x2).
/// Соблюдает малый `base_ms` в тестах (`base_ms = 1` → быстро).
pub fn retry_backoff_ms_persistent(kind: BackendErrorKind, attempt: u32, base_ms: u64) -> u64 {
    if base_ms == 0 || !kind.is_retryable() {
        return 0;
    }
    let exp = 1u64 << attempt.min(10);
    let mult = if kind == BackendErrorKind::RateLimited {
        2
    } else {
        1
    };
    base_ms.saturating_mul(exp).saturating_mul(mult).min(60_000)
}

/// Маскирует секреты, токены авторизации, API-ключи и приватные PEM-ключи в логах и телеметрии.
pub fn redact_secrets(input: &str) -> String {
    let mut s = redact_pem_blocks(input);
    s = redact_bearer_tokens(&s);
    s = redact_env_assignments(&s);
    redact_prefixed_tokens(&s)
}

fn redact_pem_blocks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("-----BEGIN ") {
        let header_end = rest[start..].find("PRIVATE KEY-----");
        if let Some(rel_end) = header_end {
            out.push_str(&rest[..start]);
            let after_header = &rest[start + rel_end..];
            if let Some(footer_pos) = after_header.find("-----END ")
                && let Some(line_end) = after_header[footer_pos..].find("-----")
            {
                let footer_tail = &after_header[footer_pos + line_end + 5..];
                if let Some(final_dashes) = footer_tail.find("-----") {
                    out.push_str("[REDACTED_PRIVATE_KEY]");
                    rest = &footer_tail[final_dashes + 5..];
                    continue;
                }
            }
            out.push_str("[REDACTED_PRIVATE_KEY]");
            return out;
        }
        out.push_str(&rest[..start + 11]);
        rest = &rest[start + 11..];
    }
    out.push_str(rest);
    out
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

fn redact_bearer_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].len() >= 7
            && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
            && (bytes[i + 6] == b' ' || bytes[i + 6] == b'\t')
        {
            let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if boundary_ok {
                let mut j = i + 7;
                while j < bytes.len() && bytes[j] == b' ' {
                    j += 1;
                }
                let tok_start = j;
                while j < bytes.len() && is_token_char(bytes[j]) {
                    j += 1;
                }
                if j - tok_start >= 8 {
                    out.push_str(&input[i..tok_start]);
                    out.push_str("[REDACTED]");
                    i = j;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_prefixed_tokens(input: &str) -> String {
    const PREFIXES: &[&str] = &[
        "sk-ant-",
        "sk-or-",
        "sk-",
        "ghp_",
        "github_pat_",
        "hf_",
        "xoxb-",
        "AIza",
    ];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    'outer: while i < bytes.len() {
        let boundary_ok = i == 0 || !is_token_char(bytes[i - 1]) || bytes[i - 1] == b'=';
        if boundary_ok {
            for &pfx in PREFIXES {
                if bytes[i..].starts_with(pfx.as_bytes()) {
                    let mut j = i + pfx.len();
                    while j < bytes.len()
                        && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'-' | b'_'))
                    {
                        j += 1;
                    }
                    if j - i >= 16 {
                        out.push_str("[REDACTED_SECRET]");
                        i = j;
                        continue 'outer;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_env_assignments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, line) in input.split_inclusive('\n').enumerate() {
        let _ = idx;
        if let Some(eq) = line.find('=') {
            let lhs = line[..eq].trim();
            let key = lhs
                .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .next()
                .unwrap_or("")
                .to_ascii_uppercase();
            let is_sensitive_key = key.ends_with("_API_KEY")
                || key.ends_with("_TOKEN")
                || key.ends_with("_SECRET")
                || key == "PASSWORD"
                || key == "PASSWD"
                || key == "KAIC_CONTROL_TOKEN";
            let rhs = &line[eq + 1..];
            let has_newline = line.ends_with('\n');
            let rhs_trimmed = rhs.trim_end_matches(&['\r', '\n'][..]).trim();
            if is_sensitive_key && !rhs_trimmed.is_empty() && !rhs_trimmed.starts_with("[REDACTED")
            {
                out.push_str(&line[..=eq]);
                out.push_str("[REDACTED]");
                if has_newline {
                    out.push('\n');
                }
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatus {
    Pending,
    InProgress,
    Completed,
    Blocked,
}

impl PlanStepStatus {
    pub fn parse_str(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Ok(Self::Pending),
            "in_progress" | "in-progress" | "active" => Ok(Self::InProgress),
            "completed" | "done" => Ok(Self::Completed),
            "blocked" | "failed" => Ok(Self::Blocked),
            other => anyhow::bail!(
                "Недопустимый статус шага плана «{other}» (ожидалось: pending, in_progress, completed, blocked)"
            ),
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Self::Pending => "[ ]",
            Self::InProgress => "[>]",
            Self::Completed => "[x]",
            Self::Blocked => "[!]",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub title: String,
    pub status: PlanStepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskPlan {
    pub goal: String,
    pub steps: Vec<PlanStep>,
    pub updated_at_ms: u64,
}

impl TaskPlan {
    /// Компактное представление плана для сохранения при компакции контекста.
    pub fn render_compact(&self) -> String {
        let mut out = format!("Цель: {}", self.goal);
        for step in &self.steps {
            out.push_str(&format!(
                "\n- {} {} ({})",
                step.status.symbol(),
                step.title,
                step.id
            ));
            if let Some(note) = &step.notes
                && !note.trim().is_empty()
            {
                out.push_str(&format!(": {}", note.trim()));
            }
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpan {
    pub call_id: String,
    pub name: String,
    pub step: usize,
    pub started_at_ms: u64,
    pub finished_at_ms: u64,
    pub duration_ms: u64,
    pub ok: bool,
    pub parallel_batch_size: usize,
    pub summary: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionOutcome {
    #[default]
    Completed,
    VerifiedImplementationIncompleteSummary,
    Blocked,
    Cancelled,
}

impl CompletionOutcome {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Completed => "завершено",
            Self::VerifiedImplementationIncompleteSummary => {
                "реализация подтверждена проверкой (лимит шагов до финала)"
            }
            Self::Blocked => "заблокировано",
            Self::Cancelled => "отменено",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunTelemetry {
    pub task_id: String,
    pub provider: Option<ProviderKind>,
    pub model: String,
    pub started_at_ms: u64,
    pub finished_at_ms: u64,
    pub total_duration_ms: u64,
    pub model_calls: usize,
    pub backend_retries: usize,
    pub compactions: u32,
    pub deduplicated_tool_outputs: usize,
    pub tool_calls_total: usize,
    pub tool_calls_succeeded: usize,
    pub tool_calls_failed: usize,
    pub parallel_tool_batches: usize,
    pub approvals_requested: usize,
    pub approvals_granted: usize,
    pub approvals_denied: usize,
    pub estimated_prompt_tokens_peak: usize,
    pub output_tokens_reported: u32,
    pub enforced_sandbox_runs: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_isolation_level: Option<IsolationLevel>,
    pub tool_spans: Vec<ToolSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<TaskPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_mode: Option<WorkflowMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_explanation: Option<String>,
    #[serde(default)]
    pub verified_on_step_limit: bool,
    #[serde(default)]
    pub failure_fingerprints_seen: usize,
    #[serde(default)]
    pub completion_outcome: CompletionOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_inference: Option<crate::sse::FirstInference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_gen_tok_s_x100: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_gen_tok_s_x100: Option<u32>,
    #[serde(default)]
    pub context_saved_tokens_est: usize,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<PersistentStopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_reasoning_effort: Option<String>,
    #[serde(default)]
    pub live_effort_changes: usize,
    #[serde(default)]
    pub checkpoints_saved: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuditRecord {
    pub ts_ms: u64,
    pub task_id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Записывает одну JSONL-запись аудита с обязательным редактированием секретов.
pub fn append_audit_record(path: &Path, rec: &AuditRecord) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let clean = AuditRecord {
        ts_ms: rec.ts_ms,
        task_id: rec.task_id.clone(),
        kind: rec.kind.clone(),
        tool: rec.tool.clone(),
        summary: redact_secrets(&rec.summary),
        detail: rec.detail.as_deref().map(redact_secrets),
    };
    let mut line = serde_json::to_string(&clean).unwrap_or_else(|_| "{}".into());
    line.push('\n');
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_classification_and_backoff_work() {
        assert_eq!(
            classify_backend_error(&anyhow::anyhow!("HTTP 429 Too Many Requests"), false),
            BackendErrorKind::RateLimited
        );
        assert_eq!(
            classify_backend_error(
                &anyhow::anyhow!("insufficient_quota: credit balance is too low"),
                false
            ),
            BackendErrorKind::QuotaExhausted
        );
        assert!(!BackendErrorKind::QuotaExhausted.is_retryable());
        assert_eq!(
            retry_backoff_ms_persistent(BackendErrorKind::RateLimited, 10, 200),
            60_000
        );
        assert_eq!(
            classify_backend_error(&anyhow::anyhow!("HTTP 503 service unavailable"), false),
            BackendErrorKind::TransientNetwork
        );
        assert_eq!(
            classify_backend_error(&anyhow::anyhow!("request timed out"), false),
            BackendErrorKind::Timeout
        );
        assert_eq!(
            classify_backend_error(&anyhow::anyhow!("401 Unauthorized: invalid_api_key"), false),
            BackendErrorKind::AuthFailure
        );
        assert_eq!(
            classify_backend_error(&anyhow::anyhow!("connection reset"), true),
            BackendErrorKind::Cancelled
        );
        assert!(BackendErrorKind::RateLimited.is_retryable());
        assert!(BackendErrorKind::TransientNetwork.is_retryable());
        assert!(!BackendErrorKind::AuthFailure.is_retryable());
        assert_eq!(retry_backoff_ms(BackendErrorKind::RateLimited, 0, 200), 400);
        assert_eq!(
            retry_backoff_ms(BackendErrorKind::TransientNetwork, 5, 250),
            4_000
        );
        assert_eq!(retry_backoff_ms(BackendErrorKind::Fatal, 0, 250), 0);
    }

    #[test]
    fn secret_redaction_strips_tokens_env_and_pem_without_corrupting_code() {
        let sample = concat!(
            "Authorization: Bearer abcdef1234567890\n",
            "OPENAI_API_KEY=sk-proj-1234567890abcdef1234\n",
            "token=ghp_1234567890abcdefghij\n",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIBOgIBAAJBAKJ\n-----END RSA PRIVATE KEY-----\n",
            "cargo test --manifest-path Harness/Cargo.toml\n"
        );
        let cleaned = redact_secrets(sample);
        assert!(!cleaned.contains("abcdef1234567890"));
        assert!(!cleaned.contains("sk-proj-1234567890abcdef1234"));
        assert!(!cleaned.contains("ghp_1234567890abcdefghij"));
        assert!(!cleaned.contains("MIIBOgIBAAJBAKJ"));
        assert!(cleaned.contains("Authorization: Bearer [REDACTED]"));
        assert!(cleaned.contains("OPENAI_API_KEY=[REDACTED]"));
        assert!(cleaned.contains("[REDACTED_PRIVATE_KEY]"));
        assert!(cleaned.contains("cargo test --manifest-path Harness/Cargo.toml"));
    }

    #[test]
    fn task_plan_and_audit_log_redacted() {
        let plan = TaskPlan {
            goal: "Починить тест".into(),
            steps: vec![
                PlanStep {
                    id: "1".into(),
                    title: "Прочитать код".into(),
                    status: PlanStepStatus::Completed,
                    notes: None,
                },
                PlanStep {
                    id: "2".into(),
                    title: "Исправить баг".into(),
                    status: PlanStepStatus::InProgress,
                    notes: Some("строка 42".into()),
                },
            ],
            updated_at_ms: 100,
        };
        let rendered = plan.render_compact();
        assert!(rendered.contains("Цель: Починить тест"));
        assert!(rendered.contains("[x] Прочитать код (1)"));
        assert!(rendered.contains("[>] Исправить баг (2): строка 42"));

        let tmp = tempfile::tempdir().unwrap();
        let audit_path = tmp.path().join("logs/audit.jsonl");
        append_audit_record(
            &audit_path,
            &AuditRecord {
                ts_ms: now_epoch_ms(),
                task_id: "t1".into(),
                kind: "error".into(),
                tool: Some("http".into()),
                summary: "Bearer secret_token_value_123".into(),
                detail: Some("KAIC_CONTROL_TOKEN=supersecret123456".into()),
            },
        )
        .unwrap();
        let content = std::fs::read_to_string(&audit_path).unwrap();
        assert!(!content.contains("secret_token_value_123"));
        assert!(!content.contains("supersecret123456"));
        assert!(content.contains("[REDACTED]"));
    }
}

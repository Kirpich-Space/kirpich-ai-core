//! Нативный MCP-клиент (stdio + Streamable HTTP) и `kaic mcp-serve`
//! (экспорт уникальных возможностей KAIC наружу как стандартного MCP-сервера).
//!
//! Строго 0 внешних крейтов сверх существующего `Cargo.toml`, без утечки секретов,
//! с явным allowlist/denylist инструментов и HITL-защитой в агентном цикле.

use crate::agent::{
    CLOUD_PROVIDERS, HardwareBudget, LspAction, LspQueryRequest, ProjectIntelligenceIndex,
    ProviderKind, RoutingPolicy, WorkspaceGuard, analyze_task_profile,
    candidates_from_capabilities, find_cloud_provider, match_skills_for_prompt,
    plan_adaptive_execution, probe_providers, probe_subscription_auth_status, query_lsp,
    redact_secrets, resolve_preset_api_key, route_model,
};
use crate::memory;
use crate::network::Cancel;
use crate::storage;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpTransport {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env_keys: Vec<String>,
    },
    Http {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bearer_env: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub transport: McpTransport,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default)]
    pub denied_tools: Vec<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_true")]
    pub require_approval: bool,
}

fn default_true() -> bool {
    true
}

fn default_timeout_secs() -> u64 {
    15
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct McpRegistry {
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredMcpTool {
    pub server_name: String,
    pub tool_name: String,
    pub qualified_name: String,
    pub description: String,
    pub input_schema: Value,
    pub require_approval: bool,
}

pub fn validate_mcp_name(raw: &str) -> Result<&str> {
    let s = raw.trim();
    if s.is_empty()
        || s.len() > 40
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        bail!("Имя MCP-сервера должно содержать 1..40 символов [a-zA-Z0-9_-]: «{raw}»");
    }
    Ok(s)
}

pub fn is_tool_permitted(cfg: &McpServerConfig, tool_name: &str) -> bool {
    if cfg.denied_tools.iter().any(|d| d == tool_name || d == "*") {
        return false;
    }
    if cfg.allowed_tools.is_empty() {
        return true;
    }
    cfg.allowed_tools.iter().any(|a| a == tool_name || a == "*")
}

impl McpRegistry {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        storage::load_json(path)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        storage::save_json(path, self)
    }

    pub fn add(&mut self, cfg: McpServerConfig) -> Result<()> {
        let _ = validate_mcp_name(&cfg.name)?;
        if let McpTransport::Http { ref url, .. } = cfg.transport {
            let parsed = url::Url::parse(url.trim())
                .with_context(|| format!("Некорректный URL MCP-сервера: {url}"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                bail!("MCP HTTP-транспорт поддерживает только http/https: {url}");
            }
        }
        self.servers.retain(|s| s.name != cfg.name);
        self.servers.push(cfg);
        self.servers.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.servers.len();
        self.servers.retain(|s| s.name != name);
        self.servers.len() != before
    }

    pub fn set_enabled(&mut self, name: &str, enabled: bool) -> bool {
        if let Some(s) = self.servers.iter_mut().find(|s| s.name == name) {
            s.enabled = enabled;
            return true;
        }
        false
    }

    pub fn get(&self, name: &str) -> Option<&McpServerConfig> {
        self.servers.iter().find(|s| s.name == name)
    }
}

fn read_jsonrpc_message<R: BufRead>(reader: &mut R) -> Result<Option<Value>> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(len_str) = trimmed
            .strip_prefix("Content-Length:")
            .or_else(|| trimmed.strip_prefix("content-length:"))
        {
            let content_len: usize = len_str
                .trim()
                .parse()
                .context("Некорректный заголовок Content-Length")?;
            if content_len > 8 * 1024 * 1024 {
                bail!("MCP-сообщение превышает 8 МиБ");
            }
            loop {
                line.clear();
                let hn = reader.read_line(&mut line)?;
                if hn == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let mut body = vec![0u8; content_len];
            reader.read_exact(&mut body)?;
            let val: Value = serde_json::from_slice(&body)?;
            return Ok(Some(val));
        }
        let val: Value = serde_json::from_str(trimmed)
            .with_context(|| format!("Некорректный JSON-RPC от MCP: {trimmed}"))?;
        return Ok(Some(val));
    }
}

fn lookup_env_secret(key: &str, data_dir: Option<&Path>) -> Option<String> {
    if let Ok(v) = std::env::var(key)
        && !v.trim().is_empty()
    {
        return Some(v.trim().to_string());
    }
    data_dir
        .map(super::cloud_providers::read_dotenv)
        .and_then(|map| map.get(key).cloned())
        .filter(|v| !v.trim().is_empty())
}

fn stdio_rpc_session(
    cfg: &McpServerConfig,
    data_dir: Option<&Path>,
    request: Value,
) -> Result<Value> {
    let McpTransport::Stdio {
        command,
        args,
        env_keys,
    } = &cfg.transport
    else {
        bail!("Ожидался stdio-транспорт для MCP-сервера {}", cfg.name);
    };
    let mut cmd = Command::new(command);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for key in env_keys {
        if let Some(val) = lookup_env_secret(key, data_dir) {
            cmd.env(key, val);
        }
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Не удалось запустить MCP-сервер `{}` ({command})", cfg.name))?;
    let mut stdin = child
        .stdin
        .take()
        .context("Не удалось открыть stdin MCP-сервера")?;
    let stdout = child
        .stdout
        .take()
        .context("Не удалось открыть stdout MCP-сервера")?;

    let send_line = |writer: &mut dyn Write, msg: &Value| -> Result<()> {
        let raw = serde_json::to_string(msg)?;
        writeln!(writer, "{raw}")?;
        writer.flush()?;
        Ok(())
    };

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "kaic-harness", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    let notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
        "params": {}
    });
    send_line(&mut stdin, &init_req)?;

    let timeout = Duration::from_secs(cfg.timeout_secs.clamp(2, 120));
    let (tx, rx) = std::sync::mpsc::channel::<Result<Value>>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        // 1. Ответ на initialize
        match read_jsonrpc_message(&mut reader) {
            Ok(Some(_)) => {}
            Ok(None) => {
                let _ = tx.send(Err(anyhow::anyhow!(
                    "MCP-сервер закрыл stdout до ответа на initialize"
                )));
                return;
            }
            Err(e) => {
                let _ = tx.send(Err(e));
                return;
            }
        }
        // 2. Ждём ответ на основной запрос (id == 2)
        loop {
            match read_jsonrpc_message(&mut reader) {
                Ok(Some(msg)) if msg.get("id").is_some() => {
                    let _ = tx.send(Ok(msg));
                    return;
                }
                Ok(Some(_)) => continue,
                Ok(None) => {
                    let _ = tx.send(Err(anyhow::anyhow!(
                        "MCP-сервер закрыл stdout до ответа на запрос"
                    )));
                    return;
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            }
        }
    });

    send_line(&mut stdin, &notif)?;
    send_line(&mut stdin, &request)?;
    drop(stdin);

    let res = rx
        .recv_timeout(timeout)
        .unwrap_or_else(|_| Err(anyhow::anyhow!("Таймаут ответа MCP-сервера `{}`", cfg.name)));
    let _ = child.kill();
    let _ = child.wait();
    res
}

async fn http_rpc_call(
    cfg: &McpServerConfig,
    data_dir: Option<&Path>,
    request: Value,
) -> Result<Value> {
    let McpTransport::Http { url, bearer_env } = &cfg.transport else {
        bail!("Ожидался HTTP-транспорт для MCP-сервера {}", cfg.name);
    };
    let timeout = Duration::from_secs(cfg.timeout_secs.clamp(2, 120));
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(timeout)
        .build()?;
    let mut req = client
        .post(url.trim())
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .json(&request);
    if let Some(env_name) = bearer_env.as_deref()
        && let Some(token) = lookup_env_secret(env_name, data_dir)
    {
        req = req.bearer_auth(token);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("Ошибка HTTP-запроса к MCP-серверу `{}`", cfg.name))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("MCP-сервер `{}` вернул HTTP {status}", cfg.name);
    }
    let body = resp.text().await?;
    let trimmed = body.trim();
    if let Some(data_line) = trimmed.lines().find(|l| l.starts_with("data:")) {
        let payload = data_line.trim_start_matches("data:").trim();
        return Ok(serde_json::from_str(payload)?);
    }
    Ok(serde_json::from_str(trimmed)?)
}

async fn mcp_rpc(cfg: &McpServerConfig, data_dir: Option<&Path>, request: Value) -> Result<Value> {
    match &cfg.transport {
        McpTransport::Stdio { .. } => {
            let cfg_clone = cfg.clone();
            let dir_clone = data_dir.map(Path::to_path_buf);
            tokio::task::spawn_blocking(move || {
                stdio_rpc_session(&cfg_clone, dir_clone.as_deref(), request)
            })
            .await?
        }
        McpTransport::Http { .. } => http_rpc_call(cfg, data_dir, request).await,
    }
}

pub async fn list_server_tools(
    cfg: &McpServerConfig,
    data_dir: Option<&Path>,
) -> Result<Vec<DiscoveredMcpTool>> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    });
    let resp = mcp_rpc(cfg, data_dir, req).await?;
    if let Some(err) = resp.get("error") {
        bail!("MCP `{}` error: {}", cfg.name, err);
    }
    let tools_arr = resp["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for t in tools_arr {
        let Some(tname) = t["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if !is_tool_permitted(cfg, tname) {
            continue;
        }
        let desc = t["description"].as_str().unwrap_or("").to_string();
        let schema = t
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        out.push(DiscoveredMcpTool {
            server_name: cfg.name.clone(),
            tool_name: tname.to_string(),
            qualified_name: format!("mcp__{}__{}", cfg.name, tname),
            description: format!("[MCP:{}] {}", cfg.name, desc),
            input_schema: schema,
            require_approval: cfg.require_approval,
        });
    }
    Ok(out)
}

pub async fn call_server_tool(
    cfg: &McpServerConfig,
    data_dir: Option<&Path>,
    tool_name: &str,
    arguments: Value,
) -> Result<String> {
    if !is_tool_permitted(cfg, tool_name) {
        bail!(
            "Инструмент `{tool_name}` запрещён allowlist/denylist для MCP-сервера `{}`",
            cfg.name
        );
    }
    let req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": arguments
        }
    });
    let resp = mcp_rpc(cfg, data_dir, req).await?;
    if let Some(err) = resp.get("error") {
        bail!("MCP `{}` error: {}", cfg.name, err);
    }
    let result = &resp["result"];
    if let Some(arr) = result["content"].as_array() {
        let texts: Vec<String> = arr
            .iter()
            .filter_map(|c| c["text"].as_str().map(String::from))
            .collect();
        if !texts.is_empty() {
            return Ok(redact_secrets(&texts.join("\n")));
        }
    }
    Ok(redact_secrets(&serde_json::to_string_pretty(result)?))
}

pub async fn discover_enabled_mcp_tools(
    config_path: &Path,
    data_dir: Option<&Path>,
) -> (Vec<DiscoveredMcpTool>, Vec<String>) {
    let Ok(registry) = McpRegistry::load(config_path) else {
        return (Vec::new(), vec!["Не удалось прочитать mcp.json".into()]);
    };
    let mut tools = Vec::new();
    let mut warnings = Vec::new();
    for srv in registry.servers.iter().filter(|s| s.enabled) {
        match list_server_tools(srv, data_dir).await {
            Ok(mut list) => tools.append(&mut list),
            Err(e) => warnings.push(format!("MCP `{}` недоступен: {e:#}", srv.name)),
        }
    }
    (tools, warnings)
}

pub fn parse_qualified_mcp_name(qualified: &str) -> Option<(&str, &str)> {
    let rest = qualified.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

// ---------------------------------------------------------------------------
// KAIC-как-MCP-сервер (`kaic mcp-serve`) — отдаём наружу уникальные
// возможности KAIC (Swarm DAG, Project Intel, Router, Skills, Memory, LSP, Auth).
// ---------------------------------------------------------------------------

pub fn kaic_mcp_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "kaic_project_intel",
            "description": "Индекс архитектуры, граф зависимостей и анализ влияния изменений проекта (read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["summary", "retrieve", "impact"] },
                    "query": { "type": "string" },
                    "file": { "type": "string" }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "kaic_swarm_plan",
            "description": "Построить адаптивный DAG-план волн KAIC Swarm 3.0 для задачи (read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": { "type": "string" }
                },
                "required": ["task"]
            }
        }),
        json!({
            "name": "kaic_route_model",
            "description": "Объяснить выбор оптимальной модели маршрутизатором KAIC (read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": { "type": "string" },
                    "policy": { "type": "string", "enum": ["balanced", "quality", "cost", "latency", "local", "cloud"] }
                },
                "required": ["task"]
            }
        }),
        json!({
            "name": "kaic_skills_match",
            "description": "Подобрать релевантные скиллы KAIC под формулировку задачи.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["prompt"]
            }
        }),
        json!({
            "name": "kaic_memory_search",
            "description": "Кросс-сессионный поиск по MEMORY.md, USER.md, заметкам и прошлым чатам KAIC.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "kaic_lsp_query",
            "description": "Запросить нативный LSP (diagnostics, definition, references, hover).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["diagnostics", "definition", "references", "hover"] },
                    "path": { "type": "string" },
                    "line": { "type": "integer" },
                    "character": { "type": "integer" }
                },
                "required": ["action", "path"]
            }
        }),
        json!({
            "name": "kaic_auth_status",
            "description": "Безопасный статус готовности прямых API и подписок CLI (0 секретов).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "kaic_web_search",
            "description": "Статус поисковых провайдеров KAIC (DuckDuckGo, SearXNG, Tavily, Brave, Exa, Perplexity, Wikipedia, arXiv).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["providers"] }
                }
            }
        }),
        json!({
            "name": "kaic_connectors_list",
            "description": "Список подключённых коннекторов KAIC (включая плагины) без секретов.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "kaic_automations_status",
            "description": "Сводка Perplexity-style автоматизаций, шаблонов и последних запусков.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "kaic_desktop_doctor",
            "description": "Read-only диагностика KAIC Dynamic Mode 2.0 (композитор, экран, /dev/uinput, grim, clipboard, AT-SPI2, physical takeover).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "kaic_desktop_observe",
            "description": "Read-only наблюдение рабочего стола: список окон композитора и интерактивные элементы AT-SPI2 (без ввода).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_screenshot": { "type": "boolean" },
                    "ui_targets": { "type": "boolean" }
                }
            }
        }),
    ]
}

fn execute_kaic_mcp_tool(
    name: &str,
    args: &Value,
    workspace: &Path,
    data_dir: &Path,
) -> Result<String> {
    let guard = WorkspaceGuard::new(workspace)?;
    match name {
        "kaic_project_intel" => {
            let intel = ProjectIntelligenceIndex::load_or_build(&guard, Some(data_dir))?;
            let action = args["action"].as_str().unwrap_or("summary");
            match action {
                "summary" => Ok(intel.summary_text()),
                "retrieve" => {
                    let q = args["query"].as_str().unwrap_or("");
                    let ctx = intel.retrieve_focused_context(q, 8, 2_000);
                    Ok(serde_json::to_string_pretty(&ctx)?)
                }
                "impact" => {
                    let file = args["file"].as_str().unwrap_or("");
                    let rep = intel.analyze_change_impact(&[file.to_string()]);
                    Ok(serde_json::to_string_pretty(&rep)?)
                }
                other => bail!("Неизвестное action для kaic_project_intel: {other}"),
            }
        }
        "kaic_swarm_plan" => {
            let task = args["task"].as_str().unwrap_or("").trim();
            if task.is_empty() {
                bail!("Укажите task");
            }
            let intel = ProjectIntelligenceIndex::load_or_build(&guard, Some(data_dir)).ok();
            let profile = analyze_task_profile(task, intel.as_ref(), false);
            let candidates = candidates_from_capabilities(&probe_providers());
            let plan = plan_adaptive_execution(
                task,
                &profile,
                intel.as_ref(),
                &candidates,
                RoutingPolicy::Balanced,
            );
            Ok(serde_json::to_string_pretty(&plan)?)
        }
        "kaic_route_model" => {
            let task = args["task"].as_str().unwrap_or("").trim();
            let policy = args["policy"]
                .as_str()
                .and_then(|s| RoutingPolicy::parse_str(s).ok())
                .unwrap_or(RoutingPolicy::Balanced);
            let intel = ProjectIntelligenceIndex::load_or_build(&guard, Some(data_dir)).ok();
            let profile = analyze_task_profile(
                task,
                intel.as_ref(),
                matches!(policy, RoutingPolicy::LocalOnly),
            );
            let decision = route_model(
                &profile,
                &candidates_from_capabilities(&probe_providers()),
                policy,
                HardwareBudget {
                    available_ram_mib: 16_384,
                    available_vram_mib: 0,
                },
                None,
            )?;
            Ok(serde_json::to_string_pretty(&decision)?)
        }
        "kaic_skills_match" => {
            let prompt = args["prompt"].as_str().unwrap_or("");
            let limit = args["limit"].as_u64().unwrap_or(5).clamp(1, 20) as usize;
            let matched = match_skills_for_prompt(workspace, prompt, limit);
            Ok(serde_json::to_string_pretty(&matched)?)
        }
        "kaic_memory_search" => {
            let query = args["query"].as_str().unwrap_or("");
            let limit = args["limit"].as_u64().unwrap_or(8).clamp(1, 20) as usize;
            let hits = memory::search_sessions_and_memory(data_dir, Some(workspace), query, limit)?;
            Ok(serde_json::to_string_pretty(&hits)?)
        }
        "kaic_lsp_query" => {
            let action = match args["action"].as_str().unwrap_or("diagnostics") {
                "diagnostics" => LspAction::Diagnostics,
                "definition" => LspAction::Definition,
                "references" => LspAction::References,
                "hover" => LspAction::Hover,
                other => bail!("Неизвестный LSP action: {other}"),
            };
            let req = LspQueryRequest {
                action,
                path: args["path"].as_str().unwrap_or("").to_string(),
                line: args["line"].as_u64().map(|v| v as usize),
                character: args["character"].as_u64().map(|v| v as usize),
                max_results: Some(40),
                server_override: None,
            };
            let res = query_lsp(&guard, &req, &Cancel::default())?;
            Ok(serde_json::to_string_pretty(&res)?)
        }
        "kaic_auth_status" => {
            let apis: Vec<_> = CLOUD_PROVIDERS
                .iter()
                .map(|p| {
                    json!({
                        "id": p.id,
                        "configured": resolve_preset_api_key(p, Some(data_dir)).is_some(),
                    })
                })
                .collect();
            let subs: Vec<_> = [
                ProviderKind::CodexCli,
                ProviderKind::ClaudeCli,
                ProviderKind::AgyCli,
            ]
            .into_iter()
            .map(probe_subscription_auth_status)
            .collect();
            let _ = find_cloud_provider("openrouter");
            Ok(serde_json::to_string_pretty(&json!({
                "direct_apis": apis,
                "subscriptions": subs,
            }))?)
        }
        "kaic_web_search" => {
            let providers = crate::agent::web_search::probe_search_providers(Some(data_dir));
            Ok(serde_json::to_string_pretty(&json!({
                "providers": providers,
                "note": "Для живого веб-поиска используйте `kaic search <query>` или инструмент `web_search` с `--allow-web`."
            }))?)
        }
        "kaic_connectors_list" => {
            let reg = crate::agent::connectors::ConnectorRegistry::load_effective(
                data_dir,
                Some(workspace),
            );
            Ok(serde_json::to_string_pretty(&reg.connectors)?)
        }
        "kaic_automations_status" => {
            let store =
                crate::agent::automations::AutomationStore::open(&data_dir.join("automations"));
            let tasks = store.list().unwrap_or_default();
            let now = crate::storage::epoch_now().unwrap_or_default();
            let due = store.due_tasks(now).map(|d| d.len()).unwrap_or(0);
            let templates: Vec<&str> = crate::agent::automations::BUILTIN_AUTOMATION_TEMPLATES
                .iter()
                .map(|t| t.id)
                .collect();
            Ok(serde_json::to_string_pretty(&json!({
                "total": tasks.len(),
                "active": tasks.iter().filter(|t| t.enabled).count(),
                "due_now": due,
                "templates": templates,
            }))?)
        }
        "kaic_desktop_doctor" => {
            let report = crate::agent::dynamic_desktop::run_desktop_doctor();
            Ok(serde_json::to_string_pretty(&report)?)
        }
        "kaic_desktop_observe" => {
            let want_shot = args["include_screenshot"].as_bool().unwrap_or(false);
            let want_targets = args["ui_targets"].as_bool().unwrap_or(true);
            let wins = crate::agent::dynamic_desktop::query_compositor_windows_structured();
            if want_shot {
                let cap = crate::agent::vision::capture_desktop_observation(
                    None,
                    true,
                    want_targets,
                    None,
                    None,
                    &Cancel::default(),
                )?;
                Ok(serde_json::to_string_pretty(&json!({
                    "image_path": cap.path,
                    "screen_w": cap.screen_w,
                    "screen_h": cap.screen_h,
                    "capture_ms": cap.capture_ms,
                    "windows": wins,
                    "ui_targets": cap.ui_targets,
                }))?)
            } else {
                let (sw, sh) = crate::agent::uinput_linux::detect_screen_size();
                let targets = if want_targets {
                    crate::agent::dynamic_desktop::query_atspi_ui_targets(
                        sw,
                        sh,
                        60,
                        &Cancel::default(),
                    )
                } else {
                    Vec::new()
                };
                Ok(serde_json::to_string_pretty(&json!({
                    "screen_w": sw,
                    "screen_h": sh,
                    "windows": wins,
                    "ui_targets": targets,
                }))?)
            }
        }
        other => bail!("Неизвестный инструмент KAIC MCP: {other}"),
    }
}

/// Обрабатывает один JSON-RPC 2.0 запрос для `kaic mcp-serve`.
pub fn handle_kaic_mcp_request(req: &Value, workspace: &Path, data_dir: &Path) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req["method"].as_str().unwrap_or("");
    if method.starts_with("notifications/") || id.is_none() {
        return None;
    }
    let id = id.unwrap();
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": {
                "name": "kaic-mcp-server",
                "version": env!("CARGO_PKG_VERSION")
            }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": kaic_mcp_tool_definitions() })),
        "tools/call" => {
            let name = req["params"]["name"].as_str().unwrap_or("");
            let args = req["params"]
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match execute_kaic_mcp_tool(name, &args, workspace, data_dir) {
                Ok(text) => Ok(json!({
                    "content": [{ "type": "text", "text": redact_secrets(&text) }],
                    "isError": false
                })),
                Err(e) => Ok(json!({
                    "content": [{ "type": "text", "text": format!("Ошибка: {e:#}") }],
                    "isError": true
                })),
            }
        }
        other => Err((-32601, format!("Method not found: {other}"))),
    };
    Some(match result {
        Ok(val) => json!({ "jsonrpc": "2.0", "id": id, "result": val }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }),
    })
}

/// Запускает `kaic mcp-serve` поверх stdin/stdout (newline-delimited JSON-RPC 2.0).
pub fn serve_kaic_mcp_stdio(workspace: &Path, data_dir: &Path) -> Result<()> {
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    while let Some(req) = read_jsonrpc_message(&mut reader)? {
        if let Some(resp) = handle_kaic_mcp_request(&req, workspace, data_dir) {
            let raw = serde_json::to_string(&resp)?;
            writeln!(writer, "{raw}")?;
            writer.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn stdio_mcp_client_respects_allowlist_and_executes_tool() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("mock-mcp.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}}}}'
      ;;
    *'"method":"tools/list"'*)
      echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo_ok","description":"echo","inputSchema":{"type":"object"}},{"name":"blocked_op","description":"no","inputSchema":{"type":"object"}}]}}'
      ;;
    *'"method":"tools/call"'*)
      echo '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"MCP_ECHO_RESULT"}]}}'
      ;;
  esac
done
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let cfg = McpServerConfig {
            name: "mock".into(),
            transport: McpTransport::Stdio {
                command: script.display().to_string(),
                args: vec![],
                env_keys: vec![],
            },
            enabled: true,
            allowed_tools: vec!["echo_ok".into()],
            denied_tools: vec!["blocked_op".into()],
            timeout_secs: 5,
            require_approval: true,
        };
        let tools = list_server_tools(&cfg, None).await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].qualified_name, "mcp__mock__echo_ok");
        assert!(
            call_server_tool(&cfg, None, "blocked_op", json!({}))
                .await
                .is_err()
        );
        let out = call_server_tool(&cfg, None, "echo_ok", json!({"msg": "hi"}))
            .await
            .unwrap();
        assert!(out.contains("MCP_ECHO_RESULT"));
    }

    #[tokio::test]
    async fn http_mcp_client_calls_loopback_jsonrpc_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            let body = r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"ping_tool","description":"ping","inputSchema":{"type":"object"}}]}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });
        let cfg = McpServerConfig {
            name: "http-mock".into(),
            transport: McpTransport::Http {
                url: format!("http://127.0.0.1:{port}/mcp"),
                bearer_env: None,
            },
            enabled: true,
            allowed_tools: vec![],
            denied_tools: vec![],
            timeout_secs: 5,
            require_approval: true,
        };
        let tools = list_server_tools(&cfg, None).await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool_name, "ping_tool");
        srv.await.unwrap();
    }

    #[test]
    fn kaic_mcp_server_handles_initialize_list_and_tools_call() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        memory::command(&data, &ws, "remember arch используем чистый Rust").unwrap();

        let init = handle_kaic_mcp_request(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            &ws,
            &data,
        )
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "kaic-mcp-server");

        let list = handle_kaic_mcp_request(
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            &ws,
            &data,
        )
        .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 12);

        let call = handle_kaic_mcp_request(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "kaic_memory_search", "arguments": { "query": "Rust" } }
            }),
            &ws,
            &data,
        )
        .unwrap();
        assert_eq!(call["result"]["isError"], false);
        assert!(
            call["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Rust")
        );

        let swarm = handle_kaic_mcp_request(
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "kaic_swarm_plan", "arguments": { "task": "добавить тест" } }
            }),
            &ws,
            &data,
        )
        .unwrap();
        assert_eq!(swarm["result"]["isError"], false);
    }
}

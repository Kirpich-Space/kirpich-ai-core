//! Hermes-style CLI подкоманды KAIC (`setup`, `profile`, `cron`, `mcp`, `mcp-serve`, `gateway`).
//!
//! Все операции используют нативный Rust-runtime KAIC без Python/Node/Electron,
//! не хранят секреты вне приватного `.env` (`chmod 0600`) и сохраняют границы безопасности.

use anyhow::{Context, Result, bail};
use kaic_harness::{
    agent::{
        CLOUD_PROVIDERS, ChannelConfig, ChannelKind, CronDelivery, CronJob, CronRunRecord,
        CronSchedule, CronStore, GatewayConfig, InitSystem, McpRegistry, McpServerConfig,
        McpTransport, ProviderKind, find_in_path, list_server_tools,
        probe_subscription_auth_status, render_gateway_service_script, resolve_preset_api_key,
        resolve_vertex_config, send_channel_message, serve_kaic_mcp_stdio,
    },
    profiles, storage,
};
use serde_json::json;
use std::path::{Path, PathBuf};

pub(super) fn extract_global_profile(args: &[String]) -> Result<(Option<String>, Vec<String>)> {
    let mut profile = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut i = 0usize;
    while i < args.len() {
        if (args[i] == "--profile" || args[i] == "-P") && i + 1 < args.len() {
            profile = Some(profiles::validate_profile_name(&args[i + 1])?.to_string());
            i += 2;
            continue;
        }
        rest.push(args[i].clone());
        i += 1;
    }
    Ok((profile, rest))
}

pub(super) fn resolve_base_and_profile_dir(
    profile_override: Option<&str>,
) -> Result<(PathBuf, PathBuf)> {
    let base = storage::kaic_data_dir()?;
    let active = profiles::resolve_profile_data_dir(&base, profile_override)?;
    Ok((base, active))
}

fn resolve_ws(custom: Option<PathBuf>) -> Result<PathBuf> {
    match custom {
        Some(p) => Ok(std::path::absolute(p)?),
        None => Ok(std::env::current_dir()?),
    }
}

pub(super) fn run_setup(args: &[String], profile_override: Option<&str>) -> Result<()> {
    let as_json = args.iter().any(|a| a == "--json");
    let non_interactive = args.iter().any(|a| a == "--non-interactive") || as_json;
    let (base, data_dir) = resolve_base_and_profile_dir(profile_override)?;
    let profile_name = profile_override
        .map(String::from)
        .unwrap_or_else(|| profiles::active_profile_name(&base));
    let cwd = std::env::current_dir().ok();
    let (gguf_models, _) = kaic_harness::catalog::discover_with_workspace(
        Path::new(kaic_harness::catalog::MODEL_ROOT),
        Some(&data_dir),
        cwd.as_deref(),
    );
    let gguf_count = gguf_models
        .iter()
        .filter(|m| m.loadable() && m.kind() == kaic_harness::catalog::ModelKind::Text)
        .count();
    let api_configured: Vec<&str> = CLOUD_PROVIDERS
        .iter()
        .filter(|p| resolve_preset_api_key(p, Some(&data_dir)).is_some())
        .map(|p| p.id)
        .collect();
    let vertex = resolve_vertex_config(Some(&data_dir));
    let subs: Vec<_> = [
        ProviderKind::CodexCli,
        ProviderKind::ClaudeCli,
        ProviderKind::AgyCli,
    ]
    .into_iter()
    .map(probe_subscription_auth_status)
    .collect();
    let mcp_count = McpRegistry::load(&data_dir.join("mcp.json"))
        .map(|r| r.servers.len())
        .unwrap_or(0);
    let gw_count = GatewayConfig::load(&data_dir.join("gateway.json"))
        .map(|g| g.channels.len())
        .unwrap_or(0);
    let cron_count = CronStore::open(&data_dir.join("cron"))
        .list()
        .map(|l| l.len())
        .unwrap_or(0);
    let search_providers = kaic_harness::agent::probe_search_providers(Some(&data_dir));
    let search_api_count = search_providers
        .iter()
        .filter(|p| p.requires_config && p.configured)
        .count();
    let conn_count =
        kaic_harness::agent::ConnectorRegistry::load_effective(&data_dir, cwd.as_deref())
            .connectors
            .len();
    let plugin_count = kaic_harness::agent::list_effective_plugins(
        cwd.as_deref().unwrap_or(&data_dir),
        Some(&data_dir),
    )
    .len();
    let auto_count = kaic_harness::agent::AutomationStore::open(&data_dir.join("automations"))
        .list()
        .map(|l| l.len())
        .unwrap_or(0);

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "profile": profile_name,
                "data_dir": data_dir,
                "local_gguf_models": gguf_count,
                "direct_apis_configured": api_configured,
                "direct_apis_total": CLOUD_PROVIDERS.len(),
                "vertex_configured": vertex.is_some(),
                "subscriptions": subs,
                "mcp_servers": mcp_count,
                "gateway_channels": gw_count,
                "cron_jobs": cron_count,
                "search_api_providers_configured": search_api_count,
                "search_providers_total": search_providers.len(),
                "connectors": conn_count,
                "plugins": plugin_count,
                "automations": auto_count,
            }))?
        );
        return Ok(());
    }

    println!(
        "KAIC Setup · профиль: {profile_name} ({})",
        data_dir.display()
    );
    println!("  • Локальные GGUF модели: {gguf_count} (0$ локальный режим)");
    println!(
        "  • Прямые облачные API: {}/{} настроено{}",
        api_configured.len(),
        CLOUD_PROVIDERS.len(),
        if api_configured.is_empty() {
            String::new()
        } else {
            format!(" ({})", api_configured.join(", "))
        }
    );
    println!(
        "  • Google Vertex AI (ADC): {}",
        if let Some((p, l)) = &vertex {
            format!("{p}/{l}")
        } else {
            "не настроен (`kaic auth vertex --project <id>`)".into()
        }
    );
    println!("  • Подписки CLI:");
    for s in &subs {
        println!("    - {}: {}", s.id, s.summary_ru);
    }
    println!("  • MCP-серверы: {mcp_count} (`kaic mcp list`)");
    println!("  • Каналы Gateway: {gw_count} (`kaic gateway status`)");
    println!("  • Cron-задачи: {cron_count} (`kaic cron list`)");
    println!(
        "  • Поиск в интернете: {search_api_count} API + zero-key (DuckDuckGo/Wikipedia/arXiv) (`kaic search providers`)"
    );
    println!("  • Коннекторы: {conn_count} (`kaic connector list`)");
    println!("  • Плагины: {plugin_count} (`kaic plugin list`)");
    println!("  • Автоматизации: {auto_count} (`kaic auto list`)");
    if !non_interactive {
        println!("\nБыстрый старт:");
        println!(
            "  kaic auth openrouter                    # OAuth PKCE (Claude/Gemini/GPT/DeepSeek)"
        );
        println!("  kaic auth key <provider> <secret>       # прямой API-ключ (0600 .env)");
        println!("  kaic profile create work --clone default # изолированный профиль");
        println!("  kaic gateway service-script --init runit # сервис Artix Runit");
    }
    Ok(())
}

pub(super) fn run_profile(args: &[String]) -> Result<()> {
    let base = storage::kaic_data_dir()?;
    let as_json = args.iter().any(|a| a == "--json");
    let pos: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| *a != "--json")
        .collect();
    let sub = pos.first().copied().unwrap_or("list");
    match sub {
        "list" | "ls" => {
            let items = profiles::list_profiles(&base)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else {
                for p in items {
                    let mark = if p.active { "*" } else { " " };
                    println!(
                        "{mark} {:<20} soul={} user={} mem={}  {}",
                        p.name,
                        u8::from(p.has_soul),
                        u8::from(p.has_user),
                        u8::from(p.has_memory),
                        p.data_dir.display()
                    );
                }
            }
        }
        "create" | "new" => {
            let name = pos.get(1).copied().ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic profile create <name> [--clone <src>]")
            })?;
            let clone_from = args
                .windows(2)
                .find(|w| w[0] == "--clone")
                .map(|w| w[1].as_str());
            let dir = profiles::create_profile(&base, name, clone_from)?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({ "name": name, "data_dir": dir, "secrets_copied": false })
                    )?
                );
            } else {
                println!("Создан профиль `{name}`: {}", dir.display());
                if clone_from.is_some() {
                    println!("Примечание: `.env` с секретами НЕ копируется автоматически.");
                }
            }
        }
        "use" | "switch" => {
            let name = pos
                .get(1)
                .copied()
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic profile use <name>"))?;
            let dir = profiles::use_profile(&base, name)?;
            println!("Активный профиль: `{name}` ({})", dir.display());
        }
        "delete" | "rm" => {
            let name = pos
                .get(1)
                .copied()
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic profile delete <name>"))?;
            profiles::delete_profile(&base, name)?;
            println!("Профиль `{name}` удалён.");
        }
        "show" => {
            let active = profiles::active_profile_name(&base);
            let dir = profiles::resolve_profile_data_dir(&base, None)?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "active": active, "data_dir": dir }))?
                );
            } else {
                println!("Активный профиль: {active}\nКаталог: {}", dir.display());
            }
        }
        "soul" | "user" | "memory" => {
            let fname = match sub {
                "soul" => profiles::SOUL_MD,
                "user" => profiles::USER_MD,
                _ => profiles::MEMORY_MD,
            };
            let dir = profiles::resolve_profile_data_dir(&base, None)?;
            let text = pos[1..].join(" ");
            if text.trim().is_empty() {
                println!(
                    "{}",
                    profiles::read_profile_markdown(&dir, fname)?
                        .unwrap_or_else(|| format!("{fname} пуст."))
                );
            } else {
                let p = profiles::write_profile_markdown(&dir, fname, &text)?;
                println!("{fname} сохранён: {}", p.display());
            }
        }
        "export" => {
            let name = pos.get(1).copied().ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic profile export <name> <output.json>")
            })?;
            let out = pos.get(2).copied().ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic profile export <name> <output.json>")
            })?;
            let rep = profiles::export_profile_bundle(&base, name, Path::new(out))?;
            println!("{}", serde_json::to_string_pretty(&rep)?);
        }
        "import" => {
            let file = pos.get(1).copied().ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic profile import <bundle.json> [target_name]")
            })?;
            let target = pos.get(2).copied();
            let imported = profiles::import_profile_bundle(&base, Path::new(file), target)?;
            println!("Импортирован профиль `{imported}`.");
        }
        other => bail!(
            "Неизвестная подкоманда `kaic profile {other}` (list|create|use|delete|show|soul|user|export|import)"
        ),
    }
    Ok(())
}

pub(super) fn run_cron(args: &[String], profile_override: Option<&str>) -> Result<()> {
    let (_base, data_dir) = resolve_base_and_profile_dir(profile_override)?;
    let store = CronStore::open(&data_dir.join("cron"));
    let as_json = args.iter().any(|a| a == "--json");
    let sub = args.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" | "ls" => {
            let jobs = store.list()?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&jobs)?);
            } else if jobs.is_empty() {
                println!("Cron-задач нет.");
            } else {
                for j in jobs {
                    let st = if j.enabled { "active" } else { "paused" };
                    let mode = if j.local_first { "local" } else { "auto" };
                    println!(
                        "{:<20} [{st:<6}] {:<14} ({mode}) runs={} — {}",
                        j.id, j.schedule, j.run_count, j.name
                    );
                }
            }
        }
        "status" => {
            let jobs = store.list()?;
            let now = storage::epoch_now().unwrap_or_default();
            let due = store.due_jobs(now)?.len();
            let active = jobs.iter().filter(|j| j.enabled).count();
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "total": jobs.len(),
                        "active": active,
                        "due_now": due,
                        "cron_dir": store.dir(),
                    }))?
                );
            } else {
                println!(
                    "Cron: всего {}, активных {active}, готовых к запуску {due} ({})",
                    jobs.len(),
                    store.dir().display()
                );
            }
        }
        "create" | "add" => {
            let mut id = String::new();
            let mut name = String::new();
            let mut schedule = String::new();
            let mut prompt = String::new();
            let mut workspace: Option<PathBuf> = None;
            let mut local_first = true;
            let mut delivery = CronDelivery::None;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--id" => {
                        i += 1;
                        id = args.get(i).cloned().unwrap_or_default();
                    }
                    "--name" => {
                        i += 1;
                        name = args.get(i).cloned().unwrap_or_default();
                    }
                    "--schedule" | "-s" => {
                        i += 1;
                        schedule = args.get(i).cloned().unwrap_or_default();
                    }
                    "--prompt" | "-p" => {
                        i += 1;
                        prompt = args.get(i).cloned().unwrap_or_default();
                    }
                    "--workspace" | "-C" => {
                        i += 1;
                        workspace = args.get(i).map(PathBuf::from);
                    }
                    "--cloud" => local_first = false,
                    "--deliver-file" => {
                        i += 1;
                        if let Some(p) = args.get(i) {
                            delivery = CronDelivery::File {
                                path: PathBuf::from(p),
                            };
                        }
                    }
                    "--deliver-webhook" => {
                        i += 1;
                        if let Some(u) = args.get(i) {
                            delivery = CronDelivery::Webhook { url: u.clone() };
                        }
                    }
                    "--deliver-channel" => {
                        i += 1;
                        if let Some(c) = args.get(i) {
                            delivery = CronDelivery::GatewayChannel {
                                channel_id: c.clone(),
                            };
                        }
                    }
                    other => bail!("Неизвестный аргумент `kaic cron create`: {other}"),
                }
                i += 1;
            }
            if id.is_empty() {
                id = format!("job-{}", &uuid::Uuid::new_v4().to_string()[..8]);
            }
            let _ = CronSchedule::parse(&schedule)?;
            let job = store.create(CronJob {
                id,
                name,
                schedule,
                prompt,
                workspace: resolve_ws(workspace)?,
                provider: None,
                model: None,
                local_first,
                quota_saver: true,
                delivery,
                enabled: true,
                created_at: 0,
                last_run_at: None,
                last_status: None,
                run_count: 0,
            })?;
            println!("{}", serde_json::to_string_pretty(&job)?);
        }
        "pause" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic cron pause <id>"))?;
            let ok = store.set_enabled(id, false)?;
            println!("Пауза `{id}`: {ok}");
        }
        "resume" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic cron resume <id>"))?;
            let ok = store.set_enabled(id, true)?;
            println!("Возобновление `{id}`: {ok}");
        }
        "remove" | "rm" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic cron remove <id>"))?;
            let ok = store.remove(id)?;
            println!("Удаление `{id}`: {ok}");
        }
        "history" => {
            let filter = args.get(1).map(String::as_str).filter(|s| *s != "--json");
            let hist = store.history(filter, 30)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&hist)?);
            } else if hist.is_empty() {
                println!("История запусков cron пуста.");
            } else {
                for r in hist {
                    println!(
                        "{} [{}] {} — {}",
                        r.job_id,
                        if r.ok { "ok" } else { "err" },
                        r.finished_at,
                        r.summary
                    );
                }
            }
        }
        "run" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic cron run <id>"))?;
            let job = store
                .get(id)?
                .ok_or_else(|| anyhow::anyhow!("Cron-задача `{id}` не найдена"))?;
            execute_cron_job_record(&store, &data_dir, &job)?;
        }
        "daemon" => {
            let once = args.iter().any(|a| a == "--once");
            loop {
                let now = storage::epoch_now().unwrap_or_default();
                let due = store.due_jobs(now)?;
                for job in due {
                    let _ = execute_cron_job_record(&store, &data_dir, &job);
                }
                if once {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
        }
        other => bail!(
            "Неизвестная подкоманда `kaic cron {other}` (list|status|create|pause|resume|remove|history|run|daemon)"
        ),
    }
    Ok(())
}

fn execute_cron_job_record(store: &CronStore, data_dir: &Path, job: &CronJob) -> Result<()> {
    let started_at = storage::epoch_now().unwrap_or_default();
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["run", "-C"])
        .arg(&job.workspace)
        .arg("--policy")
        .arg("read_only")
        .arg("--exec-policy")
        .arg("safe_inspect_only");
    if let Some(p) = &job.provider {
        cmd.args(["--provider", p]);
    }
    if let Some(m) = &job.model {
        cmd.args(["--model", m]);
    }
    cmd.arg(&job.prompt);
    let out = cmd.output();
    let (ok, summary) = match out {
        Ok(o) => {
            let text = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            let body = if !text.is_empty() { text } else { err };
            let clipped: String = body.chars().take(500).collect();
            (o.status.success(), clipped)
        }
        Err(e) => (false, format!("{e:#}")),
    };
    let delivery_note = match &job.delivery {
        CronDelivery::None => None,
        CronDelivery::File { path } => {
            let _ = std::fs::write(path, summary.as_bytes());
            Some(format!("file:{}", path.display()))
        }
        CronDelivery::Webhook { url } => {
            let ch = ChannelConfig {
                id: format!("cron-{}", job.id),
                kind: ChannelKind::Webhook,
                target: url.clone(),
                secret_env: None,
                profile: None,
                enabled: true,
                allow_from: vec![],
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            Some(
                rt.block_on(send_channel_message(&ch, data_dir, &summary))
                    .unwrap_or_else(|e| format!("webhook err: {e:#}")),
            )
        }
        CronDelivery::GatewayChannel { channel_id } => {
            let gw = GatewayConfig::load(&data_dir.join("gateway.json"))?;
            if let Some(ch) = gw.get(channel_id) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                Some(
                    rt.block_on(send_channel_message(ch, data_dir, &summary))
                        .unwrap_or_else(|e| format!("channel err: {e:#}")),
                )
            } else {
                Some(format!("channel `{channel_id}` not found"))
            }
        }
    };
    let finished_at = storage::epoch_now().unwrap_or_default();
    let rec = CronRunRecord {
        job_id: job.id.clone(),
        started_at,
        finished_at,
        ok,
        summary,
        delivery_note,
    };
    store.record_run(&rec)?;
    println!("{}", serde_json::to_string_pretty(&rec)?);
    Ok(())
}

pub(super) fn run_mcp(args: &[String], profile_override: Option<&str>) -> Result<()> {
    let (_base, data_dir) = resolve_base_and_profile_dir(profile_override)?;
    let cfg_path = data_dir.join("mcp.json");
    let as_json = args.iter().any(|a| a == "--json");
    let sub = args.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" | "ls" => {
            let reg = McpRegistry::load(&cfg_path)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&reg.servers)?);
            } else if reg.servers.is_empty() {
                println!("MCP-серверы не настроены ({}).", cfg_path.display());
            } else {
                for s in reg.servers {
                    let st = if s.enabled { "on" } else { "off" };
                    let kind = match s.transport {
                        McpTransport::Stdio { ref command, .. } => format!("stdio:{command}"),
                        McpTransport::Http { ref url, .. } => format!("http:{url}"),
                    };
                    println!("{:<20} [{st:<3}] {kind}", s.name);
                }
            }
        }
        "add" => {
            let name = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic mcp add <name> (--command <cmd> [--arg <a>]... | --url <url>)"))?;
            let mut command: Option<String> = None;
            let mut cmd_args = Vec::new();
            let mut env_keys = Vec::new();
            let mut url: Option<String> = None;
            let mut bearer_env: Option<String> = None;
            let mut allowed_tools = Vec::new();
            let mut denied_tools = Vec::new();
            let mut require_approval = true;
            let mut i = 2usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--command" => {
                        i += 1;
                        command = args.get(i).cloned();
                    }
                    "--arg" => {
                        i += 1;
                        if let Some(v) = args.get(i) {
                            cmd_args.push(v.clone());
                        }
                    }
                    "--env" => {
                        i += 1;
                        if let Some(v) = args.get(i) {
                            env_keys.push(v.clone());
                        }
                    }
                    "--url" => {
                        i += 1;
                        url = args.get(i).cloned();
                    }
                    "--bearer-env" => {
                        i += 1;
                        bearer_env = args.get(i).cloned();
                    }
                    "--allow" => {
                        i += 1;
                        if let Some(v) = args.get(i) {
                            allowed_tools.push(v.clone());
                        }
                    }
                    "--deny" => {
                        i += 1;
                        if let Some(v) = args.get(i) {
                            denied_tools.push(v.clone());
                        }
                    }
                    "--no-approval" => require_approval = false,
                    other => bail!("Неизвестный аргумент `kaic mcp add`: {other}"),
                }
                i += 1;
            }
            let transport = match (command, url) {
                (Some(command), None) => McpTransport::Stdio {
                    command,
                    args: cmd_args,
                    env_keys,
                },
                (None, Some(url)) => McpTransport::Http { url, bearer_env },
                _ => bail!("Укажите ровно один транспорт: `--command <cmd>` или `--url <url>`"),
            };
            let mut reg = McpRegistry::load(&cfg_path)?;
            reg.add(McpServerConfig {
                name: name.clone(),
                transport,
                enabled: true,
                allowed_tools,
                denied_tools,
                timeout_secs: 15,
                require_approval,
            })?;
            reg.save(&cfg_path)?;
            println!("MCP-сервер `{name}` сохранён в {}", cfg_path.display());
        }
        "remove" | "rm" => {
            let name = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic mcp remove <name>"))?;
            let mut reg = McpRegistry::load(&cfg_path)?;
            let ok = reg.remove(name);
            reg.save(&cfg_path)?;
            println!("Удаление MCP `{name}`: {ok}");
        }
        "enable" | "disable" => {
            let name = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic mcp {sub} <name>"))?;
            let mut reg = McpRegistry::load(&cfg_path)?;
            let ok = reg.set_enabled(name, sub == "enable");
            reg.save(&cfg_path)?;
            println!("MCP `{name}` -> {sub}: {ok}");
        }
        "tools" | "test" => {
            let target = args.get(1).map(String::as_str).filter(|s| *s != "--json");
            let reg = McpRegistry::load(&cfg_path)?;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let mut all = Vec::new();
            for s in reg
                .servers
                .iter()
                .filter(|s| s.enabled && target.is_none_or(|t| s.name == t))
            {
                let mut found = rt.block_on(list_server_tools(s, Some(&data_dir)))?;
                all.append(&mut found);
            }
            println!("{}", serde_json::to_string_pretty(&all)?);
        }
        other => bail!(
            "Неизвестная подкоманда `kaic mcp {other}` (list|add|remove|enable|disable|tools|test)"
        ),
    }
    Ok(())
}

pub(super) fn run_mcp_serve(args: &[String], profile_override: Option<&str>) -> Result<()> {
    let mut workspace: Option<PathBuf> = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                workspace = args.get(i).map(PathBuf::from);
            }
            other => bail!("Неизвестный аргумент `kaic mcp-serve`: {other}"),
        }
        i += 1;
    }
    let (_base, data_dir) = resolve_base_and_profile_dir(profile_override)?;
    let ws = resolve_ws(workspace)?;
    serve_kaic_mcp_stdio(&ws, &data_dir)
}

pub(super) fn run_gateway(args: &[String], profile_override: Option<&str>) -> Result<()> {
    let (base, data_dir) = resolve_base_and_profile_dir(profile_override)?;
    let profile_name = profile_override
        .map(String::from)
        .unwrap_or_else(|| profiles::active_profile_name(&base));
    let cfg_path = data_dir.join("gateway.json");
    let as_json = args.iter().any(|a| a == "--json");
    let sub = args.first().map(String::as_str).unwrap_or("status");
    match sub {
        "status" | "list" => {
            let gw = GatewayConfig::load(&cfg_path)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&gw.channels)?);
            } else if gw.channels.is_empty() {
                println!("Каналы Gateway не настроены ({}).", cfg_path.display());
            } else {
                for c in gw.channels {
                    println!(
                        "{:<18} [{:<8}] {} (secret_env: {})",
                        c.id,
                        c.kind.id(),
                        c.target,
                        c.secret_env.as_deref().unwrap_or("-")
                    );
                }
            }
        }
        "add" => {
            let id = args.get(1).ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic gateway add <id> --kind <telegram|discord|slack|matrix|webhook> --target <target> [--secret-env <ENV>]")
            })?;
            let mut kind: Option<ChannelKind> = None;
            let mut target = String::new();
            let mut secret_env = None;
            let mut i = 2usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--kind" => {
                        i += 1;
                        kind = Some(ChannelKind::parse_str(
                            args.get(i).map(String::as_str).unwrap_or(""),
                        )?);
                    }
                    "--target" => {
                        i += 1;
                        target = args.get(i).cloned().unwrap_or_default();
                    }
                    "--secret-env" => {
                        i += 1;
                        secret_env = args.get(i).cloned();
                    }
                    other => bail!("Неизвестный аргумент `kaic gateway add`: {other}"),
                }
                i += 1;
            }
            let kind = kind.context("Укажите `--kind <telegram|discord|slack|matrix|webhook>`")?;
            let mut gw = GatewayConfig::load(&cfg_path)?;
            gw.add_channel(ChannelConfig {
                id: id.clone(),
                kind,
                target,
                secret_env,
                profile: Some(profile_name),
                enabled: true,
                allow_from: vec![],
            })?;
            gw.save(&cfg_path)?;
            println!(
                "Канал `{id}` ({}) сохранён в {}",
                kind.id(),
                cfg_path.display()
            );
        }
        "remove" | "rm" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic gateway remove <id>"))?;
            let mut gw = GatewayConfig::load(&cfg_path)?;
            let ok = gw.remove_channel(id);
            gw.save(&cfg_path)?;
            println!("Удаление канала `{id}`: {ok}");
        }
        "test" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic gateway test <id> [text]"))?;
            let text = args
                .get(2)
                .map(String::as_str)
                .unwrap_or("KAIC Gateway test message");
            let gw = GatewayConfig::load(&cfg_path)?;
            let ch = gw
                .get(id)
                .ok_or_else(|| anyhow::anyhow!("Канал `{id}` не найден"))?;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let res = rt.block_on(send_channel_message(ch, &data_dir, text))?;
            println!("Доставлено: {res}");
        }
        "service-script" => {
            let mut init = InitSystem::Runit;
            let mut listen = "127.0.0.1:8787".to_string();
            let mut ws: Option<PathBuf> = None;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--init" => {
                        i += 1;
                        init = InitSystem::parse_str(
                            args.get(i).map(String::as_str).unwrap_or("runit"),
                        )?;
                    }
                    "--listen" => {
                        i += 1;
                        if let Some(v) = args.get(i) {
                            listen = v.clone();
                        }
                    }
                    "--workspace" | "-C" => {
                        i += 1;
                        ws = args.get(i).map(PathBuf::from);
                    }
                    other => bail!("Неизвестный аргумент `kaic gateway service-script`: {other}"),
                }
                i += 1;
            }
            let bin = find_in_path("kaic")
                .or_else(|| std::env::current_exe().ok())
                .unwrap_or_else(|| PathBuf::from("kaic"));
            let script =
                render_gateway_service_script(init, &bin, &profile_name, &resolve_ws(ws)?, &listen);
            print!("{script}");
        }
        "run" => {
            let mut listen = "127.0.0.1:8787".to_string();
            let mut ws: Option<PathBuf> = None;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--listen" => {
                        i += 1;
                        if let Some(v) = args.get(i) {
                            listen = v.clone();
                        }
                    }
                    "--workspace" | "-C" => {
                        i += 1;
                        ws = args.get(i).map(PathBuf::from);
                    }
                    other => bail!("Неизвестный аргумент `kaic gateway run`: {other}"),
                }
                i += 1;
            }
            let workspace = resolve_ws(ws)?;
            let token = std::env::var("KAIC_GATEWAY_TOKEN")
                .or_else(|_| {
                    kaic_harness::agent::cloud_providers::read_dotenv(&data_dir)
                        .get("KAIC_GATEWAY_TOKEN")
                        .cloned()
                        .ok_or(std::env::VarError::NotPresent)
                })
                .unwrap_or_default();
            let cron_dir = data_dir.join("cron");
            let cron_data_dir = data_dir.clone();
            let auto_dir = data_dir.join("automations");
            let auto_data_dir = data_dir.clone();
            let exe_for_auto = std::env::current_exe()?;
            let prof_for_auto = profile_name.clone();
            std::thread::spawn(move || {
                let store = CronStore::open(&cron_dir);
                let auto_store = kaic_harness::agent::AutomationStore::open(&auto_dir);
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok();
                loop {
                    let now = storage::epoch_now().unwrap_or_default();
                    if let Ok(due) = store.due_jobs(now) {
                        for job in due {
                            let _ = execute_cron_job_record(&store, &cron_data_dir, &job);
                        }
                    }
                    if let Some(ref rt) = rt
                        && let Ok(due_auto) = auto_store.due_tasks(now)
                    {
                        for task in due_auto {
                            let exe_c = exe_for_auto.clone();
                            let prof_c = prof_for_auto.clone();
                            let task_allow_web = task.allow_web;
                            let scfg = kaic_harness::agent::WebSearchConfig {
                                allow_external: task.allow_web,
                                data_dir: Some(auto_data_dir.clone()),
                                ..Default::default()
                            };
                            let _ = rt.block_on(kaic_harness::agent::execute_automation_task(
                                &auto_store,
                                &auto_data_dir,
                                &task,
                                &scfg,
                                false,
                                &kaic_harness::network::Cancel::default(),
                                move |prompt, ws, _local_first, read_only| {
                                    let exe_inner = exe_c.clone();
                                    let prof_inner = prof_c.clone();
                                    Box::pin(async move {
                                        let mut cmd = std::process::Command::new(exe_inner);
                                        cmd.args(["--profile", &prof_inner, "run", "-C"]).arg(&ws);
                                        if task_allow_web {
                                            cmd.arg("--allow-web");
                                        }
                                        if read_only {
                                            cmd.args([
                                                "--policy",
                                                "read_only",
                                                "--exec-policy",
                                                "safe_inspect_only",
                                            ]);
                                        }
                                        cmd.arg(&prompt);
                                        let out = cmd.output()?;
                                        if !out.status.success() {
                                            bail!(
                                                "kaic run err: {}",
                                                String::from_utf8_lossy(&out.stderr)
                                            );
                                        }
                                        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
                                    })
                                },
                            ));
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_secs(30));
                }
            });
            let exe = std::env::current_exe()?;
            let exe_trig = exe.clone();
            let auto_dir_trig = data_dir.join("automations");
            let data_dir_trig = data_dir.clone();
            let prof = profile_name.clone();
            let prof_trig = profile_name.clone();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(kaic_harness::agent::run_gateway_http_server_with_triggers(
                &listen,
                &token,
                move |msg| {
                    let out = std::process::Command::new(&exe)
                        .args(["--profile", &prof, "run", "-C"])
                        .arg(&workspace)
                        .args([
                            "--policy",
                            "read_only",
                            "--exec-policy",
                            "safe_inspect_only",
                        ])
                        .arg(&msg)
                        .output()
                        .context("Не удалось выполнить задачу через kaic run")?;
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let body = if !stdout.trim().is_empty() {
                        stdout.trim()
                    } else {
                        stderr.trim()
                    };
                    if !out.status.success() {
                        bail!(
                            "kaic run завершился с кодом {:?}: {body}",
                            out.status.code()
                        );
                    }
                    Ok(body.chars().take(4000).collect())
                },
                move |task_id, payload| {
                    let store = kaic_harness::agent::AutomationStore::open(&auto_dir_trig);
                    let task = store
                        .get(&task_id)?
                        .ok_or_else(|| anyhow::anyhow!("Автоматизация `{task_id}` не найдена"))?;
                    let exe_c = exe_trig.clone();
                    let prof_c = prof_trig.clone();
                    let task_allow_web = task.allow_web;
                    let rt_inner = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    let scfg = kaic_harness::agent::WebSearchConfig {
                        allow_external: task.allow_web,
                        data_dir: Some(data_dir_trig.clone()),
                        ..Default::default()
                    };
                    let rec = rt_inner.block_on(
                        kaic_harness::agent::execute_automation_task_with_payload(
                            &store,
                            &data_dir_trig,
                            &task,
                            &scfg,
                            Some(payload.as_str()),
                            false,
                            &kaic_harness::network::Cancel::default(),
                            move |prompt, ws, _local_first, read_only| {
                                let exe_inner = exe_c.clone();
                                let prof_inner = prof_c.clone();
                                Box::pin(async move {
                                    let mut cmd = std::process::Command::new(exe_inner);
                                    cmd.args(["--profile", &prof_inner, "run", "-C"]).arg(&ws);
                                    if task_allow_web {
                                        cmd.arg("--allow-web");
                                    }
                                    if read_only {
                                        cmd.args([
                                            "--policy",
                                            "read_only",
                                            "--exec-policy",
                                            "safe_inspect_only",
                                        ]);
                                    }
                                    cmd.arg(&prompt);
                                    let out = cmd.output()?;
                                    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
                                })
                            },
                        ),
                    )?;
                    Ok(rec.summary)
                },
            ))?;
        }
        other => bail!(
            "Неизвестная подкоманда `kaic gateway {other}` (status|add|remove|test|service-script|run)"
        ),
    }
    Ok(())
}

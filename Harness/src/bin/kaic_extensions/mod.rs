//! CLI-подкоманды Stage 10: `search`, `research`, `auto`, `connector`, `plugin`.
//!
//! Все операции работают в чистом Rust поверх существующего runtime KAIC,
//! поддерживают `--json`, сохраняют границы безопасности и не хранят секреты вне `.env`.

use super::kaic_hermes;
use anyhow::{Context, Result, bail};
use kaic_harness::{
    agent::{
        AutomationStore, AutomationTrigger, BUILTIN_AUTOMATION_TEMPLATES,
        BUILTIN_CONNECTOR_TEMPLATES, BUILTIN_PLUGIN_PACKS, ConnectorConfig, ConnectorKind,
        ConnectorRegistry, CronDelivery, SearchFocus, SearchProviderKind, SearchTimeRange,
        WebSearchConfig, WebSearchRequest, audit_plugin_dir, create_prompt_automation,
        dynamic_desktop::{self, run_desktop_doctor},
        execute_automation_task, install_builtin_plugin, install_plugin_from_dir,
        instantiate_template, invoke_connector, list_effective_plugins, probe_search_providers,
        remove_plugin, run_deep_research, run_web_search, scaffold_plugin, set_plugin_enabled,
        test_connector, vision,
    },
    network::Cancel,
    storage,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn resolve_ws(custom: Option<PathBuf>) -> Result<PathBuf> {
    match custom {
        Some(p) => Ok(std::path::absolute(p)?),
        None => Ok(std::env::current_dir()?),
    }
}

pub(super) fn run_search(
    args: &[String],
    profile_override: Option<&str>,
    default_deep: bool,
) -> Result<()> {
    let (_base, data_dir) = kaic_hermes::resolve_base_and_profile_dir(profile_override)?;
    let as_json = args.iter().any(|a| a == "--json");

    if args.first().map(String::as_str) == Some("providers") {
        let items = probe_search_providers(Some(&data_dir));
        if as_json {
            println!("{}", serde_json::to_string_pretty(&items)?);
        } else {
            println!("Поисковые движки KAIC:");
            for p in items {
                let st = if p.configured { "ready" } else { "needs key" };
                let env = p.env_var.as_deref().unwrap_or("zero-key");
                println!("  • {:<12} [{st:<9}] ({env}) — {}", p.id, p.label);
            }
        }
        return Ok(());
    }

    let mut query_parts = Vec::new();
    let mut focus = SearchFocus::General;
    let mut time_range = SearchTimeRange::Any;
    let mut provider = SearchProviderKind::Auto;
    let mut include_domains = Vec::new();
    let mut exclude_domains = Vec::new();
    let mut max_results = if default_deep { 10 } else { 8 };
    let mut fetch_top_n = if default_deep { 3 } else { 0 };
    let mut deep = default_deep;
    let mut save_path: Option<PathBuf> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {}
            "--deep" => deep = true,
            "--focus" => {
                i += 1;
                focus = SearchFocus::parse_str(args.get(i).map(String::as_str).unwrap_or(""))?;
            }
            "--time" | "--recency" => {
                i += 1;
                time_range =
                    SearchTimeRange::parse_str(args.get(i).map(String::as_str).unwrap_or(""))?;
            }
            "--provider" | "-p" => {
                i += 1;
                provider =
                    SearchProviderKind::parse_str(args.get(i).map(String::as_str).unwrap_or(""))?;
            }
            "--site" | "--include-domain" => {
                i += 1;
                if let Some(d) = args.get(i) {
                    include_domains.push(d.clone());
                }
            }
            "--exclude" | "--exclude-domain" => {
                i += 1;
                if let Some(d) = args.get(i) {
                    exclude_domains.push(d.clone());
                }
            }
            "--max" | "--max-results" | "-n" => {
                i += 1;
                max_results = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(max_results);
            }
            "--fetch" => {
                i += 1;
                fetch_top_n = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(fetch_top_n);
            }
            "--save" => {
                i += 1;
                save_path = args.get(i).map(PathBuf::from);
            }
            flag if flag.starts_with('-') => {
                bail!("Неизвестный флаг поиска: {flag}");
            }
            word => query_parts.push(word.to_string()),
        }
        i += 1;
    }

    let query = query_parts.join(" ");
    if query.trim().is_empty() {
        bail!(
            "Использование: kaic {} <запрос> [--focus general|code|academic|news|docs] [--time day|week|month|year] [--provider auto|duckduckgo|searxng|tavily|brave|exa|perplexity|wikipedia|arxiv] [--site domain] [--deep] [--fetch N] [--save file.md] [--json]",
            if default_deep { "research" } else { "search" }
        );
    }

    let req = WebSearchRequest {
        query,
        focus,
        time_range,
        provider,
        include_domains,
        exclude_domains,
        max_results,
        fetch_top_n,
        deep,
    };
    let cfg = WebSearchConfig {
        allow_external: true,
        data_dir: Some(data_dir),
        ..Default::default()
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let res = if deep {
        rt.block_on(run_deep_research(&req, &cfg, &Cancel::default()))?
    } else {
        rt.block_on(run_web_search(&req, &cfg, &Cancel::default()))?
    };

    if let Some(ref p) = save_path {
        std::fs::write(p, res.markdown_report.as_bytes())
            .with_context(|| format!("Не удалось сохранить отчёт в {}", p.display()))?;
    }

    if as_json {
        println!("{}", serde_json::to_string_pretty(&res)?);
    } else {
        println!("{}", res.markdown_report);
    }
    Ok(())
}

pub(super) fn run_auto(args: &[String], profile_override: Option<&str>) -> Result<()> {
    let (_base, data_dir) = kaic_hermes::resolve_base_and_profile_dir(profile_override)?;
    let store = AutomationStore::open(&data_dir.join("automations"));
    let as_json = args.iter().any(|a| a == "--json");
    let sub = args.first().map(String::as_str).unwrap_or("list");

    match sub {
        "templates" => {
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(BUILTIN_AUTOMATION_TEMPLATES)?
                );
            } else {
                println!("Шаблоны автоматизаций (Perplexity-style):");
                for t in BUILTIN_AUTOMATION_TEMPLATES {
                    println!(
                        "  • {:<18} [{}] — {}",
                        t.id, t.default_schedule, t.description
                    );
                }
            }
        }
        "list" | "ls" => {
            let tasks = store.list()?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&tasks)?);
            } else if tasks.is_empty() {
                println!("Автоматизаций нет. Шаблоны: `kaic auto templates`.");
            } else {
                for t in tasks {
                    let st = if t.enabled { "active" } else { "paused" };
                    println!(
                        "{:<22} [{st:<6}] runs={} last={}",
                        t.id,
                        t.run_count,
                        t.last_status.as_deref().unwrap_or("-")
                    );
                }
            }
        }
        "from-template" | "create" => {
            let mut template_id = String::new();
            let mut id = String::new();
            let mut target = String::new();
            let mut custom_prompt: Option<String> = None;
            let mut schedule: Option<String> = None;
            let mut watch_paths: Vec<String> = Vec::new();
            let mut as_webhook = false;
            let mut allow_web = false;
            let mut on_change = false;
            let mut read_only = true;
            let mut workspace: Option<PathBuf> = None;
            let mut delivery = CronDelivery::None;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--json" => {}
                    "--template" | "-t" => {
                        i += 1;
                        template_id = args.get(i).cloned().unwrap_or_default();
                    }
                    "--id" => {
                        i += 1;
                        id = args.get(i).cloned().unwrap_or_default();
                    }
                    "--target" | "--query" | "-q" => {
                        i += 1;
                        target = args.get(i).cloned().unwrap_or_default();
                    }
                    "--prompt" | "-p" => {
                        i += 1;
                        custom_prompt = args.get(i).cloned();
                    }
                    "--schedule" | "-s" => {
                        i += 1;
                        schedule = args.get(i).cloned();
                    }
                    "--watch" => {
                        i += 1;
                        if let Some(p) = args.get(i) {
                            watch_paths.push(p.clone());
                        }
                    }
                    "--webhook" => as_webhook = true,
                    "--allow-web" => allow_web = true,
                    "--on-change" => on_change = true,
                    "--write" => read_only = false,
                    "--workspace" | "-C" => {
                        i += 1;
                        workspace = args.get(i).map(PathBuf::from);
                    }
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
                    other if template_id.is_empty() && custom_prompt.is_none() => {
                        template_id = other.to_string();
                    }
                    other => bail!("Неизвестный аргумент `kaic auto {sub}`: {other}"),
                }
                i += 1;
            }
            if id.is_empty() {
                id = format!("auto-{}", &uuid::Uuid::new_v4().to_string()[..8]);
            }
            let ws = resolve_ws(workspace)?;
            let task = if let Some(prompt_text) = custom_prompt {
                let trigger = if !watch_paths.is_empty() {
                    AutomationTrigger::FileWatch {
                        paths: watch_paths,
                        poll_secs: 60,
                    }
                } else if as_webhook {
                    AutomationTrigger::Webhook {
                        path: format!("/v1/automations/{id}/trigger"),
                    }
                } else if let Some(expr) = schedule.filter(|s| !s.trim().is_empty()) {
                    AutomationTrigger::Schedule { expr }
                } else {
                    AutomationTrigger::Manual
                };
                create_prompt_automation(
                    &id,
                    &prompt_text,
                    trigger,
                    ws,
                    allow_web,
                    on_change,
                    read_only,
                    delivery,
                )?
            } else {
                if template_id.is_empty() {
                    template_id = "repo-guardian".into();
                }
                instantiate_template(
                    &template_id,
                    &id,
                    &target,
                    schedule.as_deref(),
                    ws,
                    delivery,
                )?
            };
            let created = store.create(task)?;
            println!("{}", serde_json::to_string_pretty(&created)?);
        }
        "pause" | "resume" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic auto {sub} <id>"))?;
            let ok = store.set_enabled(id, sub == "resume")?;
            println!("Автоматизация `{id}` -> {sub}: {ok}");
        }
        "remove" | "rm" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic auto remove <id>"))?;
            let ok = store.remove(id)?;
            println!("Удаление `{id}`: {ok}");
        }
        "history" => {
            let filter = args.get(1).map(String::as_str).filter(|s| *s != "--json");
            let hist = store.history(filter, 30)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&hist)?);
            } else if hist.is_empty() {
                println!("История автоматизаций пуста.");
            } else {
                for r in hist {
                    println!(
                        "{} [{:?}] {} — {}",
                        r.task_id, r.outcome, r.finished_at, r.summary
                    );
                }
            }
        }
        "run" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic auto run <id> [--dry-run]"))?;
            let dry_run = args.iter().any(|a| a == "--dry-run");
            let task = store
                .get(id)?
                .ok_or_else(|| anyhow::anyhow!("Автоматизация `{id}` не найдена"))?;
            let rec = run_one_automation(&store, &data_dir, &task, dry_run, profile_override)?;
            println!("{}", serde_json::to_string_pretty(&rec)?);
        }
        "tick" => {
            let dry_run = args.iter().any(|a| a == "--dry-run");
            let now = storage::epoch_now().unwrap_or_default();
            let due = store.due_tasks(now)?;
            let mut results = Vec::new();
            for task in due {
                results.push(run_one_automation(
                    &store,
                    &data_dir,
                    &task,
                    dry_run,
                    profile_override,
                )?);
            }
            println!("{}", serde_json::to_string_pretty(&results)?);
        }
        other => bail!(
            "Неизвестная подкоманда `kaic auto {other}` (list|templates|from-template|run|tick|pause|resume|remove|history)"
        ),
    }
    Ok(())
}

fn run_one_automation(
    store: &AutomationStore,
    data_dir: &Path,
    task: &kaic_harness::agent::AutomationTask,
    dry_run: bool,
    profile_override: Option<&str>,
) -> Result<kaic_harness::agent::AutomationRunRecord> {
    let exe = std::env::current_exe()?;
    let prof = profile_override.map(String::from);
    let task_allow_web = task.allow_web;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let scfg = WebSearchConfig {
        allow_external: task.allow_web,
        data_dir: Some(data_dir.to_path_buf()),
        ..Default::default()
    };
    rt.block_on(execute_automation_task(
        store,
        data_dir,
        task,
        &scfg,
        dry_run,
        &Cancel::default(),
        move |prompt, ws, _local_first, read_only| {
            let exe_c = exe.clone();
            let prof_c = prof.clone();
            Box::pin(async move {
                let mut cmd = std::process::Command::new(exe_c);
                if let Some(p) = prof_c.as_deref() {
                    cmd.args(["--profile", p]);
                }
                cmd.args(["run", "-C"]).arg(&ws);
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
                    bail!("kaic run err: {}", String::from_utf8_lossy(&out.stderr));
                }
                Ok(String::from_utf8_lossy(&out.stdout).into_owned())
            })
        },
    ))
}

pub(super) fn run_connector(args: &[String], profile_override: Option<&str>) -> Result<()> {
    let (_base, data_dir) = kaic_hermes::resolve_base_and_profile_dir(profile_override)?;
    let cfg_path = data_dir.join("connectors.json");
    let ws = std::env::current_dir().ok();
    let as_json = args.iter().any(|a| a == "--json");
    let sub = args.first().map(String::as_str).unwrap_or("list");

    match sub {
        "catalog" | "templates" => {
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(BUILTIN_CONNECTOR_TEMPLATES)?
                );
            } else {
                println!("Каталог встроенных коннекторов KAIC:");
                for t in BUILTIN_CONNECTOR_TEMPLATES {
                    let env = t.default_secret_env.unwrap_or("zero-key");
                    println!("  • {:<12} ({env:<18}) — {}", t.id, t.description);
                }
            }
        }
        "list" | "ls" => {
            let reg = ConnectorRegistry::load_effective(&data_dir, ws.as_deref());
            if as_json {
                println!("{}", serde_json::to_string_pretty(&reg.connectors)?);
            } else if reg.connectors.is_empty() {
                println!("Коннекторы не настроены. Каталог: `kaic connector catalog`.");
            } else {
                for c in reg.connectors {
                    let st = if c.enabled { "on" } else { "off" };
                    println!(
                        "{:<18} [{st:<3}] {:<12} target={}",
                        c.id,
                        c.kind.id(),
                        c.target.as_deref().unwrap_or("-")
                    );
                }
            }
        }
        "add" => {
            let id = args.get(1).ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic connector add <id> --kind <kind> [--target <t>] [--base-url <u>] [--secret-env <ENV>] [--allow-local]")
            })?;
            let mut kind: Option<ConnectorKind> = None;
            let mut target = None;
            let mut base_url = None;
            let mut secret_env = None;
            let mut allow_local = false;
            let mut i = 2usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--kind" => {
                        i += 1;
                        kind = Some(ConnectorKind::parse_str(
                            args.get(i).map(String::as_str).unwrap_or(""),
                        )?);
                    }
                    "--target" => {
                        i += 1;
                        target = args.get(i).cloned();
                    }
                    "--base-url" => {
                        i += 1;
                        base_url = args.get(i).cloned();
                    }
                    "--secret-env" => {
                        i += 1;
                        secret_env = args.get(i).cloned();
                    }
                    "--allow-local" => allow_local = true,
                    other => bail!("Неизвестный аргумент `kaic connector add`: {other}"),
                }
                i += 1;
            }
            let kind = kind.context("Укажите `--kind <github|gitlab|rss|notion|linear|slack|telegram|jira|custom_http>`")?;
            let mut reg = ConnectorRegistry::load(&cfg_path)?;
            reg.add(ConnectorConfig {
                id: id.clone(),
                kind,
                base_url,
                target,
                secret_env,
                extra_header_env: None,
                enabled: true,
                allow_local_network: allow_local,
                timeout_secs: 15,
            })?;
            reg.save(&cfg_path)?;
            println!(
                "Коннектор `{id}` ({}) сохранён в {}",
                kind.id(),
                cfg_path.display()
            );
        }
        "enable" | "disable" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic connector {sub} <id>"))?;
            let mut reg = ConnectorRegistry::load(&cfg_path)?;
            let ok = reg.set_enabled(id, sub == "enable");
            reg.save(&cfg_path)?;
            println!("Коннектор `{id}` -> {sub}: {ok}");
        }
        "remove" | "rm" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic connector remove <id>"))?;
            let mut reg = ConnectorRegistry::load(&cfg_path)?;
            let ok = reg.remove(id);
            reg.save(&cfg_path)?;
            println!("Удаление коннектора `{id}`: {ok}");
        }
        "test" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic connector test <id>"))?;
            let reg = ConnectorRegistry::load_effective(&data_dir, ws.as_deref());
            let cfg = reg
                .get(id)
                .ok_or_else(|| anyhow::anyhow!("Коннектор `{id}` не найден"))?;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let res = rt.block_on(test_connector(cfg, Some(&data_dir), &Cancel::default()))?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!("{}", res.formatted_output);
            }
        }
        "call" => {
            let id = args.get(1).ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic connector call <id> <action> [params_json]")
            })?;
            let action = args.get(2).ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic connector call <id> <action> [params_json]")
            })?;
            let params: Value = match args.get(3).filter(|s| *s != "--json") {
                Some(raw) => serde_json::from_str(raw).context("Некорректный JSON параметров")?,
                None => json!({}),
            };
            let reg = ConnectorRegistry::load_effective(&data_dir, ws.as_deref());
            let cfg = reg
                .get(id)
                .ok_or_else(|| anyhow::anyhow!("Коннектор `{id}` не найден"))?;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let res = rt.block_on(invoke_connector(
                cfg,
                Some(&data_dir),
                action,
                &params,
                &Cancel::default(),
            ))?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!("{}", res.formatted_output);
            }
        }
        other => bail!(
            "Неизвестная подкоманда `kaic connector {other}` (catalog|list|add|enable|disable|remove|test|call)"
        ),
    }
    Ok(())
}

pub(super) fn run_plugin(args: &[String], profile_override: Option<&str>) -> Result<()> {
    let (_base, data_dir) = kaic_hermes::resolve_base_and_profile_dir(profile_override)?;
    let ws = resolve_ws(None)?;
    let as_json = args.iter().any(|a| a == "--json");
    let sub = args.first().map(String::as_str).unwrap_or("list");

    match sub {
        "marketplace" | "catalog" => {
            if as_json {
                println!("{}", serde_json::to_string_pretty(BUILTIN_PLUGIN_PACKS)?);
            } else {
                println!("Встроенный маркетплейс плагинов KAIC:");
                for p in BUILTIN_PLUGIN_PACKS {
                    println!("  • {:<22} v{} — {}", p.id, p.version, p.description);
                }
            }
        }
        "list" | "ls" => {
            let items = list_effective_plugins(&ws, Some(&data_dir));
            if as_json {
                let out: Vec<Value> = items
                    .into_iter()
                    .map(|(rec, m)| {
                        json!({
                            "id": rec.id,
                            "name": rec.name,
                            "version": rec.version,
                            "enabled": rec.enabled,
                            "source": rec.source,
                            "sha256": rec.manifest_sha256,
                            "skills": m.skills.len(),
                            "connectors": m.connectors.len(),
                            "mcp_servers": m.mcp_servers.len(),
                            "slash_commands": m.slash_commands.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else if items.is_empty() {
                println!("Плагины не установлены. Доступные: `kaic plugin marketplace`.");
            } else {
                for (rec, m) in items {
                    let st = if rec.enabled { "on" } else { "off" };
                    let cmds: Vec<String> = m
                        .slash_commands
                        .iter()
                        .map(|c| format!("/{}", c.name))
                        .collect();
                    println!(
                        "{:<22} [{st:<3}] v{:<6} ({}) {}",
                        rec.id,
                        rec.version,
                        rec.source,
                        cmds.join(" ")
                    );
                }
            }
        }
        "inspect" => {
            let target = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic plugin inspect <dir>"))?;
            let report = audit_plugin_dir(Path::new(target))?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        "install" => {
            let target = args.get(1).ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic plugin install <builtin_id|dir_path>")
            })?;
            let target_path = Path::new(target);
            if BUILTIN_PLUGIN_PACKS.iter().any(|p| p.id == target) {
                let rec = install_builtin_plugin(&data_dir, target, true)?;
                println!("{}", serde_json::to_string_pretty(&rec)?);
            } else if target_path.is_dir() {
                let (rec, audit) = install_plugin_from_dir(&data_dir, target_path, true)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "plugin": rec, "audit": audit }))?
                );
            } else {
                bail!("Плагин `{target}` не найден ни среди встроенных, ни как каталог");
            }
        }
        "create" | "new" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic plugin create <id> [dir]"))?;
            let dir = args
                .get(2)
                .map(PathBuf::from)
                .unwrap_or_else(|| ws.join(".kaic").join("plugins").join(id));
            let path = scaffold_plugin(&dir, id)?;
            println!("Создан шаблон плагина `{id}`: {}", path.display());
        }
        "enable" | "disable" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic plugin {sub} <id>"))?;
            let ok = set_plugin_enabled(&data_dir, id, sub == "enable")?;
            println!("Плагин `{id}` -> {sub}: {ok}");
        }
        "remove" | "rm" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic plugin remove <id>"))?;
            let ok = remove_plugin(&data_dir, id)?;
            println!("Удаление плагина `{id}`: {ok}");
        }
        other => bail!(
            "Неизвестная подкоманда `kaic plugin {other}` (marketplace|list|inspect|install|create|enable|disable|remove)"
        ),
    }
    Ok(())
}

pub(super) fn run_dynamic(args: &[String], profile_override: Option<&str>) -> Result<()> {
    let (_base, data_dir) = kaic_hermes::resolve_base_and_profile_dir(profile_override)?;
    let as_json = args.iter().any(|a| a == "--json");
    let sub = args
        .first()
        .map(String::as_str)
        .filter(|s| !s.starts_with('-'))
        .unwrap_or("doctor");
    match sub {
        "doctor" | "status" => {
            let report = run_desktop_doctor();
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "KAIC Dynamic Mode 2.0 Doctor ({} / {})",
                    report.os, report.compositor
                );
                println!(
                    "  • Экран: {}x{} (wayland={}, x11={}, окон={})",
                    report.screen_w,
                    report.screen_h,
                    report.wayland,
                    report.x11,
                    report.open_windows
                );
                println!(
                    "  • /dev/uinput: {} · grim: {} ({}) · clipboard: {}",
                    if report.uinput_writable {
                        "ready"
                    } else {
                        "no write"
                    },
                    if report.grim_available {
                        "ready"
                    } else {
                        "missing"
                    },
                    report
                        .grim_capture_ms
                        .map(|ms| format!("{ms} ms"))
                        .unwrap_or_else(|| "n/a".into()),
                    report.clipboard_backend.as_deref().unwrap_or("missing")
                );
                println!(
                    "  • AT-SPI2 UI targets: {} · physical takeover: {}",
                    if report.atspi_available {
                        "ready"
                    } else {
                        "unavailable"
                    },
                    report.physical_takeover_monitor
                );
                for hint in &report.setup_hints {
                    println!("  ! {hint}");
                }
                println!(
                    "  → Готовность: {}",
                    if report.ready_for_dynamic_control {
                        "OK"
                    } else {
                        "не готов"
                    }
                );
            }
        }
        "observe" | "screenshot" => {
            let mut region: Option<[u32; 4]> = None;
            let mut out_path: Option<PathBuf> = None;
            let mut draw_grid = true;
            let mut include_targets = true;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--json" => {}
                    "--no-grid" => draw_grid = false,
                    "--no-targets" => include_targets = false,
                    "--region" => {
                        i += 1;
                        let raw = args
                            .get(i)
                            .ok_or_else(|| anyhow::anyhow!("После --region ожидается x,y,w,h"))?;
                        let nums: Vec<u32> = raw
                            .split(',')
                            .filter_map(|p| p.trim().parse().ok())
                            .collect();
                        if nums.len() != 4 || nums[2] == 0 || nums[3] == 0 {
                            bail!("Некорректный --region `{raw}` (ожидается x,y,w,h)");
                        }
                        region = Some([nums[0], nums[1], nums[2], nums[3]]);
                    }
                    "--out" => {
                        i += 1;
                        out_path = args.get(i).map(PathBuf::from);
                    }
                    flag if flag.starts_with('-') => bail!("Неизвестный флаг: {flag}"),
                    _ => {}
                }
                i += 1;
            }
            let cap = vision::capture_desktop_observation(
                region,
                draw_grid,
                include_targets,
                None,
                None,
                &Cancel::default(),
            )?;
            let final_path = if let Some(dest) = out_path {
                std::fs::copy(&cap.path, &dest).with_context(|| {
                    format!("Не удалось скопировать скриншот в {}", dest.display())
                })?;
                let _ = std::fs::remove_file(&cap.path);
                dest
            } else {
                cap.path
            };
            let windows = dynamic_desktop::query_compositor_windows_structured();
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "image_path": final_path,
                        "screen_w": cap.screen_w,
                        "screen_h": cap.screen_h,
                        "capture_w": cap.capture_w,
                        "capture_h": cap.capture_h,
                        "capture_ms": cap.capture_ms,
                        "grid_step": cap.grid_step,
                        "windows": windows,
                        "ui_targets": cap.ui_targets,
                    }))?
                );
            } else {
                println!(
                    "Снимок: {} ({}x{}, {} мс, окон: {}, UI-элементов: {})",
                    final_path.display(),
                    cap.capture_w,
                    cap.capture_h,
                    cap.capture_ms,
                    windows.len(),
                    cap.ui_targets.len()
                );
                for w in &windows {
                    let f = if w.is_focused { " [FOCUSED]" } else { "" };
                    println!("  Win {}{}: {} — {}", w.id, f, w.app_id, w.title);
                }
                for t in cap.ui_targets.iter().take(25) {
                    let (cx, cy) = t.center();
                    println!(
                        "  [{}] {} «{}» ({}) center=({cx},{cy})",
                        t.id, t.role, t.name, t.app
                    );
                }
            }
        }
        "workflows" | "workflow" => {
            let items = dynamic_desktop::list_workflows(&data_dir);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else if items.is_empty() {
                println!("Сохранённых сценариев рабочего стола нет.");
            } else {
                for wf in items {
                    println!("  • {:<20} — {} ({} шагов)", wf.id, wf.name, wf.steps.len());
                }
            }
        }
        "workflow-remove" | "workflow-rm" => {
            let id = args.get(1).ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic dynamic workflow-remove <id>")
            })?;
            dynamic_desktop::remove_workflow(&data_dir, id)?;
            println!("Сценарий `{id}` удалён.");
        }
        "bench" | "benchmark" => {
            let mut mode = "simulated".to_string();
            let mut i = 1;
            while i < args.len() {
                if args[i] == "--mode" {
                    i += 1;
                    if let Some(m) = args.get(i) {
                        mode = m.trim().to_ascii_lowercase();
                    }
                }
                i += 1;
            }
            if mode != "simulated" {
                bail!(
                    "Режим `kaic dynamic bench --mode {mode}` выполняется тестом `cargo test --manifest-path Harness/Cargo.toml --locked --test live_desktop_e2e -- --ignored --nocapture` (изолированный Niri workspace)."
                );
            }
            let report = kaic_harness::agent::desktop_bench::run_simulated_desktop_bench();
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "KAIC DesktopBench (simulated): success={:.0}%, accuracy={:.0}%, recovery={:.0}%, time={}ms, rss={:.1}MiB",
                    report.task_success_rate * 100.0,
                    report.action_accuracy * 100.0,
                    report.recovery_success_rate * 100.0,
                    report.total_completion_ms,
                    report.resources.rss_mib,
                );
                for t in &report.tasks {
                    println!(
                        "  {} {} — {} ({}ms)",
                        if t.passed { "✓" } else { "✗" },
                        t.id,
                        t.title,
                        t.completion_ms
                    );
                }
            }
        }
        other => bail!(
            "Неизвестная подкоманда `kaic dynamic {other}` (doctor|observe|workflows|workflow-remove|bench)"
        ),
    }
    Ok(())
}

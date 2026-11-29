//! `kaic` — самостоятельный бинарник нативного агентного харнеса KAIC (Kirpich AI Core).
//!
//! В отличие от `kaic-studio` (графической студии для тестирования и сравнения моделей поверх KAIC),
//! `kaic` — это непосредственно сам агентный харнес для работы в терминале и автоматизации.

use kaic_studio::{
    agent::{
        AgentLimits, AgentPolicy, AgentRunResult, AgentStreamEvent, AnthropicApiBackend,
        ApprovalGate, CliModelBackend, ExecPolicy, ManagedServerBackend, OllamaBackend,
        OpenAiCompatBackend, ProviderKind, ReasoningEffort, WorkspaceGuard,
        normalize_cli_model_arg, probe_providers, resolve_api_key_for_endpoint,
        run_agent_with_policies,
    },
    llama::{ComputeDevice, ManagedServer},
    network::Cancel,
    storage,
    tui::{
        TuiConfig,
        logo::LogoMode,
        term::{ColorMode, TuiTheme},
    },
};
use serde_json::json;
use std::{path::PathBuf, time::Instant};

fn main() {
    if let Err(e) = run() {
        eprintln!("KAIC: {e:#}");
        std::process::exit(1);
    }
}

enum KaicAction {
    Help,
    Version,
    Providers { json: bool },
    Models { json: bool },
    Tui(TuiArgs),
    Run(RunArgs),
}

struct TuiArgs {
    workspace: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    provider: ProviderKind,
    model: String,
    endpoint: String,
    device: Option<ComputeDevice>,
    policy: AgentPolicy,
    exec_policy: ExecPolicy,
    allow_external: bool,
    dynamic_interaction: bool,
    resume_session: Option<String>,
    no_color: bool,
    theme: Option<TuiTheme>,
    logo: Option<LogoMode>,
    explicit_model_cli: bool,
}

impl Default for TuiArgs {
    fn default() -> Self {
        Self {
            workspace: None,
            data_dir: None,
            provider: ProviderKind::LocalLlama,
            model: "gemma26".into(),
            endpoint: String::new(),
            device: None,
            policy: AgentPolicy::WorkspaceWrite,
            exec_policy: ExecPolicy::ConfirmUserCode,
            allow_external: false,
            dynamic_interaction: false,
            resume_session: None,
            no_color: false,
            theme: None,
            logo: None,
            explicit_model_cli: false,
        }
    }
}

struct RunArgs {
    workspace: PathBuf,
    model: String,
    policy: AgentPolicy,
    exec_policy: ExecPolicy,
    provider: ProviderKind,
    endpoint: String,
    device: ComputeDevice,
    allow_external: bool,
    dynamic_interaction: bool,
    task: String,
    ndjson: bool,
}

fn parse_cli(args: &[String]) -> anyhow::Result<KaicAction> {
    if args.is_empty() {
        return Ok(KaicAction::Tui(TuiArgs::default()));
    }
    match args[0].as_str() {
        "--help" | "-h" | "help" => return Ok(KaicAction::Help),
        "--version" | "-V" | "version" => return Ok(KaicAction::Version),
        "providers" => {
            let as_json = args.get(1).map(String::as_str) == Some("--json");
            return Ok(KaicAction::Providers { json: as_json });
        }
        "models" => {
            let as_json = args.get(1).map(String::as_str) == Some("--json");
            return Ok(KaicAction::Models { json: as_json });
        }
        "run" => return Ok(KaicAction::Run(parse_run_args(&args[1..])?)),
        "agent" if args.get(1).map(String::as_str) == Some("run") => {
            return Ok(KaicAction::Run(parse_run_args(&args[2..])?));
        }
        "tui" => return Ok(KaicAction::Tui(parse_tui_args(&args[1..])?)),
        _ => {}
    }
    Ok(KaicAction::Tui(parse_tui_args(args)?))
}

fn parse_tui_args(args: &[String]) -> anyhow::Result<TuiArgs> {
    let mut cfg = TuiArgs::default();
    let mut exec_explicit: Option<ExecPolicy> = None;
    let mut model_explicit = false;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                cfg.workspace =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Укажите путь после --workspace / -C")
                    })?));
            }
            "--data-dir" => {
                i += 1;
                cfg.data_dir =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Укажите каталог после --data-dir")
                    })?));
            }
            "--provider" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Укажите провайдер после --provider"))?;
                cfg.provider = ProviderKind::parse_str(raw)?;
                cfg.explicit_model_cli = true;
            }
            "--model" | "-m" => {
                i += 1;
                cfg.model = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Укажите модель после --model / -m"))?
                    .clone();
                cfg.explicit_model_cli = true;
                model_explicit = true;
            }
            "--endpoint" => {
                i += 1;
                cfg.endpoint = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Укажите URL после --endpoint"))?
                    .clone();
            }
            "--device" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Укажите auto|cpu|gpu после --device"))?;
                cfg.device = Some(
                    ComputeDevice::parse_str(raw)
                        .ok_or_else(|| anyhow::anyhow!("Неизвестное устройство: {raw}"))?,
                );
            }
            "--policy" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Укажите политику после --policy"))?;
                cfg.policy = AgentPolicy::parse_str(raw)?;
                cfg.explicit_model_cli = true;
            }
            "--exec-policy" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Укажите политику после --exec-policy"))?;
                exec_explicit = Some(ExecPolicy::parse_str(raw)?);
                cfg.explicit_model_cli = true;
            }
            "--yolo" | "--unrestricted" => {
                cfg.policy = AgentPolicy::FullAccess;
                exec_explicit = Some(ExecPolicy::Unrestricted);
                cfg.explicit_model_cli = true;
            }
            "--allow-external" => cfg.allow_external = true,
            "--no-external" => cfg.allow_external = false,
            "--dynamic-interaction" => cfg.dynamic_interaction = true,
            "--resume" | "-r" => {
                i += 1;
                cfg.resume_session = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Укажите ID сессии после --resume"))?
                        .clone(),
                );
            }
            "--theme" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Укажите имя темы после --theme"))?;
                cfg.theme = Some(
                    TuiTheme::parse_str(raw)
                        .ok_or_else(|| anyhow::anyhow!("Неизвестная тема: {raw}"))?,
                );
            }
            "--logo" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Укажите режим логотипа после --logo"))?;
                cfg.logo = Some(
                    LogoMode::parse_str(raw)
                        .ok_or_else(|| anyhow::anyhow!("Неизвестный режим логотипа: {raw}"))?,
                );
            }
            "--no-color" => cfg.no_color = true,
            other => anyhow::bail!("Неизвестный аргумент KAIC: «{other}». Справка: `kaic --help`"),
        }
        i += 1;
    }
    if !model_explicit {
        match cfg.provider {
            ProviderKind::CodexCli => cfg.model = "codex-auto".into(),
            ProviderKind::ClaudeCli => cfg.model = "claude-auto".into(),
            ProviderKind::AgyCli => cfg.model = "agy-auto".into(),
            _ => {}
        }
    }
    cfg.exec_policy = exec_explicit.unwrap_or(match cfg.policy {
        AgentPolicy::ReadOnly => ExecPolicy::SafeInspectOnly,
        AgentPolicy::ApprovalRequired | AgentPolicy::WorkspaceWrite => ExecPolicy::ConfirmUserCode,
        AgentPolicy::FullAccess => ExecPolicy::Unrestricted,
    });
    Ok(cfg)
}

fn parse_run_args(args: &[String]) -> anyhow::Result<RunArgs> {
    let mut workspace: Option<PathBuf> = None;
    let mut model = String::from("gemma26");
    let mut policy = AgentPolicy::WorkspaceWrite;
    let mut exec_policy: Option<ExecPolicy> = None;
    let mut provider = ProviderKind::LocalLlama;
    let mut endpoint = String::new();
    let mut device = ComputeDevice::from_env();
    let mut allow_external = false;
    let mut dynamic_interaction = false;
    let mut ndjson = false;
    let mut task: Option<String> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                workspace =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Укажите путь после --workspace")
                    })?));
            }
            "--model" | "-m" => {
                i += 1;
                model = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Укажите модель после --model"))?
                    .clone();
            }
            "--provider" => {
                i += 1;
                provider = ProviderKind::parse_str(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Укажите провайдер после --provider"))?,
                )?;
            }
            "--endpoint" => {
                i += 1;
                endpoint = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Укажите URL после --endpoint"))?
                    .clone();
            }
            "--device" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Укажите устройство после --device"))?;
                device = ComputeDevice::parse_str(raw)
                    .ok_or_else(|| anyhow::anyhow!("Неизвестное устройство: {raw}"))?;
            }
            "--policy" => {
                i += 1;
                policy = AgentPolicy::parse_str(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Укажите политику после --policy"))?,
                )?;
            }
            "--exec-policy" => {
                i += 1;
                exec_policy =
                    Some(ExecPolicy::parse_str(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Укажите политику после --exec-policy")
                    })?)?);
            }
            "--yolo" | "--unrestricted" => {
                policy = AgentPolicy::FullAccess;
                exec_policy = Some(ExecPolicy::Unrestricted);
            }
            "--allow-external" => allow_external = true,
            "--no-external" => allow_external = false,
            "--dynamic-interaction" => dynamic_interaction = true,
            "--ndjson" => ndjson = true,
            "--task" | "-p" => {
                i += 1;
                task = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Укажите текст задачи после --task / -p"))?
                        .clone(),
                );
            }
            other if task.is_none() && !other.starts_with('-') => {
                task = Some(other.to_string());
            }
            other => anyhow::bail!("Неизвестный аргумент `kaic run`: {other}"),
        }
        i += 1;
    }

    let ws = match workspace {
        Some(w) => w,
        None => std::env::current_dir()?,
    };
    let resolved_exec = exec_policy.unwrap_or(match policy {
        AgentPolicy::ReadOnly => ExecPolicy::SafeInspectOnly,
        AgentPolicy::ApprovalRequired | AgentPolicy::WorkspaceWrite => ExecPolicy::ConfirmUserCode,
        AgentPolicy::FullAccess => ExecPolicy::Unrestricted,
    });
    let task = task.ok_or_else(|| anyhow::anyhow!("Укажите задачу: `kaic run \"<задача>\"`"))?;
    Ok(RunArgs {
        workspace: ws,
        model,
        policy,
        exec_policy: resolved_exec,
        provider,
        endpoint,
        device,
        allow_external,
        dynamic_interaction,
        task,
        ndjson,
    })
}

fn print_help() {
    println!(
        "KAIC (Kirpich AI Core) — нативный агентный харнес (Pure Rust + ASM)\n\n\
Использование:\n  \
  kaic [опции]                        Открыть интерактивный агентный харнес в текущем каталоге\n  \
  kaic run \"<задача>\" [опции]         Выполнить задачу неинтерактивно (неограниченные шаги)\n  \
  kaic models [--json]                Показать доступные локальные модели (включая LLMs/)\n  \
  kaic providers [--json]             Показать подключённые модельные бэкенды\n\n\
Основные опции:\n  \
  -C, --workspace <путь>              Рабочий каталог (по умолчанию текущая папка)\n  \
  -m, --model <имя>                   Модель (GGUF, Ollama, облачный API или подписка)\n  \
  --provider <local|ollama|openai|anthropic|codex|claude|agy>\n  \
  --allow-external                    Разрешить передачу контекста внешнему провайдеру\n  \
  --yolo, --unrestricted              Режим без ограничений (full-access + любые команды + ∞ шагов)\n  \
  -r, --resume <id>                   Возобновить сессию по префиксу ID\n  \
  --device <auto|cpu|gpu>             Выбор вычислительного устройства для GGUF\n  \
  --theme <имя>                       Тема оформления TUI\n  \
  --no-color                          Монохромный режим без ANSI-цветов\n\n\
Примечание: для графической студии тестирования моделей используйте отдельный проект `kaic-studio`."
    );
}

fn run_headless(cfg: RunArgs) -> anyhow::Result<()> {
    WorkspaceGuard::new(&cfg.workspace)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let cancel = Cancel::default();
    let start = Instant::now();
    let ndjson = cfg.ndjson;
    let mut limits = AgentLimits::unlimited();
    limits.dynamic_interaction_enabled = cfg.dynamic_interaction;
    let data_dir = storage::data_dir().ok();

    let mut emit = |ev: AgentStreamEvent| {
        if ndjson && let AgentStreamEvent::Event(e) = ev {
            println!("{}", json!({ "type": "agent_event", "event": e }));
        }
    };

    let result: anyhow::Result<AgentRunResult> = match cfg.provider {
        ProviderKind::LocalLlama => rt.block_on(async {
            let (models, _) = kaic_studio::catalog::discover_with_workspace(
                std::path::Path::new(kaic_studio::catalog::MODEL_ROOT),
                data_dir.as_deref(),
                Some(&cfg.workspace),
            );
            let model = models
                .iter()
                .find(|m| {
                    m.loadable()
                        && (m.alias() == cfg.model
                            || m.repo == cfg.model
                            || m.path.to_str() == Some(cfg.model.as_str())
                            || m.filename == cfg.model)
                })
                .ok_or_else(|| anyhow::anyhow!("Локальная модель «{}» не найдена", cfg.model))?;
            let override_ctx = if kaic_studio::catalog::live_profile(&model.repo)
                .map(|p| p.context)
                .unwrap_or(4096)
                < 8192
            {
                8192
            } else {
                0
            };
            let mut server =
                ManagedServer::start_with_device(model, override_ctx, cfg.device, &cancel, |_| {})
                    .await?;
            let mut backend = ManagedServerBackend::new(&mut server, model.alias().to_string());
            let gate = ApprovalGate::deny_all();
            run_agent_with_policies(
                &mut backend,
                &cfg.workspace,
                &cfg.task,
                &[],
                cfg.policy,
                cfg.exec_policy,
                limits,
                &cancel,
                &gate,
                &mut emit,
            )
            .await
        }),
        ProviderKind::OllamaLocal => rt.block_on(async {
            let mut backend = OllamaBackend::new(&cfg.endpoint, cfg.model.clone(), 16_384)?;
            let gate = ApprovalGate::deny_all();
            run_agent_with_policies(
                &mut backend,
                &cfg.workspace,
                &cfg.task,
                &[],
                cfg.policy,
                cfg.exec_policy,
                limits,
                &cancel,
                &gate,
                &mut emit,
            )
            .await
        }),
        ProviderKind::OpenAiCompat => rt.block_on(async {
            let api_key = resolve_api_key_for_endpoint(
                ProviderKind::OpenAiCompat,
                cfg.endpoint.trim(),
                data_dir.as_deref(),
            );
            let mut backend = OpenAiCompatBackend::new(
                cfg.endpoint.trim(),
                cfg.model.clone(),
                api_key,
                cfg.allow_external,
            )?;
            let gate = ApprovalGate::deny_all();
            run_agent_with_policies(
                &mut backend,
                &cfg.workspace,
                &cfg.task,
                &[],
                cfg.policy,
                cfg.exec_policy,
                limits,
                &cancel,
                &gate,
                &mut emit,
            )
            .await
        }),
        ProviderKind::AnthropicApi => rt.block_on(async {
            let ep = if cfg.endpoint.trim().is_empty() {
                "https://api.anthropic.com"
            } else {
                cfg.endpoint.trim()
            };
            let api_key =
                resolve_api_key_for_endpoint(ProviderKind::AnthropicApi, ep, data_dir.as_deref())
                    .unwrap_or_default();
            let mut backend =
                AnthropicApiBackend::new(ep, cfg.model.clone(), api_key, cfg.allow_external)?;
            let gate = ApprovalGate::deny_all();
            run_agent_with_policies(
                &mut backend,
                &cfg.workspace,
                &cfg.task,
                &[],
                cfg.policy,
                cfg.exec_policy,
                limits,
                &cancel,
                &gate,
                &mut emit,
            )
            .await
        }),
        ProviderKind::CodexCli | ProviderKind::ClaudeCli | ProviderKind::AgyCli => {
            rt.block_on(async {
                let mut backend = CliModelBackend::new(
                    cfg.provider,
                    normalize_cli_model_arg(cfg.provider, &cfg.model),
                    ReasoningEffort::Auto,
                    cfg.workspace.clone(),
                    cfg.allow_external,
                )?;
                let gate = ApprovalGate::deny_all();
                run_agent_with_policies(
                    &mut backend,
                    &cfg.workspace,
                    &cfg.task,
                    &[],
                    cfg.policy,
                    cfg.exec_policy,
                    limits,
                    &cancel,
                    &gate,
                    &mut emit,
                )
                .await
            })
        }
    };

    let run = result?;
    if cfg.ndjson {
        println!(
            "{}",
            json!({
                "type": "final",
                "provider": cfg.provider,
                "model": cfg.model,
                "blocked": run.blocked,
                "cancelled": run.cancelled,
                "changed_files": run.changed_files,
                "final_text": run.final_text,
                "seconds": start.elapsed().as_secs_f64(),
            })
        );
    } else {
        println!("{}", run.final_text);
    }
    Ok(())
}

fn resolve_data_dir(custom: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    let data = match custom {
        Some(p) => p,
        None => storage::data_dir()?,
    };
    std::fs::create_dir_all(&data)?;
    Ok(data)
}

fn run() -> anyhow::Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    match parse_cli(&args)? {
        KaicAction::Help => {
            print_help();
            Ok(())
        }
        KaicAction::Version => {
            println!(
                "kaic {} (Kirpich AI Core Harness · Pure Rust)",
                env!("CARGO_PKG_VERSION")
            );
            Ok(())
        }
        KaicAction::Providers { json: as_json } => {
            let caps = probe_providers();
            if as_json {
                println!("{}", serde_json::to_string_pretty(&caps)?);
            } else {
                for c in caps {
                    println!(
                        "{} [{}]\n  binary: {}",
                        c.label,
                        c.status.label_ru(),
                        c.binary_path.as_deref().unwrap_or("не найден"),
                    );
                }
            }
            Ok(())
        }
        KaicAction::Models { json: as_json } => {
            let cwd = std::env::current_dir().ok();
            let (models, warnings) = kaic_studio::catalog::discover_with_workspace(
                std::path::Path::new(kaic_studio::catalog::MODEL_ROOT),
                storage::data_dir().ok().as_deref(),
                cwd.as_deref(),
            );
            for w in warnings {
                eprintln!("{w}");
            }
            if as_json {
                let items: Vec<_> = models
                    .iter()
                    .map(|m| {
                        json!({
                            "alias": m.alias(),
                            "repo": m.repo,
                            "filename": m.filename,
                            "path": m.path,
                            "size": m.size,
                            "loadable": m.loadable(),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else {
                for m in &models {
                    println!("{} · {} ({})", m.alias(), m.filename, m.path.display());
                }
            }
            Ok(())
        }
        KaicAction::Run(cfg) => run_headless(cfg),
        KaicAction::Tui(cfg) => {
            let data = resolve_data_dir(cfg.data_dir)?;
            let mut workspace = match cfg.workspace {
                Some(w) => w,
                None => std::env::current_dir()?,
            };
            // Если пользователь запустил `kaic` в `/` или `/etc`, мягко переключаем рабочую папку на $HOME
            if WorkspaceGuard::new(&workspace).is_err()
                && let Some(home) = std::env::var_os("HOME")
            {
                let hp = PathBuf::from(home);
                if WorkspaceGuard::new(&hp).is_ok() {
                    workspace = hp;
                }
            }
            kaic_studio::tui::run_tui(TuiConfig {
                data_dir: data,
                workspace,
                provider: cfg.provider,
                model: cfg.model,
                endpoint: cfg.endpoint,
                policy: cfg.policy,
                exec_policy: cfg.exec_policy,
                allow_external: cfg.allow_external,
                dynamic_interaction: cfg.dynamic_interaction,
                resume_session: cfg.resume_session,
                color_override: cfg.no_color.then_some(ColorMode::Plain),
                theme_override: cfg.theme,
                logo_override: cfg.logo,
                device_override: cfg.device,
                explicit_model_cli: cfg.explicit_model_cli,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_require_confirmation_and_external_opt_in() {
        let tui = parse_tui_args(&[]).unwrap();
        assert_eq!(tui.policy, AgentPolicy::WorkspaceWrite);
        assert_eq!(tui.exec_policy, ExecPolicy::ConfirmUserCode);
        assert!(!tui.allow_external);

        let parse = |args: &[&str]| {
            let mut input = vec!["test task".into()];
            input.extend(args.iter().map(|arg| (*arg).to_string()));
            parse_run_args(&input).unwrap()
        };
        let default = parse(&[]);
        assert_eq!(default.policy, AgentPolicy::WorkspaceWrite);
        assert_eq!(default.exec_policy, ExecPolicy::ConfirmUserCode);
        assert!(!default.allow_external);

        let read_only = parse(&["--policy", "read-only", "--allow-external"]);
        assert_eq!(read_only.exec_policy, ExecPolicy::SafeInspectOnly);
        assert!(read_only.allow_external);

        let unrestricted = parse(&["--yolo", "--allow-external", "--no-external"]);
        assert_eq!(unrestricted.policy, AgentPolicy::FullAccess);
        assert_eq!(unrestricted.exec_policy, ExecPolicy::Unrestricted);
        assert!(!unrestricted.allow_external);
    }
}

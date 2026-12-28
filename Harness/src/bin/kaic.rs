//! `kaic` — самостоятельный бинарник нативного агентного харнеса KAIC (Kirpich AI Core).
//!
//! `kaic` — это непосредственно сам агентный харнес для работы в терминале и автоматизации.

use kaic_harness::{
    agent::{
        AgentLimits, AgentModelBackend, AgentPolicy, AgentRunResult, AgentStreamEvent,
        AnthropicApiBackend, ApprovalGate, ApprovalGranularity, ArenaBackendSlot,
        ArenaCandidateSpec, CLOUD_PROVIDERS, CliModelBackend, EvidenceRequirement, ExecPolicy,
        ExecutionMode, ExecutionOrigin, FileExpectation, FileTransactionJournal, GeminiApiBackend,
        HardwareBudget, LspAction, LspQueryRequest, MAX_FILE_EXPECTATIONS, ManagedServerBackend,
        ModelCandidate, OAuthClientConfig, OAuthFlowKind, OllamaBackend, OpenAiCompatBackend,
        ProjectIntelligenceIndex, ProviderKind, QuotaSavingsLedger, ReasoningEffort,
        ResourceBudget, RoutingPolicy, SandboxMode, VERTEX_LOCATION_ENV, VERTEX_PROJECT_ENV,
        WorkflowMode, WorkspaceGuard, analyze_task_profile, apply_role_efforts,
        autotune_cpu_profile, candidates_from_capabilities, create_workspace_skill_template,
        describe_kirpich_interop_contracts, detect_cpu_topology, detect_engineering_environment,
        discover_all_skills, discover_oidc_endpoints, estimate_bandwidth_ceiling,
        find_cloud_provider, find_in_path, find_oauth_provider, format_elapsed_duration,
        list_oauth_statuses, load_oauth_client_config, load_oauth_token, load_outcome_stats,
        match_skills_for_prompt, normalize_cli_model_arg, plan_adaptive_execution,
        probe_api_backend_auth, probe_lsp_servers, probe_providers, probe_sandbox,
        probe_subscription_auth_status, query_lsp, record_routing_outcome, refresh_oauth_token,
        remove_dotenv_key, resolve_api_auth, resolve_model_effort_capabilities,
        resolve_preset_api_key, resolve_vertex_config, resolve_vertex_endpoint,
        resume_agent_from_checkpoint, revoke_local_oauth_token, route_model,
        run_agent_with_policies, run_arena, run_oauth_device_flow, run_oauth_pkce_flow,
        run_openrouter_oauth_pkce, save_oauth_client_config, set_dotenv_key,
        vertex_ai_endpoint_url,
    },
    llama::{ComputeDevice, ManagedServer},
    locale::{init_terminal, text as tr},
    memory,
    network::Cancel,
    storage,
    tui::{
        TuiConfig,
        logo::LogoMode,
        term::{ColorMode, TuiTheme},
    },
};
mod kaic_extensions;
mod kaic_hermes;
mod kaic_subscriptions;
mod kaic_telegram;

use serde_json::json;
use std::{path::PathBuf, time::Instant};

fn main() {
    match init_terminal().and_then(|_| run()) {
        Ok(0) => {}
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("KAIC: {e:#}");
            std::process::exit(1);
        }
    }
}

enum KaicAction {
    Help,
    Version,
    Doctor {
        json: bool,
    },
    Providers {
        json: bool,
    },
    Models {
        json: bool,
    },
    Auth(Vec<String>),
    Subscriptions(Vec<String>),
    Setup(Vec<String>),
    Profile(Vec<String>),
    Cron(Vec<String>),
    Mcp(Vec<String>),
    McpServe(Vec<String>),
    Gateway(Vec<String>),
    Search(Vec<String>),
    Auto(Vec<String>),
    Connector(Vec<String>),
    Plugin(Vec<String>),
    Dynamic(Vec<String>),
    Effort(Vec<String>),
    Tui(TuiArgs),
    Run(RunArgs),
    Memory(Vec<String>),
    Lsp(Vec<String>),
    Intel(Vec<String>),
    Route(Vec<String>),
    Env(Vec<String>),
    BenchCpu(Vec<String>),
    Tx(Vec<String>),
    Skills(Vec<String>),
    Quota(Vec<String>),
    Swarm(Vec<String>),
    Arena(Vec<String>),
    Telegram(Vec<String>),
    Video(Vec<String>),
    ServeStatic {
        dir: PathBuf,
        port: u16,
        log_file: Option<PathBuf>,
    },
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
    pure_models_only: bool,
    allow_web: Option<bool>,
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
            pure_models_only: false,
            allow_web: None,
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
    pure_models_only: bool,
    dynamic_interaction: bool,
    dynamic_dry_run: bool,
    dynamic_guard: kaic_harness::agent::DynamicGuardMode,
    local_engine: kaic_harness::llama::LocalEnginePreference,
    task: String,
    ndjson: bool,
    evidence: Option<EvidenceRequirement>,
    expected_files: Vec<(String, String)>,
    max_steps: Option<usize>,
    max_secs: Option<u64>,
    sandbox_mode: Option<SandboxMode>,
    allow_docs_fetch: bool,
    allow_web: bool,
    session_dir: Option<PathBuf>,
    workflow_mode: Option<WorkflowMode>,
    routing_policy: RoutingPolicy,
    checkpoint_dir: Option<PathBuf>,
    resume_checkpoint: Option<String>,
    telemetry_out: Option<PathBuf>,
    audit_log: Option<PathBuf>,
    execution_mode: ExecutionMode,
    effort: Option<String>,
    max_tokens_budget: Option<u64>,
    max_model_calls_budget: Option<usize>,
    autonomous: bool,
    vision: bool,
    require_browser_check: bool,
    require_review: bool,
    require_open_browser: bool,
    max_fix_cycles: Option<usize>,
    vision_reviewer: kaic_harness::agent::MultimodalReviewPolicy,
    oauth_provider: Option<String>,
}

fn parse_cli(args: &[String]) -> anyhow::Result<KaicAction> {
    if args.is_empty() {
        return Ok(KaicAction::Tui(TuiArgs::default()));
    }
    match args[0].as_str() {
        "--help" | "-h" | "help" => return Ok(KaicAction::Help),
        "--version" | "-V" | "version" => return Ok(KaicAction::Version),
        "doctor" => {
            let as_json = args.get(1).map(String::as_str) == Some("--json");
            return Ok(KaicAction::Doctor { json: as_json });
        }
        "providers" => {
            let as_json = args.get(1).map(String::as_str) == Some("--json");
            return Ok(KaicAction::Providers { json: as_json });
        }
        "models" => {
            let as_json = args.get(1).map(String::as_str) == Some("--json");
            return Ok(KaicAction::Models { json: as_json });
        }
        "auth" | "login" => return Ok(KaicAction::Auth(args[1..].to_vec())),
        "subscriptions" => return Ok(KaicAction::Subscriptions(args[1..].to_vec())),
        "setup" => return Ok(KaicAction::Setup(args[1..].to_vec())),
        "profile" | "profiles" => return Ok(KaicAction::Profile(args[1..].to_vec())),
        "cron" => return Ok(KaicAction::Cron(args[1..].to_vec())),
        "mcp" => return Ok(KaicAction::Mcp(args[1..].to_vec())),
        "mcp-serve" => return Ok(KaicAction::McpServe(args[1..].to_vec())),
        "gateway" => return Ok(KaicAction::Gateway(args[1..].to_vec())),
        "web" | "search" => return Ok(KaicAction::Search(args[1..].to_vec())),
        "auto" | "automate" | "tasks" => return Ok(KaicAction::Auto(args[1..].to_vec())),
        "connector" | "connectors" => return Ok(KaicAction::Connector(args[1..].to_vec())),
        "plugin" | "plugins" => return Ok(KaicAction::Plugin(args[1..].to_vec())),
        "dynamic" | "desktop" => return Ok(KaicAction::Dynamic(args[1..].to_vec())),
        "effort" => return Ok(KaicAction::Effort(args[1..].to_vec())),
        "memory" => return Ok(KaicAction::Memory(args[1..].to_vec())),
        "lsp" => return Ok(KaicAction::Lsp(args[1..].to_vec())),
        "intel" => return Ok(KaicAction::Intel(args[1..].to_vec())),
        "route" => return Ok(KaicAction::Route(args[1..].to_vec())),
        "env" => return Ok(KaicAction::Env(args[1..].to_vec())),
        "bench-cpu" => return Ok(KaicAction::BenchCpu(args[1..].to_vec())),
        "tx" => return Ok(KaicAction::Tx(args[1..].to_vec())),
        "skills" => return Ok(KaicAction::Skills(args[1..].to_vec())),
        "quota" => return Ok(KaicAction::Quota(args[1..].to_vec())),
        "swarm" => return Ok(KaicAction::Swarm(args[1..].to_vec())),
        "arena" => return Ok(KaicAction::Arena(args[1..].to_vec())),
        "video" => return Ok(KaicAction::Video(args[1..].to_vec())),
        "telegram" => return Ok(KaicAction::Telegram(args[1..].to_vec())),
        "serve-static" => return parse_serve_static_args(&args[1..]),
        "run" => return Ok(KaicAction::Run(parse_run_args(&args[1..])?)),
        "agent" if args.get(1).map(String::as_str) == Some("run") => {
            return Ok(KaicAction::Run(parse_run_args(&args[2..])?));
        }
        "tui" => return Ok(KaicAction::Tui(parse_tui_args(&args[1..])?)),
        _ => {}
    }
    Ok(KaicAction::Tui(parse_tui_args(args)?))
}

fn parse_model_provider(
    raw: &str,
    data_dir: Option<&std::path::Path>,
) -> anyhow::Result<(ProviderKind, Option<String>)> {
    let low = raw.trim().to_ascii_lowercase();
    if let Some(oauth_id) = low.strip_prefix("oauth:") {
        let id = oauth_id.trim();
        anyhow::ensure!(!id.is_empty(), "Укажите идентификатор после `oauth:`");
        if let Some(dir) = data_dir {
            if let Some(tok) = load_oauth_token(dir, id) {
                return Ok((tok.api_kind, Some(tok.api_endpoint)));
            }
            if let Some(cfg) = load_oauth_client_config(dir, id) {
                return Ok((cfg.api_kind, Some(cfg.api_endpoint)));
            }
        }
        if let Some(preset) = find_oauth_provider(id) {
            return Ok((
                preset.default_api_kind,
                Some(preset.default_api_endpoint.to_string()),
            ));
        }
        anyhow::bail!(
            "OAuth-провайдер «{id}» не найден. Выполните `kaic auth oauth {id} --client-id ...`."
        );
    }
    if matches!(low.as_str(), "vertex" | "vertex-ai" | "vertex_ai" | "gcp") {
        let ep = resolve_vertex_endpoint(data_dir);
        return Ok((ProviderKind::OpenAiCompat, ep));
    }
    if let Some(preset) = kaic_harness::agent::find_cloud_provider(raw) {
        return Ok((preset.provider_kind, Some(preset.base_url.to_string())));
    }
    Ok((ProviderKind::parse_str(raw)?, None))
}

fn parse_tui_args(args: &[String]) -> anyhow::Result<TuiArgs> {
    let mut cfg = TuiArgs::default();
    let mut exec_explicit: Option<ExecPolicy> = None;
    let mut model_explicit = false;
    let mut preset_endpoint: Option<String> = None;
    let mut vertex_requested = false;
    let data_dir_hint = storage::kaic_data_dir().ok();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                cfg.workspace =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --workspace / -C")
                    })?));
            }
            "--data-dir" => {
                i += 1;
                cfg.data_dir =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing directory after --data-dir")
                    })?));
            }
            "--provider" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing --provider value"))?;
                if matches!(
                    raw.trim().to_ascii_lowercase().as_str(),
                    "vertex" | "vertex-ai" | "vertex_ai" | "gcp"
                ) {
                    vertex_requested = true;
                }
                (cfg.provider, preset_endpoint) =
                    parse_model_provider(raw, data_dir_hint.as_deref())?;
                cfg.explicit_model_cli = true;
            }
            "--model" | "-m" => {
                i += 1;
                cfg.model = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing model after --model / -m"))?
                    .clone();
                cfg.explicit_model_cli = true;
                model_explicit = true;
            }
            "--endpoint" => {
                i += 1;
                cfg.endpoint = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing URL after --endpoint"))?
                    .clone();
            }
            "--device" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Expected auto, cpu or gpu after --device"))?;
                cfg.device = Some(
                    ComputeDevice::parse_str(raw)
                        .ok_or_else(|| anyhow::anyhow!("Unknown device: {raw}"))?,
                );
            }
            "--policy" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing file policy"))?;
                cfg.policy = AgentPolicy::parse_str(raw)?;
                cfg.explicit_model_cli = true;
            }
            "--exec-policy" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing execution policy"))?;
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
            "--pure-models" => cfg.pure_models_only = true,
            "--allow-web" => cfg.allow_web = Some(true),
            "--no-web" => cfg.allow_web = Some(false),
            "--dynamic-interaction" => cfg.dynamic_interaction = true,
            "--resume" | "-r" => {
                i += 1;
                cfg.resume_session = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing session ID after --resume"))?
                        .clone(),
                );
            }
            "--theme" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing theme after --theme"))?;
                cfg.theme = Some(
                    TuiTheme::parse_str(raw)
                        .ok_or_else(|| anyhow::anyhow!("Unknown theme: {raw}"))?,
                );
            }
            "--logo" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing --logo mode"))?;
                cfg.logo = Some(
                    LogoMode::parse_str(raw)
                        .ok_or_else(|| anyhow::anyhow!("Unknown logo mode: {raw}"))?,
                );
            }
            "--no-color" => cfg.no_color = true,
            other => anyhow::bail!("Unknown KAIC argument: {other}. See kaic --help."),
        }
        i += 1;
    }
    if !model_explicit && cfg.provider != ProviderKind::LocalLlama {
        cfg.model = cfg
            .provider
            .subscription_binary()
            .map_or_else(String::new, |binary| format!("{binary}-auto"));
    }
    kaic_subscriptions::check_endpoint(preset_endpoint.as_deref(), &cfg.endpoint)?;
    if cfg.endpoint.is_empty()
        && let Some(endpoint) = preset_endpoint
    {
        cfg.endpoint = endpoint;
    }
    if vertex_requested && cfg.endpoint.is_empty() {
        anyhow::bail!(
            "Google Cloud Vertex AI не настроен. Выполните `kaic auth vertex --project <GCP_PROJECT_ID>` (или передайте `--endpoint <URL>`)."
        );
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
    let mut model = None;
    let mut policy = AgentPolicy::WorkspaceWrite;
    let mut exec_policy: Option<ExecPolicy> = None;
    let mut provider = ProviderKind::LocalLlama;
    let mut endpoint = String::new();
    let mut device = ComputeDevice::from_env();
    let mut allow_external = false;
    let mut pure_models_only = false;
    let mut dynamic_interaction = false;
    let mut dynamic_dry_run = false;
    let mut dynamic_guard = kaic_harness::agent::DynamicGuardMode::Balanced;
    let mut local_engine = kaic_harness::llama::LocalEnginePreference::from_env();
    let mut ndjson = false;
    let mut evidence = None;
    let mut expected_files = Vec::new();
    let mut max_steps = None;
    let mut max_secs = None;
    let mut sandbox_mode = None;
    let mut allow_docs_fetch = false;
    let mut allow_web = false;
    let mut session_dir = None;
    let mut workflow_mode = None;
    let mut routing_policy = RoutingPolicy::Balanced;
    let mut checkpoint_dir = None;
    let mut resume_checkpoint = None;
    let mut telemetry_out = None;
    let mut audit_log = None;
    let mut execution_mode = ExecutionMode::Standard;
    let mut effort: Option<String> = None;
    let mut max_tokens_budget: Option<u64> = None;
    let mut max_model_calls_budget: Option<usize> = None;
    let mut autonomous = false;
    let mut vision = false;
    let mut require_browser_check = false;
    let mut require_review = false;
    let mut require_open_browser = false;
    let mut max_fix_cycles: Option<usize> = None;
    let mut vision_reviewer = kaic_harness::agent::MultimodalReviewPolicy::Disabled;
    let mut task: Option<String> = None;

    let mut preset_endpoint: Option<String> = None;
    let mut vertex_requested = false;
    let mut oauth_provider: Option<String> = None;
    let data_dir_hint = storage::kaic_data_dir().ok();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                workspace = Some(PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing workspace path"))?,
                ));
            }
            "--model" | "-m" => {
                i += 1;
                model = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing model ID"))?
                        .clone(),
                );
            }
            "--provider" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing --provider value"))?;
                let low = raw.trim().to_ascii_lowercase();
                if let Some(oid) = low.strip_prefix("oauth:") {
                    oauth_provider = Some(oid.trim().to_string());
                } else if matches!(low.as_str(), "vertex" | "vertex-ai" | "vertex_ai" | "gcp") {
                    vertex_requested = true;
                }
                (provider, preset_endpoint) = parse_model_provider(raw, data_dir_hint.as_deref())?;
            }
            "--endpoint" => {
                i += 1;
                endpoint = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing URL after --endpoint"))?
                    .clone();
            }
            "--device" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing device type"))?;
                device = ComputeDevice::parse_str(raw)
                    .ok_or_else(|| anyhow::anyhow!("Unknown device: {raw}"))?;
            }
            "--policy" => {
                i += 1;
                policy = AgentPolicy::parse_str(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing file policy"))?,
                )?;
            }
            "--exec-policy" => {
                i += 1;
                exec_policy =
                    Some(ExecPolicy::parse_str(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing execution policy")
                    })?)?);
            }
            "--yolo" | "--unrestricted" => {
                policy = AgentPolicy::FullAccess;
                exec_policy = Some(ExecPolicy::Unrestricted);
            }
            "--sandbox" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing value after --sandbox"))?;
                sandbox_mode = Some(SandboxMode::parse_str(raw)?);
            }
            "--allow-docs-fetch" => allow_docs_fetch = true,
            "--allow-web" => allow_web = true,
            "--session-dir" => {
                i += 1;
                session_dir =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --session-dir")
                    })?));
            }
            "--mode" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing value after --mode"))?;
                workflow_mode = Some(WorkflowMode::parse_str(raw)?);
            }
            "--execution-mode" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing value after --execution-mode"))?;
                execution_mode = ExecutionMode::parse_str(raw).ok_or_else(|| {
                    anyhow::anyhow!(
                        "Недопустимый режим выполнения `{raw}` (ожидается standard или persistent; без лимитов длительности)"
                    )
                })?;
            }
            "--persistent" => {
                execution_mode = ExecutionMode::Persistent;
            }
            "--effort" => {
                i += 1;
                effort = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing value after --effort"))?
                        .clone(),
                );
            }
            "--max-tokens-budget" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing value after --max-tokens-budget"))?;
                max_tokens_budget = Some(raw.parse::<u64>().map_err(|_| {
                    anyhow::anyhow!("Invalid integer after --max-tokens-budget: {raw}")
                })?);
            }
            "--max-model-calls-budget" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    anyhow::anyhow!("Missing value after --max-model-calls-budget")
                })?;
                max_model_calls_budget = Some(raw.parse::<usize>().map_err(|_| {
                    anyhow::anyhow!("Invalid integer after --max-model-calls-budget: {raw}")
                })?);
            }
            "--routing" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing value after --routing"))?;
                routing_policy = RoutingPolicy::parse_str(raw)?;
            }
            "--checkpoint-dir" => {
                i += 1;
                checkpoint_dir =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --checkpoint-dir")
                    })?));
            }
            "--resume-checkpoint" => {
                i += 1;
                resume_checkpoint = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing id after --resume-checkpoint"))?
                        .clone(),
                );
            }
            "--allow-external" => allow_external = true,
            "--no-external" => allow_external = false,
            "--pure-models" => pure_models_only = true,
            "--dynamic-interaction" | "--dynamic" => dynamic_interaction = true,
            "--autonomous" | "--auto" => {
                autonomous = true;
                vision = true;
                require_browser_check = true;
                require_review = true;
                require_open_browser = true;
                if !vision_reviewer.is_enabled() {
                    vision_reviewer = kaic_harness::agent::MultimodalReviewPolicy::LocalOnlyAuto;
                }
            }
            "--vision-reviewer" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing value after --vision-reviewer"))?;
                vision_reviewer = kaic_harness::agent::MultimodalReviewPolicy::parse_cli(raw)?;
            }
            "--vision" => vision = true,
            "--require-browser" => require_browser_check = true,
            "--no-require-browser" => require_browser_check = false,
            "--require-review" => require_review = true,
            "--no-require-review" => require_review = false,
            "--require-open-browser" => require_open_browser = true,
            "--no-require-open-browser" => require_open_browser = false,
            "--max-fix-cycles" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing integer after --max-fix-cycles"))?;
                max_fix_cycles = Some(raw.parse::<usize>().map_err(|_| {
                    anyhow::anyhow!("Invalid integer after --max-fix-cycles: {raw}")
                })?);
            }
            "--dynamic-dry-run" => {
                dynamic_interaction = true;
                dynamic_dry_run = true;
            }
            "--dynamic-guard" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing value after --dynamic-guard"))?;
                dynamic_guard = kaic_harness::agent::DynamicGuardMode::parse_str(raw)?;
            }
            "--engine" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing value after --engine"))?;
                local_engine = kaic_harness::llama::LocalEnginePreference::parse_str(raw)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Invalid --engine value `{raw}` (expected auto|rustingstrata|llama-cpp)"
                        )
                    })?;
            }
            "--ndjson" => ndjson = true,
            "--max-steps" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing value after --max-steps"))?;
                max_steps =
                    Some(raw.parse::<usize>().map_err(|_| {
                        anyhow::anyhow!("Invalid integer after --max-steps: {raw}")
                    })?);
            }
            "--max-secs" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing value after --max-secs"))?;
                max_secs = Some(
                    raw.parse::<u64>()
                        .map_err(|_| anyhow::anyhow!("Invalid integer after --max-secs: {raw}"))?,
                );
            }
            "--telemetry-out" => {
                i += 1;
                telemetry_out =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --telemetry-out")
                    })?));
            }
            "--audit-log" => {
                i += 1;
                audit_log =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --audit-log")
                    })?));
            }
            "--verify" => {
                i += 1;
                evidence = Some(EvidenceRequirement::parse_str(args.get(i).ok_or_else(
                    || anyhow::anyhow!("Expected read, write or check after --verify"),
                )?)?);
            }
            "--expect-file" => {
                let paths = args
                    .get(i + 1..i + 3)
                    .ok_or_else(|| anyhow::anyhow!("Usage: --expect-file <result> <reference>"))?;
                anyhow::ensure!(
                    expected_files.len() < MAX_FILE_EXPECTATIONS,
                    "Use at most {MAX_FILE_EXPECTATIONS} reference files"
                );
                expected_files.push((paths[0].clone(), paths[1].clone()));
                i += 2;
            }
            "--task" | "-p" => {
                i += 1;
                task = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing task after --task / -p"))?
                        .clone(),
                );
            }
            other if task.is_none() && !other.starts_with('-') => {
                task = Some(other.to_string());
            }
            other => anyhow::bail!("Unknown kaic run argument: {other}"),
        }
        i += 1;
    }

    kaic_subscriptions::check_endpoint(preset_endpoint.as_deref(), &endpoint)?;
    if endpoint.is_empty()
        && let Some(default) = preset_endpoint
    {
        endpoint = default;
    }
    if vertex_requested && endpoint.is_empty() {
        anyhow::bail!(
            "Google Cloud Vertex AI не настроен. Выполните `kaic auth vertex --project <GCP_PROJECT_ID>` (или передайте `--endpoint <URL>`)."
        );
    }
    let ws = resolve_abs_workspace(workspace)?;
    let resolved_exec = exec_policy.unwrap_or(match policy {
        AgentPolicy::ReadOnly => ExecPolicy::SafeInspectOnly,
        AgentPolicy::ApprovalRequired | AgentPolicy::WorkspaceWrite => ExecPolicy::ConfirmUserCode,
        AgentPolicy::FullAccess => ExecPolicy::Unrestricted,
    });
    let task = match (task, resume_checkpoint.as_ref()) {
        (Some(t), _) => t,
        (None, Some(_)) => String::new(),
        (None, None) => anyhow::bail!("Pass a task to kaic run"),
    };
    let model = match (model, provider.subscription_binary()) {
        (Some(id), _) if !id.trim().is_empty() => id,
        (None, _) if provider == ProviderKind::LocalLlama => "gemma26".into(),
        (None, Some(binary)) => format!("{binary}-auto"),
        _ => anyhow::bail!("Select the model explicitly with --model <id>"),
    };
    Ok(RunArgs {
        workspace: ws,
        model,
        policy,
        exec_policy: resolved_exec,
        provider,
        endpoint,
        device,
        allow_external,
        pure_models_only,
        dynamic_interaction,
        dynamic_dry_run,
        dynamic_guard,
        local_engine,
        task,
        ndjson,
        evidence,
        expected_files,
        max_steps,
        max_secs,
        sandbox_mode,
        allow_docs_fetch,
        allow_web,
        session_dir,
        workflow_mode,
        routing_policy,
        checkpoint_dir,
        resume_checkpoint,
        telemetry_out,
        audit_log,
        execution_mode,
        effort,
        max_tokens_budget,
        max_model_calls_budget,
        autonomous,
        vision,
        require_browser_check,
        require_review,
        require_open_browser,
        max_fix_cycles,
        vision_reviewer: vision_reviewer.with_allow_external(allow_external),
        oauth_provider,
    })
}

fn parse_serve_static_args(args: &[String]) -> anyhow::Result<KaicAction> {
    let mut dir: Option<PathBuf> = None;
    let mut port: u16 = 4173;
    let mut log_file: Option<PathBuf> = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => {
                i += 1;
                dir =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --dir")
                    })?));
            }
            "--port" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing port after --port"))?;
                port = raw
                    .parse::<u16>()
                    .map_err(|_| anyhow::anyhow!("Invalid port: {raw}"))?;
            }
            "--log-file" => {
                i += 1;
                log_file =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --log-file")
                    })?));
            }
            other => anyhow::bail!("Unknown serve-static argument: {other}"),
        }
        i += 1;
    }
    let dir =
        dir.ok_or_else(|| anyhow::anyhow!("Usage: kaic serve-static --dir <path> --port <port>"))?;
    Ok(KaicAction::ServeStatic {
        dir,
        port,
        log_file,
    })
}

fn print_help() {
    println!(
        "KAIC (Kirpich AI Core) — {}",
        tr("Native agent harness", "Нативная агентная среда")
    );
    println!();
    for (command, description) in [
        (
            "kaic [options]",
            tr(
                "Open the terminal interface",
                "Открыть терминальный интерфейс",
            ),
        ),
        (
            "kaic run <task> [options]",
            tr("Run an agent task", "Выполнить агентную задачу"),
        ),
        (
            "kaic doctor [--json]",
            tr(
                "Inspect platform, runtime, providers and workspace health",
                "Диагностика ОС, runtime, провайдеров и workspace",
            ),
        ),
        (
            "kaic providers [--json]",
            tr("List model backends", "Показать провайдеры моделей"),
        ),
        (
            "kaic setup [--non-interactive] [--json]",
            tr(
                "Inspect and configure KAIC profiles, providers, MCP, cron and gateway",
                "Мастер настройки профилей, провайдеров, MCP, cron и gateway",
            ),
        ),
        (
            "kaic profile [list|create|use|delete|soul|user|export|import]",
            tr(
                "Manage isolated agent profiles and SOUL.md / USER.md / MEMORY.md",
                "Изолированные профили агентов и SOUL.md / USER.md / MEMORY.md",
            ),
        ),
        (
            "kaic cron [list|status|create|pause|resume|remove|run|history|daemon]",
            tr(
                "Schedule recurring local-first background jobs (5-field cron or @every)",
                "Планировщик фоновых задач cron (5 полей или @every, local-first)",
            ),
        ),
        (
            "kaic mcp [list|add|remove|enable|disable|tools|test]",
            tr(
                "Attach external stdio/HTTP MCP servers with allowlist and HITL",
                "Подключение внешних MCP-серверов (stdio/HTTP, allowlist, HITL)",
            ),
        ),
        (
            "kaic mcp-serve [-C workspace]",
            tr(
                "Expose KAIC Swarm, Project Intel, LSP, Skills & Memory over MCP stdio",
                "Запустить сам KAIC как MCP-сервер (Swarm, Intel, LSP, Skills, Memory)",
            ),
        ),
        (
            "kaic gateway [status|add|remove|test|service-script|run]",
            tr(
                "Multi-channel gateway (Telegram/Discord/Slack/Matrix/Webhook + runit)",
                "Шлюз каналов (Telegram/Discord/Slack/Matrix/Webhook + Artix runit)",
            ),
        ),
        (
            "kaic subscriptions [connect|status|usage|models|disconnect|run] [go|codex|agy]",
            tr(
                "Manage OpenCode Go, ChatGPT and Antigravity subscriptions",
                "Подключить OpenCode Go, ChatGPT и Antigravity и проверить лимиты",
            ),
        ),
        (
            "kaic auth [status|list|add|pool|openrouter|vertex|codex|claude|agy|logout|key|clear]",
            tr(
                "Hermes-style auth center: OAuth PKCE, Vertex ADC, API keys and CLI subscriptions",
                "Единый центр входа (OAuth PKCE, Vertex ADC, API-ключи и подписки CLI)",
            ),
        ),
        (
            "kaic web <providers|query> [--deep] [--json]",
            tr(
                "Inspect search engines or run scripted web_search tool (in TUI use /search)",
                "Проверить поисковые движки или выполнить scripted web_search (в TUI — /search)",
            ),
        ),
        (
            "kaic auto <templates|list|create|from-template|run|tick|pause|resume|rm|history>",
            tr(
                "Agent Harness automations (Schedule/FileWatch/Webhook + DiffGate)",
                "Агентные автоматизации KAIC Harness (расписание/файлы/webhook + DiffGate)",
            ),
        ),
        (
            "kaic connector <catalog|list|add|enable|disable|rm|test|call>",
            tr(
                "Agent connectors (GitHub, GitLab, RSS, Notion, Linear, Slack, Telegram, Jira, HTTP)",
                "Коннекторы агента (GitHub, GitLab, RSS, Notion, Linear, Slack, Telegram, Jira, HTTP)",
            ),
        ),
        (
            "kaic plugin <marketplace|list|inspect|install|create|enable|disable|rm>",
            tr(
                "Harness plugins with SHA-256 audit (skills, connectors, MCP, slash commands, hooks)",
                "Плагины Harness с аудитом SHA-256 (скиллы, коннекторы, MCP, slash, хуки)",
            ),
        ),
        (
            "kaic effort [--provider <p>] [--model <m>] [--json]",
            tr(
                "Inspect exact native reasoning effort levels for a model",
                "Показать точные нативные уровни reasoning effort модели",
            ),
        ),
        (
            "kaic models [--json]",
            tr("List local models", "Показать локальные модели"),
        ),
        (
            "kaic lsp <action> <file> [options]",
            tr(
                "Query native LSP (diagnostics|definition|references|hover)",
                "Запросить нативный LSP (diagnostics|definition|references|hover)",
            ),
        ),
        (
            "kaic intel [summary|retrieve|impact]",
            tr(
                "Inspect persistent Project Intelligence",
                "Проверить проектную память и граф зависимостей",
            ),
        ),
        (
            "kaic route <task> [options]",
            tr(
                "Explain intelligent model routing decision",
                "Объяснить выбор модели маршрутизатором",
            ),
        ),
        (
            "kaic env [-C workspace] [--json]",
            tr(
                "Detect build systems and engineering toolchains",
                "Определить сборочные системы и инженерные тулчейны",
            ),
        ),
        (
            "kaic bench-cpu [--model <alias>] [--json]",
            tr(
                "Profile CPU topology, autotuning and roofline ceiling (zero GPU use)",
                "Профиль CPU, авто-тюнинг и roofline-предел (строго без GPU)",
            ),
        ),
        (
            "kaic tx <list|rollback> [-C ws] [--dir <dir>]",
            tr(
                "Inspect or roll back reversible file transactions",
                "Просмотр и откат обратимых файловых транзакций",
            ),
        ),
        (
            "kaic skills <list|match|new> [...]",
            tr(
                "Discover, match or create reusable skills",
                "Каталог, автоподбор под задачу и создание скиллов",
            ),
        ),
        (
            "kaic quota [--reset] [--json]",
            tr(
                "Show or reset Quota-Saver token/call savings ledger",
                "Статистика экономии квот подписок/API и сброс счётчика",
            ),
        ),
        (
            "kaic swarm plan <task> [-C dir] [--json]",
            tr(
                "Preview adaptive Swarm 3.0 DAG wave plan",
                "Предпросмотр DAG-плана волн Swarm 3.0",
            ),
        ),
        (
            "kaic arena <task> --models <m1,m2> [--check cmd]",
            tr(
                "Run cross-model Arena in isolated sandboxes with test arbitration",
                "Кросс-модельная Арена в изолированных копиях с проверкой тестами",
            ),
        ),
        (
            "kaic memory [global] <command>",
            tr(
                "Review learned notes and session history",
                "Просмотреть память и историю сессий",
            ),
        ),
        (
            "kaic telegram --help",
            tr(
                "Configure the bot and scheduled jobs",
                "Настроить бота и задачи по расписанию",
            ),
        ),
        (
            "kaic video inspect <input>",
            tr(
                "Inspect video and audio tracks",
                "Проверить видео- и аудиодорожки",
            ),
        ),
        (
            "kaic video render <plan.json> <output.mp4>",
            tr("Render a video edit", "Смонтировать видео"),
        ),
        (
            "kaic video scenes <input>",
            tr(
                "Find likely shot boundaries",
                "Найти вероятные места склеек",
            ),
        ),
        (
            "kaic video cinema [--music <track>] <output.mp4> <clip>...",
            tr(
                "Create a widescreen 24 fps edit from ordered clips",
                "Собрать широкоформатное видео 24 кадр/с из выбранных клипов",
            ),
        ),
    ] {
        println!("  {command:<44} {description}");
    }
    println!("\n{}:", tr("Options", "Параметры"));
    println!(
        "  -P, --profile <name>    -C, --workspace <path>    -m, --model <id>    --data-dir <path>    --no-color"
    );
    println!(
        "  --provider <local|ollama|openai|anthropic|gemini|gemini-native|openrouter|github|huggingface|nous|vertex|oauth:<id>|codex|claude_cli|agy>"
    );
    println!(
        "  --endpoint <URL>    --allow-external    --pure-models    --device <auto|cpu|gpu>    --resume <id>"
    );
    println!("  --verify <read|write|check>    --expect-file <result> <reference>    --ndjson");
    println!(
        "  --max-steps <n>    --max-secs <n>    --sandbox <auto|required|off>    --allow-docs-fetch    --allow-web"
    );
    println!(
        "  --mode <fast|deep|swarm|local|review|engineering>    --routing <quality|cost|latency|local|cloud|balanced>"
    );
    println!(
        "  --execution-mode <standard|persistent>    --persistent    --effort <native_level>    --max-tokens-budget <n>    --max-model-calls-budget <n>"
    );
    println!(
        "  --session-dir <path>    --checkpoint-dir <dir>    --resume-checkpoint <id>    --telemetry-out <path>    --audit-log <path>"
    );
    println!("  --policy <mode>    --exec-policy <mode>    --dynamic-interaction    --theme <id>");
    println!("\nExit codes (kaic run): 0=completed  1=error  2=blocked/unverified  3=cancelled");
    println!("\nKAIC_LANG=en|ru    KAIC_LOCALE_FILE=/path/to/catalog.json    KAIC_MEMORY=off");
}

fn run_bench_cpu_command(args: &[String]) -> anyhow::Result<()> {
    let mut model_alias: Option<String> = None;
    let mut as_json = false;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--model" | "-m" => {
                i += 1;
                model_alias = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing model after --model"))?
                        .clone(),
                );
            }
            "--json" => as_json = true,
            other => anyhow::bail!("Неизвестный аргумент `kaic bench-cpu`: {other}"),
        }
        i += 1;
    }
    let topo = detect_cpu_topology();
    let data_dir = storage::kaic_data_dir()?;
    let cwd = std::env::current_dir().ok();
    let (models, _) = kaic_harness::catalog::discover_with_workspace(
        std::path::Path::new(kaic_harness::catalog::MODEL_ROOT),
        Some(&data_dir),
        cwd.as_deref(),
    );
    let picked = if let Some(ref want) = model_alias {
        models
            .into_iter()
            .find(|m| m.loadable() && (m.alias() == want || m.filename == *want || m.repo == *want))
    } else {
        models
            .into_iter()
            .find(|m| m.loadable() && m.filename.contains("granite-4.2"))
    };
    let model_bytes = picked.as_ref().map_or(2_610_000_000, |m| m.size.max(1));
    let tuning = autotune_cpu_profile(&topo, model_bytes, true);
    let ceiling = estimate_bandwidth_ceiling(model_bytes, 38.4, 50.0);
    let report = json!({
        "device": "CPU (strictly no GPU/VRAM)",
        "model": picked.as_ref().map(|m| m.filename.as_str()).unwrap_or("granite-4.2-3b-Q5_K_M.gguf (default estimate)"),
        "cpu_topology": topo,
        "cpu_tuning": tuning,
        "bandwidth_ceiling": ceiling,
    });
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", tuning.rationale_ru);
        println!("{}", ceiling.notes_ru);
    }
    Ok(())
}

fn run_tx_command(args: &[String]) -> anyhow::Result<()> {
    let mut workspace: Option<PathBuf> = None;
    let mut tx_dir: Option<PathBuf> = None;
    let mut as_json = false;
    let mut pos: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                workspace =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --workspace")
                    })?));
            }
            "--dir" => {
                i += 1;
                tx_dir =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --dir")
                    })?));
            }
            "--json" => as_json = true,
            other => pos.push(other.to_string()),
        }
        i += 1;
    }
    let ws = resolve_abs_workspace(workspace)?;
    let guard = WorkspaceGuard::new(&ws)?;
    let dir = match tx_dir {
        Some(d) => d,
        None => storage::kaic_data_dir()?.join("tx-journal"),
    };
    let journal = FileTransactionJournal::open(&dir)?;
    let sub = pos.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" => {
            let txs = journal.list_transactions();
            if as_json {
                println!("{}", serde_json::to_string_pretty(&txs)?);
            } else if txs.is_empty() {
                println!("Сохранённых транзакций в {} нет.", dir.display());
            } else {
                for tx in &txs {
                    println!(
                        "{} · {} · файлов={} · откачена={}",
                        tx.tx_id,
                        tx.tool_name,
                        tx.entries.len(),
                        tx.rolled_back
                    );
                }
            }
        }
        "rollback" => {
            let rep = journal.rollback_last(&guard)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                println!(
                    "Откат {}: восстановлено={}, удалено={}",
                    rep.tx_id,
                    rep.restored_files.len(),
                    rep.deleted_new_files.len()
                );
            }
        }
        other => anyhow::bail!("Неизвестная подкоманда `kaic tx {other}` (list|rollback)"),
    }
    Ok(())
}

async fn execute_or_resume_headless<B: AgentModelBackend>(
    cfg: &RunArgs,
    backend: &mut B,
    prior: &[kaic_harness::storage::Message],
    limits: AgentLimits,
    cancel: &Cancel,
    emit: &mut dyn FnMut(AgentStreamEvent),
) -> anyhow::Result<AgentRunResult> {
    let gate = ApprovalGate::deny_all();
    if let (Some(cp_dir), Some(cp_id)) = (
        cfg.checkpoint_dir.as_deref(),
        cfg.resume_checkpoint.as_deref(),
    ) {
        resume_agent_from_checkpoint(
            cp_dir,
            cp_id,
            backend,
            &cfg.workspace,
            (!cfg.task.trim().is_empty()).then_some(cfg.task.as_str()),
            limits,
            cancel,
            &gate,
            emit,
        )
        .await
    } else {
        run_agent_with_policies(
            backend,
            &cfg.workspace,
            &cfg.task,
            prior,
            cfg.policy,
            cfg.exec_policy,
            limits,
            cancel,
            &gate,
            emit,
        )
        .await
    }
}

fn run_headless(cfg: RunArgs, profile_override: Option<&str>) -> anyhow::Result<i32> {
    let guard = WorkspaceGuard::new(&cfg.workspace)?;
    let checks = cfg
        .expected_files
        .iter()
        .map(|(path, reference)| FileExpectation::snapshot(&guard, path, reference))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let verified_paths: Vec<_> = checks.iter().map(|file| file.path().to_string()).collect();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let cancel = Cancel::default();
    let start = Instant::now();
    let ndjson = cfg.ndjson;
    let (_base_dir, data_dir) = kaic_hermes::resolve_base_and_profile_dir(profile_override)?;
    let mut limits = if cfg.execution_mode.is_persistent() {
        AgentLimits::persistent()
    } else {
        AgentLimits::unlimited()
    };
    limits.dynamic_interaction_enabled = cfg.dynamic_interaction;
    limits.dynamic_dry_run = cfg.dynamic_dry_run;
    limits.dynamic_guard = cfg.dynamic_guard;
    if let Some(mode) = cfg.workflow_mode {
        mode.apply_to_limits(&mut limits);
        limits.workflow_mode = Some(mode);
    }
    limits.sandbox_mode =
        cfg.sandbox_mode
            .unwrap_or(if cfg.exec_policy == ExecPolicy::Unrestricted {
                SandboxMode::Disabled
            } else {
                SandboxMode::Auto
            });
    limits.allow_external_docs = cfg.allow_docs_fetch || cfg.allow_web;
    limits.allow_web_search = cfg.allow_web || cfg.allow_docs_fetch;
    limits.multi_agent_session_dir = cfg.session_dir.clone();
    limits.mcp_config_path = Some(data_dir.join("mcp.json"));
    limits.cron_dir = Some(data_dir.join("cron"));
    limits.connectors_config_path = Some(data_dir.join("connectors.json"));
    limits.automations_dir = Some(data_dir.join("automations"));
    limits.plugins_dir = Some(data_dir.join("plugins"));
    limits.checkpoint_dir = cfg.checkpoint_dir.clone().or_else(|| {
        cfg.execution_mode
            .is_persistent()
            .then(|| data_dir.join("checkpoints"))
    });
    limits.evidence = cfg.evidence;
    limits.video_tools = true;
    limits.autonomous_mode = cfg.autonomous;
    limits.require_browser_check = cfg.require_browser_check;
    limits.require_independent_review = cfg.require_review;
    limits.require_open_browser = cfg.require_open_browser;
    limits.multimodal_review_policy = cfg.vision_reviewer.clone();
    if let Some(mfc) = cfg.max_fix_cycles {
        limits.max_fix_cycles = mfc.max(1);
    }
    limits.expected_files = checks;
    limits.execution_mode = cfg.execution_mode;
    limits.resource_budget = ResourceBudget {
        max_total_tokens: cfg.max_tokens_budget,
        max_model_calls: cfg.max_model_calls_budget,
        max_cost_usd: None,
    };
    if !cfg.execution_mode.is_persistent() {
        if let Some(steps) = cfg.max_steps {
            limits.max_steps = steps;
        }
        if let Some(secs) = cfg.max_secs {
            limits.max_wall_secs = secs;
        }
    }
    limits.audit_log_path = cfg.audit_log.clone();

    let effort_caps = resolve_model_effort_capabilities(cfg.provider, &cfg.model);
    let validated_effort: Option<String> = match cfg.effort.as_deref() {
        Some(raw) => {
            if !effort_caps.is_configurable() {
                anyhow::bail!(
                    "Модель `{}` ({}) не поддерживает настройку reasoning effort.",
                    cfg.model,
                    cfg.provider.short_label()
                );
            }
            match effort_caps.validate(raw) {
                Some(v) => Some(v),
                None => anyhow::bail!(
                    "Уровень `{raw}` не поддерживается моделью `{}`. Доступные нативные уровни: {}.",
                    cfg.model,
                    effort_caps.supported_levels.join(", ")
                ),
            }
        }
        None => effort_caps.default_level.clone(),
    };

    let local = matches!(
        cfg.provider,
        ProviderKind::LocalLlama | ProviderKind::OllamaLocal
    );
    if cfg.pure_models_only && cfg.provider.subscription_binary().is_some() {
        anyhow::bail!(
            "Флаг --pure-models запрещает сторонние CLI-оболочки ({:?}). Выберите локальную модель или прямой API (например --provider gemini/anthropic/openai/openrouter), либо уберите --pure-models.",
            cfg.provider
        );
    }
    if matches!(cfg.routing_policy, RoutingPolicy::LocalOnly) && !local {
        anyhow::bail!(
            "Политика маршрутизации local_only запрещает удалённый провайдер {:?}",
            cfg.provider
        );
    }
    if matches!(cfg.routing_policy, RoutingPolicy::CloudOnly) && local {
        anyhow::bail!(
            "Политика маршрутизации cloud_only запрещает локальный провайдер {:?}",
            cfg.provider
        );
    }
    let outcome_stats = load_outcome_stats(&data_dir);
    let routing_explanation = ProjectIntelligenceIndex::load_or_build(&guard, Some(&data_dir))
        .ok()
        .and_then(|intel| {
            let profile = analyze_task_profile(
                &cfg.task,
                Some(&intel),
                matches!(cfg.routing_policy, RoutingPolicy::LocalOnly),
            );
            let hw = HardwareBudget {
                available_ram_mib: read_linux_mem_total_mib().unwrap_or(16_384),
                available_vram_mib: 0,
            };
            route_model(
                &profile,
                &candidates_from_capabilities(&probe_providers()),
                cfg.routing_policy,
                hw,
                Some(&outcome_stats),
            )
            .ok()
            .map(|d| d.explanation_ru)
        });
    limits.memory_data_dir = Some(data_dir.clone());
    let mut prior = Vec::new();
    if let Err(error) = memory::capture_introduction(&data_dir, &cfg.task) {
        eprintln!("KAIC: memory unavailable ({error:#})");
    }
    if local && let Err(error) = memory::enrich(&data_dir, &cfg.workspace, &cfg.task, &mut prior) {
        eprintln!("KAIC: memory unavailable ({error:#})");
    }
    let mut emit = |ev: AgentStreamEvent| {
        if ndjson {
            match ev {
                AgentStreamEvent::Event(e) => {
                    println!("{}", json!({ "type": "agent_event", "event": e }));
                }
                AgentStreamEvent::TextDelta(text) if local && !text.is_empty() => {
                    println!("{}", json!({"type": "text_delta", "text": text}));
                }
                AgentStreamEvent::Status(s) => {
                    eprintln!("[status] {s}");
                }
                _ => {}
            }
        } else if cfg.autonomous {
            match ev {
                AgentStreamEvent::Status(s) => eprintln!("[status] {s}"),
                AgentStreamEvent::Event(kaic_harness::agent::AgentEvent::Step {
                    step,
                    summary,
                    ..
                }) => eprintln!("[step {step}] {summary}"),
                AgentStreamEvent::Event(kaic_harness::agent::AgentEvent::ToolCall {
                    name,
                    args_summary,
                    ..
                }) => eprintln!("[call] {name} {args_summary}"),
                AgentStreamEvent::Event(kaic_harness::agent::AgentEvent::ToolResult {
                    name,
                    ok,
                    summary,
                    ..
                }) => eprintln!("[{}] {name}: {summary}", if ok { "ok" } else { "err" }),
                AgentStreamEvent::Event(kaic_harness::agent::AgentEvent::Blocked { reason }) => {
                    eprintln!("[blocked] {reason}")
                }
                AgentStreamEvent::Event(kaic_harness::agent::AgentEvent::Completed {
                    summary,
                    ..
                }) => eprintln!("[done] {summary}"),
                AgentStreamEvent::Subtask(st) => {
                    eprintln!("[subtask] {} ({}) → {}", st.title, st.role, st.status)
                }
                _ => {}
            }
        }
    };

    let result: anyhow::Result<AgentRunResult> = match cfg.provider {
        ProviderKind::LocalLlama => rt.block_on(async {
            let (models, _) = kaic_harness::catalog::discover_with_workspace(
                std::path::Path::new(kaic_harness::catalog::MODEL_ROOT),
                Some(&data_dir),
                Some(&cfg.workspace),
            );
            let model = if let Some(found) = models.iter().find(|m| {
                m.loadable()
                    && (m.alias() == cfg.model
                        || m.repo == cfg.model
                        || m.path.to_str() == Some(cfg.model.as_str())
                        || m.filename == cfg.model)
            }) {
                found.clone()
            } else if std::path::Path::new(&cfg.model).is_file() {
                kaic_harness::catalog::model_from_local_gguf(std::path::Path::new(&cfg.model))?
            } else {
                anyhow::bail!("Local model {} not found", cfg.model);
            };
            let min_ctx = if cfg.autonomous { 32_768 } else { 8_192 };
            let override_ctx = if kaic_harness::catalog::live_profile(&model.repo)
                .map(|p| p.context)
                .unwrap_or(4096)
                < min_ctx
            {
                min_ctx
            } else {
                0
            };
            let projector = if cfg.dynamic_interaction || cfg.vision || cfg.autonomous {
                kaic_harness::catalog::find_model_projector(&model.path)
            } else {
                None
            };
            let loading = std::time::Instant::now();
            let mut server = ManagedServer::start_with_projector_and_engine(
                &model,
                override_ctx,
                cfg.device,
                projector.as_deref(),
                cfg.local_engine,
                &cancel,
                |_| {},
            )
            .await?;
            if ndjson {
                println!(
                    "{}",
                    json!({"type":"model_ready", "startup_ms":loading.elapsed().as_millis(),
                           "context":server.profile.context})
                );
            }
            let mut backend = ManagedServerBackend::new(&mut server, model.alias().to_string());
            execute_or_resume_headless(&cfg, &mut backend, &prior, limits, &cancel, &mut emit).await
        }),
        ProviderKind::OllamaLocal => rt.block_on(async {
            let mut backend = OllamaBackend::new(&cfg.endpoint, cfg.model.clone(), 16_384)?
                .with_native_effort(validated_effort.clone());
            execute_or_resume_headless(&cfg, &mut backend, &prior, limits, &cancel, &mut emit).await
        }),
        ProviderKind::OpenAiCompat => rt.block_on(async {
            let auth = resolve_api_auth(
                ProviderKind::OpenAiCompat,
                cfg.endpoint.trim(),
                cfg.oauth_provider.as_deref(),
                Some(&data_dir),
            );
            let mut backend = OpenAiCompatBackend::new(
                cfg.endpoint.trim(),
                cfg.model.clone(),
                None,
                cfg.allow_external,
            )?
            .with_auth(auth)
            .with_native_effort(validated_effort.clone());
            execute_or_resume_headless(&cfg, &mut backend, &[], limits, &cancel, &mut emit).await
        }),
        ProviderKind::AnthropicApi => rt.block_on(async {
            let ep = if cfg.endpoint.trim().is_empty() {
                "https://api.anthropic.com"
            } else {
                cfg.endpoint.trim()
            };
            let auth = resolve_api_auth(
                ProviderKind::AnthropicApi,
                ep,
                cfg.oauth_provider.as_deref(),
                Some(&data_dir),
            );
            let mut backend = AnthropicApiBackend::new_with_auth(
                ep,
                cfg.model.clone(),
                auth,
                cfg.allow_external,
            )?
            .with_native_effort(validated_effort.clone());
            execute_or_resume_headless(&cfg, &mut backend, &[], limits, &cancel, &mut emit).await
        }),
        ProviderKind::GeminiApi => rt.block_on(async {
            let ep = if cfg.endpoint.trim().is_empty() {
                "https://generativelanguage.googleapis.com"
            } else {
                cfg.endpoint.trim()
            };
            let auth = resolve_api_auth(
                ProviderKind::GeminiApi,
                ep,
                cfg.oauth_provider.as_deref(),
                Some(&data_dir),
            );
            let mut backend =
                GeminiApiBackend::new(ep, cfg.model.clone(), auth, cfg.allow_external)?
                    .with_native_effort(validated_effort.clone());
            execute_or_resume_headless(&cfg, &mut backend, &[], limits, &cancel, &mut emit).await
        }),
        subscription => rt.block_on(async {
            let mut backend = CliModelBackend::new(
                subscription,
                Some(cfg.model.clone()),
                ReasoningEffort::Auto,
                cfg.workspace.clone(),
                cfg.allow_external,
            )?
            .with_native_effort(validated_effort.clone())
            .with_subscription_dir(&data_dir)
            .for_subscription();
            execute_or_resume_headless(&cfg, &mut backend, &[], limits, &cancel, &mut emit).await
        }),
    };

    let mut run = result?;
    if run.telemetry.routing_explanation.is_none() {
        run.telemetry.routing_explanation = routing_explanation;
    }
    let _ = record_routing_outcome(
        &data_dir,
        cfg.provider,
        &cfg.model,
        !run.blocked && !run.cancelled,
        run.telemetry.tool_calls_succeeded,
        run.telemetry.tool_calls_total,
        run.telemetry.total_duration_ms,
    );
    if local && let Err(error) = memory::record_verified_changes(&data_dir, &cfg.workspace, &run) {
        eprintln!("KAIC: memory unavailable ({error:#})");
    }
    if let Some(tel_path) = cfg.telemetry_out.as_deref() {
        storage::save_json(tel_path, &run.telemetry)?;
    }
    let elapsed_secs = start.elapsed().as_secs();
    if cfg.ndjson {
        println!(
            "{}",
            json!({
                "type": "final",
                "provider": cfg.provider,
                "model": cfg.model,
                "execution_mode": cfg.execution_mode,
                "native_reasoning_effort": validated_effort,
                "stop_reason": run.stop_reason,
                "paused": run.paused,
                "blocked": run.blocked,
                "cancelled": run.cancelled,
                "changed_files": run.changed_files,
                "verified_files": if run.blocked || run.cancelled { &[][..] } else { &verified_paths },
                "final_text": run.final_text,
                "seconds": start.elapsed().as_secs_f64(),
                "elapsed_formatted": format_elapsed_duration(elapsed_secs),
                "acceptance_report": run.acceptance_report,
                "multimodal_verdict": run.multimodal_verdict,
                "telemetry": run.telemetry,
            })
        );
    } else {
        println!("{}", run.final_text);
    }
    if run.paused {
        return Ok(4);
    }
    if run.cancelled {
        return Ok(3);
    }
    if run.blocked {
        return Ok(2);
    }
    if (cfg.evidence.is_some() || !cfg.expected_files.is_empty()) && run.unverified_subtasks > 0 {
        return Ok(2);
    }
    Ok(0)
}

fn read_linux_mem_total_mib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let content = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb / 1024);
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn run_doctor(as_json: bool) -> anyhow::Result<()> {
    let platform = kaic_harness::platform::platform_info();
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let ram_mib = read_linux_mem_total_mib();
    let caps = probe_providers();
    let os_input = kaic_harness::agent::probe_os_input_backends();
    let sandbox = probe_sandbox();
    let lsp_servers = probe_lsp_servers();
    let cwd = std::env::current_dir().ok();
    let ws_ok = cwd
        .as_deref()
        .is_some_and(|p| WorkspaceGuard::new(p).is_ok());
    let eng_profile = cwd.as_deref().map(detect_engineering_environment);
    let interop = describe_kirpich_interop_contracts();
    let cpu_topo = detect_cpu_topology();
    let cpu_tuning = autotune_cpu_profile(&cpu_topo, 2_610_000_000, true);
    let llama_server = caps
        .iter()
        .find(|c| c.provider == ProviderKind::LocalLlama)
        .and_then(|c| c.binary_path.clone());
    let rustingstrata_bin =
        kaic_harness::llama::find_rustingstrata_binary().map(|p| p.display().to_string());
    let qwen4_lora = {
        let p = std::path::Path::new(kaic_harness::catalog::MODEL_ROOT)
            .join("loras/qwen4-35b-a3b-multilingual-fix.gguf");
        p.is_file().then(|| p.display().to_string())
    };
    let nvrtc_available = std::path::Path::new("/opt/cuda/lib64/libnvrtc.so").is_file()
        || std::path::Path::new("/opt/cuda/lib64/libnvrtc.so.13").is_file()
        || std::path::Path::new("/opt/cuda/lib64/libnvrtc.so.12").is_file();

    let report = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "platform": platform,
        "cpu_threads": cpus,
        "ram_total_mib": ram_mib,
        "cpu_topology": cpu_topo,
        "cpu_tuning": cpu_tuning,
        "workspace": cwd.as_ref().map(|p| p.display().to_string()),
        "workspace_valid": ws_ok,
        "llama_server_path": llama_server,
        "local_engines": {
            "llama_server": llama_server.is_some(),
            "rustingstrata": rustingstrata_bin,
            "qwen4_multilingual_lora": qwen4_lora,
            "nvrtc_available": nvrtc_available,
        },
        "os_input": os_input,
        "sandbox": sandbox,
        "lsp_servers": lsp_servers,
        "engineering_profile": eng_profile,
        "interop_contracts": interop,
        "providers": caps,
        "effort_capabilities": {
            "codex_gpt_6_3_astra": resolve_model_effort_capabilities(ProviderKind::CodexCli, "gpt-6.3-astra"),
            "anthropic_claude_opus_4_6": resolve_model_effort_capabilities(ProviderKind::AnthropicApi, "claude-opus-4-6"),
            "openai_o3": resolve_model_effort_capabilities(ProviderKind::OpenAiCompat, "o3"),
        },
    });
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("KAIC Doctor v{}", env!("CARGO_PKG_VERSION"));
        println!(
            "  Платформа: {} / {} ({}) · verified_runtime={}",
            report["platform"]["os"],
            report["platform"]["arch"],
            report["platform"]["target_env"],
            report["platform"]["verified_runtime"]
        );
        println!("  Примечание: {}", report["platform"]["notes"]);
        println!(
            "  CPU потоков: {cpus} · RAM: {} МиБ",
            ram_mib.map_or_else(|| "н/д".into(), |m| m.to_string())
        );
        println!(
            "  OS-песочница: {:?} · bwrap={} · landlock={}",
            sandbox.active_isolation,
            sandbox.bwrap_path.as_deref().unwrap_or("нет"),
            sandbox
                .landlock_abi
                .map_or_else(|| "нет".into(), |v| format!("ABI v{v}"))
        );
        let found_lsp: Vec<String> = lsp_servers
            .iter()
            .filter(|s| s.available)
            .map(|s| format!("{}({})", s.language, s.program))
            .collect();
        println!(
            "  LSP-серверы: {}",
            if found_lsp.is_empty() {
                "не найдены".into()
            } else {
                found_lsp.join(", ")
            }
        );
        println!(
            "  llama-server: {}",
            llama_server.as_deref().unwrap_or("не найден")
        );
        println!("  Workspace допустим: {ws_ok}");
        for c in &caps {
            println!(
                "  - {:<14} available={:<5} local={:<5} ctx={} tools={}",
                c.label, c.available, c.is_local, c.context_window_tokens, c.tool_calling
            );
        }
    }
    Ok(())
}

fn run_skills_command(args: &[String], profile_override: Option<&str>) -> anyhow::Result<()> {
    let mut workspace: Option<PathBuf> = None;
    let mut desc = String::new();
    let mut as_json = false;
    let mut pos: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                workspace =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --workspace / -C")
                    })?));
            }
            "--desc" => {
                i += 1;
                desc = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing description after --desc"))?
                    .clone();
            }
            "--json" => as_json = true,
            other => pos.push(other.to_string()),
        }
        i += 1;
    }
    let ws = resolve_abs_workspace(workspace)?;
    let sub = pos.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" => {
            let entries = discover_all_skills(&ws);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else if entries.is_empty() {
                println!("Скиллы не найдены.");
            } else {
                for s in entries {
                    println!(
                        "{:<24} [{:<4}] ~{:>4} tok — {}",
                        s.id,
                        s.layer.badge(),
                        s.approx_tokens,
                        s.description
                    );
                }
            }
        }
        "match" => {
            let prompt = pos[1..].join(" ");
            anyhow::ensure!(
                !prompt.trim().is_empty(),
                "Usage: kaic skills match \"<prompt>\""
            );
            let matches = match_skills_for_prompt(&ws, &prompt, 5);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&matches)?);
            } else if matches.is_empty() {
                println!("Подходящие скиллы для запроса не найдены.");
            } else {
                for m in matches {
                    println!(
                        "{:<24} score={:<3} [{}] — {}",
                        m.entry.id,
                        m.score,
                        m.entry.layer.badge(),
                        m.reason
                    );
                }
            }
        }
        "new" => {
            let id = pos
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Usage: kaic skills new <id> [--desc \"...\"]"))?;
            let guard = WorkspaceGuard::new(&ws)?;
            let path = create_workspace_skill_template(&guard, id, &desc)?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "id": id, "path": path }))?
                );
            } else {
                println!("Создан скилл: {}", path.display());
            }
        }
        "install" => {
            let src = pos
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Usage: kaic skills install <path> [id]"))?;
            let override_id = pos.get(2).map(String::as_str);
            let (_base, data_dir) = kaic_hermes::resolve_base_and_profile_dir(profile_override)?;
            let id = kaic_harness::agent::install_skill_from_path(
                &data_dir.join("skills"),
                std::path::Path::new(src),
                override_id,
            )?;
            println!("Установлен скилл `{id}` в профиль.");
        }
        "uninstall" | "remove" | "rm" => {
            let id = pos
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Usage: kaic skills uninstall <id>"))?;
            let (_base, data_dir) = kaic_hermes::resolve_base_and_profile_dir(profile_override)?;
            let ok = kaic_harness::agent::delete_skill(&data_dir.join("skills"), id)?;
            println!("Удаление скилла `{id}`: {ok}");
        }
        "show" => {
            let id = pos
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Usage: kaic skills show <id>"))?;
            let (_base, data_dir) = kaic_hermes::resolve_base_and_profile_dir(profile_override)?;
            let content =
                kaic_harness::agent::read_skill_content_with_data_dir(&ws, Some(&data_dir), id)?;
            println!("{content}");
        }
        other => anyhow::bail!(
            "Неизвестная подкоманда `kaic skills {other}` (list|match|new|install|uninstall|show)"
        ),
    }
    Ok(())
}

fn run_quota_command(args: &[String], profile_override: Option<&str>) -> anyhow::Result<()> {
    let mut data_dir: Option<PathBuf> = None;
    let mut as_json = false;
    let mut reset = false;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--data-dir" => {
                i += 1;
                data_dir =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --data-dir")
                    })?));
            }
            "--json" => as_json = true,
            "--reset" => reset = true,
            other => anyhow::bail!("Unknown kaic quota argument: {other}"),
        }
        i += 1;
    }
    let dir = match data_dir {
        Some(p) => {
            std::fs::create_dir_all(&p)?;
            p
        }
        None => kaic_hermes::resolve_base_and_profile_dir(profile_override)?.1,
    };
    let mut ledger = QuotaSavingsLedger::load(&dir);
    if reset {
        ledger.reset_session();
        ledger.save(&dir)?;
    }
    if as_json {
        let out = json!({
            "reset": reset,
            "session_tokens_saved_scout": ledger.session_tokens_saved_scout,
            "session_tokens_saved_context": ledger.session_tokens_saved_context,
            "session_total_saved_tokens": ledger.session_total_saved_tokens(),
            "session_cloud_calls_avoided": ledger.session_cloud_calls_avoided,
            "session_local_steps": ledger.session_local_steps,
            "session_cloud_steps": ledger.session_cloud_steps,
            "estimated_usd_saved_session": ledger.estimated_usd_saved(),
            "lifetime_tokens_saved": ledger.lifetime_tokens_saved,
            "lifetime_cloud_calls_avoided": ledger.lifetime_cloud_calls_avoided,
            "estimated_usd_saved_lifetime": ledger.estimated_lifetime_usd_saved(),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!(
            "Quota-Saver: сессия ~{} ток. (scout={}, ctx={}, est. ${:.4}) · пропущено вызовов={} · local/cloud={}/{} · всего ~{} ток. (est. ${:.4})",
            ledger.session_total_saved_tokens(),
            ledger.session_tokens_saved_scout,
            ledger.session_tokens_saved_context,
            ledger.estimated_usd_saved(),
            ledger.session_cloud_calls_avoided,
            ledger.session_local_steps,
            ledger.session_cloud_steps,
            ledger.lifetime_tokens_saved,
            ledger.estimated_lifetime_usd_saved()
        );
    }
    Ok(())
}

fn run_interactive_cli_command(
    binary_name: &str,
    args: &[&str],
    install_hint: &str,
) -> anyhow::Result<()> {
    let bin = find_in_path(binary_name)
        .ok_or_else(|| anyhow::anyhow!("CLI `{binary_name}` не найден в PATH. {install_hint}"))?;
    let mut command = if matches!(binary_name, "codex" | "agy") {
        anyhow::ensure!(
            bin.is_absolute(),
            "Требуется абсолютный путь к официальному CLI"
        );
        let provider = if binary_name == "codex" {
            ProviderKind::CodexCli
        } else {
            ProviderKind::AgyCli
        };
        let mut login = kaic_harness::agent::subscriptions::login_command(provider, &bin);
        login.current_dir("/");
        for key in [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XAUTHORITY",
            "TERM",
            "COLORTERM",
        ] {
            if let Some(value) = std::env::var_os(key) {
                login.env(key, value);
            }
        }
        login
    } else {
        std::process::Command::new(bin)
    };
    let status = command
        .args(args)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status()?;
    if !status.success() {
        anyhow::bail!(
            "Команда `{binary_name} {}` завершилась с кодом {:?}",
            args.join(" "),
            status.code()
        );
    }
    Ok(())
}

fn run_auth_command_with_dir(data_dir: &std::path::Path, args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    match sub {
        "help" | "--help" | "-h" => {
            println!("Использование (в стиле Hermes Agent, строго официальные протоколы):");
            println!(
                "  kaic subscriptions connect go                      — скрытый ввод ключа Go"
            );
            println!("  kaic subscriptions [status|usage|models] [go|codex|agy]");
            println!(
                "  kaic auth [status|list] [--json]                    — статус локальных GGUF, API, Vertex ADC и подписок"
            );
            println!(
                "  kaic auth add <provider> [flags|secret]             — алиас подключения (openrouter/vertex/codex/claude/agy/API)"
            );
            println!(
                "  kaic auth openrouter [--no-browser] [--timeout s]   — официальный вход OpenRouter OAuth PKCE"
            );
            println!(
                "  kaic auth oauth <provider|custom> [flags]           — нативный OAuth 2.0 (PKCE / Device Code / OIDC Discovery)"
            );
            println!(
                "    флаги: --client-id <id> [--client-secret <s>] [--auth-url <u>] [--token-url <u>]"
            );
            println!("           [--device-url <u>] [--issuer <u>] [--scope <s>] [--endpoint <u>]");
            println!(
                "           [--api-kind openai|anthropic|gemini] [--device|--pkce] [--basic-auth] [--no-browser] [--timeout s]"
            );
            println!(
                "  kaic auth refresh <provider>                        — обновить OAuth-токен через refresh_token"
            );
            println!(
                "  kaic auth revoke <provider>                         — удалить локальный OAuth-токен"
            );
            println!(
                "  kaic auth test <provider> [--endpoint <u>] [--json] — проверить авторизацию API/OAuth (GET /models)"
            );
            println!(
                "  kaic auth vertex [--project id] [--location loc] [--no-login] — Google Cloud Vertex AI OAuth (ADC)"
            );
            println!(
                "  kaic auth codex [--device-auth]                     — официальный вход в подписку ChatGPT (codex login)"
            );
            println!(
                "  kaic auth claude                                    — официальный вход в подписку Claude (claude auth login)"
            );
            println!(
                "  kaic auth agy [--no-browser]                        — официальный вход в подписку Gemini (agy login)"
            );
            println!(
                "  kaic auth logout <codex|claude|agy>                 — выход из подписки через официальный CLI"
            );
            println!(
                "  kaic auth key <provider|ENV> <secret>               — сохранить API-ключ в приватный .env (0600)"
            );
            println!(
                "  kaic auth clear <provider|ENV>                      — удалить API-ключ из приватного .env"
            );
            Ok(())
        }
        "status" | "list" | "--json" => {
            let as_json = args.iter().any(|a| a == "--json");
            let cwd = std::env::current_dir().ok();
            let (gguf_models, _) = kaic_harness::catalog::discover_with_workspace(
                std::path::Path::new(kaic_harness::catalog::MODEL_ROOT),
                Some(data_dir),
                cwd.as_deref(),
            );
            let local_gguf_count = gguf_models
                .iter()
                .filter(|m| m.loadable() && m.kind() == kaic_harness::catalog::ModelKind::Text)
                .count();
            let direct_apis: Vec<_> = CLOUD_PROVIDERS
                .iter()
                .map(|preset| {
                    let configured = resolve_preset_api_key(preset, Some(data_dir)).is_some();
                    json!({
                        "id": preset.id,
                        "label": preset.label,
                        "env_var": preset.env_var,
                        "endpoint": preset.base_url,
                        "configured": configured,
                        "supports_oauth_pkce": preset.id == "openrouter",
                    })
                })
                .collect();
            let gcloud_installed = find_in_path("gcloud").is_some();
            let vertex_cfg = resolve_vertex_config(Some(data_dir));
            let vertex_endpoint = resolve_vertex_endpoint(Some(data_dir));
            let vertex_configured = vertex_endpoint.is_some()
                && (gcloud_installed
                    || std::env::var_os("VERTEX_AI_ACCESS_TOKEN").is_some()
                    || std::env::var_os("GOOGLE_CLOUD_ACCESS_TOKEN").is_some());
            let sub_rows: Vec<_> = [
                ("ChatGPT (Codex)", ProviderKind::CodexCli, false),
                ("Claude (Pro/Max)", ProviderKind::ClaudeCli, false),
                ("Gemini (Antigravity)", ProviderKind::AgyCli, true),
            ]
            .into_iter()
            .map(|(label, kind, adds_cli_system_prompt)| {
                let st = probe_subscription_auth_status(kind);
                (label, adds_cli_system_prompt, st)
            })
            .collect();
            let oauth_statuses = list_oauth_statuses(data_dir);
            if as_json {
                let subscriptions: Vec<_> = sub_rows
                    .iter()
                    .map(|(label, adds_cli_system_prompt, st)| {
                        json!({
                            "id": st.id,
                            "label": label,
                            "binary": st.binary,
                            "installed": st.installed,
                            "authenticated": st.authenticated,
                            "summary_ru": st.summary_ru,
                            "login_command": st.login_command,
                            "adds_cli_system_prompt": adds_cli_system_prompt,
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "local_gguf_models": local_gguf_count,
                        "direct_apis": direct_apis,
                        "oauth_providers": oauth_statuses,
                        "vertex_ai": {
                            "gcloud_installed": gcloud_installed,
                            "project": vertex_cfg.as_ref().map(|(p, _)| p),
                            "location": vertex_cfg.as_ref().map(|(_, l)| l),
                            "endpoint": vertex_endpoint,
                            "configured": vertex_configured,
                        },
                        "subscriptions": subscriptions,
                    }))?
                );
            } else {
                println!("1. Чистые прямые модели (0% стороннего harness):");
                println!("  Локальные GGUF: {local_gguf_count}");
                let v_mark = if vertex_configured { "✓" } else { "·" };
                let v_hint = match (&vertex_cfg, gcloud_installed) {
                    (Some((p, l)), true) => format!("{p} / {l} (ADC готов)"),
                    (Some((p, l)), false) => {
                        format!("{p} / {l} · установите gcloud для OAuth ADC")
                    }
                    (None, _) => "kaic auth vertex --project <GCP_PROJECT_ID>".into(),
                };
                println!(
                    "  {v_mark} {:18} ({:20}) — {v_hint}",
                    "Google Vertex AI", "vertex"
                );
                for preset in CLOUD_PROVIDERS {
                    let configured = resolve_preset_api_key(preset, Some(data_dir)).is_some();
                    let mark = if configured { "✓" } else { "·" };
                    let hint = if configured {
                        "ключ задан"
                    } else if preset.id == "opencode-go" {
                        "kaic subscriptions connect go"
                    } else if preset.id == "openrouter" {
                        "kaic auth openrouter"
                    } else {
                        "kaic auth key <id> <secret>"
                    };
                    println!("  {mark} {:18} ({:20}) — {hint}", preset.label, preset.id);
                }
                println!("\n2. OAuth 2.0 (нативный, 0 секретов в выводе):");
                for st in &oauth_statuses {
                    let mark = if st.connected && !st.is_expired {
                        "✓"
                    } else if st.connected && st.is_expired {
                        "!"
                    } else {
                        "·"
                    };
                    let state = if st.connected && st.is_expired {
                        "истёк".to_string()
                    } else if st.connected {
                        if st.has_refresh_token {
                            "подключён (refresh готов)".to_string()
                        } else {
                            "подключён".to_string()
                        }
                    } else if st.configured_client {
                        format!("клиент настроен · kaic auth oauth {}", st.provider_id)
                    } else {
                        format!("kaic auth oauth {} --client-id <ID>", st.provider_id)
                    };
                    println!(
                        "  {mark} {:18} ({:14}) — {state} [{}]",
                        st.label, st.provider_id, st.storage
                    );
                }
                println!("\n3. Подписки через официальные CLI:");
                for (label, adds_cli_system_prompt, st) in &sub_rows {
                    let mark = match (st.installed, st.authenticated) {
                        (true, Some(true)) => "✓",
                        (true, Some(false)) => "!",
                        (true, None) => "?",
                        (false, _) => "✗",
                    };
                    let note = if *adds_cli_system_prompt && st.installed {
                        " · CLI добавляет свой системный контекст (~33K)"
                    } else {
                        ""
                    };
                    println!("  {mark} {:22} — {}{note}", label, st.summary_ru);
                }
            }
            Ok(())
        }
        "add" => {
            let target = args.get(1).ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic auth add <provider> [flags|secret]")
            })?;
            kaic_subscriptions::reject_legacy_go_key(target)?;
            let rest = &args[2..];
            match target.to_ascii_lowercase().as_str() {
                "openrouter" | "or" => {
                    let mut fwd = vec!["openrouter".to_string()];
                    let mut i = 0usize;
                    while i < rest.len() {
                        match rest[i].as_str() {
                            "--type" => {
                                i += 1;
                                let ty = rest.get(i).map(String::as_str).unwrap_or("");
                                if !ty.eq_ignore_ascii_case("oauth") {
                                    anyhow::bail!(
                                        "Поддерживается `--type oauth` (или передайте ключ через `kaic auth key openrouter <secret>`)."
                                    );
                                }
                            }
                            other => fwd.push(other.to_string()),
                        }
                        i += 1;
                    }
                    run_auth_command_with_dir(data_dir, &fwd)
                }
                "codex" | "chatgpt" | "openai-sub" => {
                    let mut fwd = vec!["codex".to_string()];
                    fwd.extend_from_slice(rest);
                    run_auth_command_with_dir(data_dir, &fwd)
                }
                "claude" | "claude_cli" | "anthropic-sub" => {
                    let mut fwd = vec!["claude".to_string()];
                    fwd.extend_from_slice(rest);
                    run_auth_command_with_dir(data_dir, &fwd)
                }
                "agy" | "antigravity" | "google-sub" => {
                    let mut fwd = vec!["agy".to_string()];
                    fwd.extend_from_slice(rest);
                    run_auth_command_with_dir(data_dir, &fwd)
                }
                "oauth" => {
                    let mut fwd = vec!["oauth".to_string()];
                    fwd.extend_from_slice(rest);
                    run_auth_command_with_dir(data_dir, &fwd)
                }
                "google" | "gemini-oauth" | "github" | "github-models" | "huggingface" | "hf" => {
                    let mut fwd = vec!["oauth".to_string(), target.to_string()];
                    fwd.extend_from_slice(rest);
                    run_auth_command_with_dir(data_dir, &fwd)
                }
                "vertex" | "vertex-ai" | "vertex_ai" | "gcp" => {
                    let mut fwd = vec!["vertex".to_string()];
                    fwd.extend_from_slice(rest);
                    run_auth_command_with_dir(data_dir, &fwd)
                }
                other => {
                    if let Some(secret) = rest.first() {
                        let fwd = vec!["key".to_string(), other.to_string(), secret.clone()];
                        run_auth_command_with_dir(data_dir, &fwd)
                    } else {
                        anyhow::bail!(
                            "Для `{other}` укажите секрет: `kaic auth key {other} <secret>`"
                        )
                    }
                }
            }
        }
        "codex" | "chatgpt" | "openai-sub" => {
            let device_auth = args.iter().skip(1).any(|a| a == "--device-auth");
            let cmd_args: &[&str] = if device_auth {
                &["login", "--device-auth"]
            } else {
                &["login"]
            };
            run_interactive_cli_command(
                "codex",
                cmd_args,
                "Установите официальный `@openai/codex` CLI.",
            )?;
            let st = probe_subscription_auth_status(ProviderKind::CodexCli);
            println!("ChatGPT (Codex): {}", st.summary_ru);
            Ok(())
        }
        "claude" | "claude_cli" | "anthropic-sub" => {
            run_interactive_cli_command(
                "claude",
                &["auth", "login"],
                "Установите официальный Claude Code CLI.",
            )?;
            let st = probe_subscription_auth_status(ProviderKind::ClaudeCli);
            println!("Claude (Pro/Max): {}", st.summary_ru);
            Ok(())
        }
        "agy" | "antigravity" | "google-sub" => {
            let no_browser = args.iter().skip(1).any(|a| a == "--no-browser");
            let cmd_args: &[&str] = if no_browser {
                &["login", "--no-browser"]
            } else {
                &["login"]
            };
            run_interactive_cli_command(
                "agy",
                cmd_args,
                "Установите официальный Antigravity CLI (`agy`).",
            )?;
            let st = probe_subscription_auth_status(ProviderKind::AgyCli);
            println!("Gemini (Antigravity): {}", st.summary_ru);
            Ok(())
        }
        "oauth" => {
            let target = args.get(1).ok_or_else(|| {
                anyhow::anyhow!(
                    "Использование: kaic auth oauth <openrouter|google|github|huggingface|custom> [--client-id <id> ...]"
                )
            })?;
            let mut client_id: Option<String> = None;
            let mut client_secret: Option<String> = None;
            let mut auth_url: Option<String> = None;
            let mut token_url: Option<String> = None;
            let mut device_url: Option<String> = None;
            let mut issuer_url: Option<String> = None;
            let mut scopes: Vec<String> = Vec::new();
            let mut endpoint: Option<String> = None;
            let mut api_kind_opt: Option<ProviderKind> = None;
            let mut force_device = false;
            let mut force_pkce = false;
            let mut basic_auth = false;
            let mut open_browser = true;
            let mut timeout_secs = 180u64;
            let mut i = 2usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--client-id" => {
                        i += 1;
                        client_id = Some(
                            args.get(i)
                                .ok_or_else(|| {
                                    anyhow::anyhow!("Укажите значение после --client-id")
                                })?
                                .clone(),
                        );
                    }
                    "--client-secret" => {
                        i += 1;
                        client_secret = Some(
                            args.get(i)
                                .ok_or_else(|| {
                                    anyhow::anyhow!("Укажите значение после --client-secret")
                                })?
                                .clone(),
                        );
                    }
                    "--auth-url" => {
                        i += 1;
                        auth_url = Some(
                            args.get(i)
                                .ok_or_else(|| anyhow::anyhow!("Укажите URL после --auth-url"))?
                                .clone(),
                        );
                    }
                    "--token-url" => {
                        i += 1;
                        token_url = Some(
                            args.get(i)
                                .ok_or_else(|| anyhow::anyhow!("Укажите URL после --token-url"))?
                                .clone(),
                        );
                    }
                    "--device-url" => {
                        i += 1;
                        device_url = Some(
                            args.get(i)
                                .ok_or_else(|| anyhow::anyhow!("Укажите URL после --device-url"))?
                                .clone(),
                        );
                    }
                    "--issuer" => {
                        i += 1;
                        issuer_url = Some(
                            args.get(i)
                                .ok_or_else(|| anyhow::anyhow!("Укажите URL после --issuer"))?
                                .clone(),
                        );
                    }
                    "--scope" => {
                        i += 1;
                        let s = args
                            .get(i)
                            .ok_or_else(|| anyhow::anyhow!("Укажите scope после --scope"))?;
                        scopes.extend(
                            s.split_whitespace()
                                .filter(|part| !part.is_empty())
                                .map(str::to_string),
                        );
                    }
                    "--endpoint" => {
                        i += 1;
                        endpoint = Some(
                            args.get(i)
                                .ok_or_else(|| anyhow::anyhow!("Укажите URL после --endpoint"))?
                                .clone(),
                        );
                    }
                    "--api-kind" => {
                        i += 1;
                        let raw = args.get(i).ok_or_else(|| {
                            anyhow::anyhow!("Укажите openai|anthropic|gemini после --api-kind")
                        })?;
                        api_kind_opt = Some(match raw.trim().to_ascii_lowercase().as_str() {
                            "openai" | "openai-compat" | "openai_compat" => {
                                ProviderKind::OpenAiCompat
                            }
                            "anthropic" | "anthropic-api" | "anthropic_api" => {
                                ProviderKind::AnthropicApi
                            }
                            "gemini" | "gemini-native" | "gemini_api" => ProviderKind::GeminiApi,
                            other => anyhow::bail!(
                                "Некорректный --api-kind: `{other}` (openai|anthropic|gemini)"
                            ),
                        });
                    }
                    "--device" => force_device = true,
                    "--pkce" => force_pkce = true,
                    "--basic-auth" => basic_auth = true,
                    "--no-browser" => open_browser = false,
                    "--timeout" => {
                        i += 1;
                        timeout_secs = args
                            .get(i)
                            .ok_or_else(|| anyhow::anyhow!("Укажите секунды после --timeout"))?
                            .parse::<u64>()
                            .map_err(|_| anyhow::anyhow!("Некорректный --timeout"))?;
                    }
                    other => anyhow::bail!("Неизвестный аргумент `kaic auth oauth`: {other}"),
                }
                i += 1;
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(async {
                let mut discovered = None;
                if let Some(ref iss) = issuer_url {
                    discovered = Some(discover_oidc_endpoints(iss).await?);
                }
                let preset = find_oauth_provider(target);
                let existing = load_oauth_client_config(data_dir, target);
                let mut cfg = if let Some(p) = preset {
                    let mut c = existing
                        .unwrap_or_else(|| OAuthClientConfig::from_preset(p, String::new(), None));
                    if let Some(cid) = client_id {
                        c.client_id = cid;
                    }
                    if let Some(cs) = client_secret {
                        c.client_secret = Some(cs);
                    }
                    c
                } else if let Some(mut c) = existing {
                    if let Some(cid) = client_id {
                        c.client_id = cid;
                    }
                    if let Some(cs) = client_secret {
                        c.client_secret = Some(cs);
                    }
                    c
                } else {
                    let disc_auth = discovered
                        .as_ref()
                        .map(|d| d.authorization_endpoint.clone());
                    let disc_tok = discovered.as_ref().map(|d| d.token_endpoint.clone());
                    let disc_dev = discovered
                        .as_ref()
                        .and_then(|d| d.device_authorization_endpoint.clone());
                    OAuthClientConfig {
                        provider_id: target.to_ascii_lowercase(),
                        client_id: client_id.ok_or_else(|| {
                            anyhow::anyhow!("Для `{target}` требуется --client-id <CLIENT_ID>")
                        })?,
                        client_secret,
                        authorize_url: auth_url.clone().or(disc_auth).ok_or_else(|| {
                            anyhow::anyhow!("Укажите --auth-url или --issuer для `{target}`")
                        })?,
                        token_url: token_url.clone().or(disc_tok).ok_or_else(|| {
                            anyhow::anyhow!("Укажите --token-url или --issuer для `{target}`")
                        })?,
                        device_authorization_url: device_url.clone().or(disc_dev),
                        scopes: if !scopes.is_empty() {
                            scopes.clone()
                        } else {
                            discovered
                                .as_ref()
                                .map(|d| d.scopes_supported.clone())
                                .unwrap_or_default()
                        },
                        api_kind: api_kind_opt.unwrap_or(ProviderKind::OpenAiCompat),
                        api_endpoint: endpoint
                            .clone()
                            .ok_or_else(|| anyhow::anyhow!("Укажите --endpoint для `{target}`"))?,
                        issuer_url: issuer_url.clone(),
                        use_basic_auth: basic_auth,
                    }
                };
                if let Some(d) = discovered {
                    if auth_url.is_none() {
                        cfg.authorize_url = d.authorization_endpoint;
                    }
                    if token_url.is_none() {
                        cfg.token_url = d.token_endpoint;
                    }
                    if device_url.is_none() && d.device_authorization_endpoint.is_some() {
                        cfg.device_authorization_url = d.device_authorization_endpoint;
                    }
                    cfg.issuer_url = Some(d.issuer);
                }
                if let Some(u) = auth_url {
                    cfg.authorize_url = u;
                }
                if let Some(u) = token_url {
                    cfg.token_url = u;
                }
                if let Some(u) = device_url {
                    cfg.device_authorization_url = Some(u);
                }
                if !scopes.is_empty() {
                    cfg.scopes = scopes;
                }
                if let Some(ep) = endpoint {
                    cfg.api_endpoint = ep;
                }
                if let Some(k) = api_kind_opt {
                    cfg.api_kind = k;
                }
                if basic_auth {
                    cfg.use_basic_auth = true;
                }
                save_oauth_client_config(data_dir, &cfg)?;

                let use_device = if force_device {
                    true
                } else if force_pkce {
                    false
                } else {
                    preset.is_some_and(|p| p.flow == OAuthFlowKind::DeviceCode)
                };
                let cancel = Cancel::default();
                let timeout = std::time::Duration::from_secs(timeout_secs.max(5));
                let tok = if use_device {
                    run_oauth_device_flow(data_dir, &cfg, timeout, &cancel, |ch| {
                        println!(
                            "Откройте {} и введите код: {}",
                            ch.verification_uri, ch.user_code
                        );
                        if let Some(ref full) = ch.verification_uri_complete {
                            println!("Прямая ссылка: {full}");
                        }
                    })
                    .await?
                } else {
                    run_oauth_pkce_flow(data_dir, &cfg, open_browser, timeout, &cancel, |url| {
                        println!(
                            "Откройте ссылку для авторизации OAuth PKCE ({}):",
                            cfg.provider_id
                        );
                        println!("{url}");
                    })
                    .await?
                };
                println!(
                    "OAuth «{}» подключён (refresh: {}, storage: oauth-tokens.json, chmod 0600).",
                    tok.provider_id,
                    if tok.refresh_token.is_some() {
                        "да"
                    } else {
                        "нет"
                    }
                );
                Ok(())
            })
        }
        "refresh" => {
            let target = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic auth refresh <provider>"))?;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let tok = rt.block_on(refresh_oauth_token(data_dir, target))?;
            println!(
                "OAuth-токен «{}» обновлён (expires_at_epoch: {:?}, refresh: {}).",
                tok.provider_id,
                tok.expires_at_epoch_secs,
                if tok.refresh_token.is_some() {
                    "да"
                } else {
                    "нет"
                }
            );
            Ok(())
        }
        "revoke" => {
            let target = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic auth revoke <provider>"))?;
            let removed = revoke_local_oauth_token(data_dir, target)?;
            if removed {
                println!("Локальный OAuth-токен «{target}» удалён.");
            } else {
                println!("Локальный OAuth-токен «{target}» не найден.");
            }
            Ok(())
        }
        "test" => {
            let target = args.get(1).ok_or_else(|| {
                anyhow::anyhow!(
                    "Использование: kaic auth test <provider> [--endpoint <url>] [--json]"
                )
            })?;
            let as_json = args.iter().any(|a| a == "--json");
            let mut endpoint_override: Option<String> = None;
            let mut i = 2usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--endpoint" => {
                        i += 1;
                        endpoint_override = Some(
                            args.get(i)
                                .ok_or_else(|| anyhow::anyhow!("Укажите URL после --endpoint"))?
                                .clone(),
                        );
                    }
                    "--json" => {}
                    other => anyhow::bail!("Неизвестный аргумент `kaic auth test`: {other}"),
                }
                i += 1;
            }
            let target_id = target.strip_prefix("oauth:").unwrap_or(target);
            let stored_oauth = load_oauth_token(data_dir, target_id);
            let (kind, default_ep) = if let Some(ref tok) = stored_oauth {
                (tok.api_kind, Some(tok.api_endpoint.clone()))
            } else {
                parse_model_provider(target, Some(data_dir)).or_else(|_| {
                    if let Some(preset) = find_oauth_provider(target_id) {
                        Ok((
                            preset.default_api_kind,
                            Some(preset.default_api_endpoint.to_string()),
                        ))
                    } else {
                        anyhow::bail!("Неизвестный провайдер `{target}`")
                    }
                })?
            };
            kaic_subscriptions::check_endpoint(
                default_ep.as_deref(),
                endpoint_override.as_deref().unwrap_or_default(),
            )?;
            let ep = endpoint_override.or(default_ep).unwrap_or_default();
            let explicit_oauth = target
                .strip_prefix("oauth:")
                .or_else(|| stored_oauth.as_ref().map(|_| target_id));
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let rep = rt.block_on(probe_api_backend_auth(
                kind,
                &ep,
                explicit_oauth,
                Some(data_dir),
                true,
            ))?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                println!(
                    "{} `{target}` [{}] — {}",
                    if rep.ok { "✓" } else { "✗" },
                    rep.auth_method,
                    rep.message
                );
            }
            if !rep.ok {
                std::process::exit(1);
            }
            Ok(())
        }
        "logout" => {
            let target = args.get(1).ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic auth logout <codex|claude|agy|oauth-provider>")
            })?;
            match target.to_ascii_lowercase().as_str() {
                "codex" | "chatgpt" => run_interactive_cli_command("codex", &["logout"], ""),
                "claude" | "claude_cli" => {
                    run_interactive_cli_command("claude", &["auth", "logout"], "")
                }
                "agy" | "antigravity" => run_interactive_cli_command("agy", &["logout"], ""),
                other => {
                    let removed = revoke_local_oauth_token(data_dir, other)?;
                    if removed {
                        println!("Локальный OAuth-токен «{other}» удалён.");
                    } else {
                        anyhow::bail!(
                            "Подписка/OAuth-токен `{other}` не найден (доступны: codex, claude, agy, либо сохранённый OAuth-провайдер)."
                        );
                    }
                    Ok(())
                }
            }
        }
        "vertex" | "vertex-ai" | "vertex_ai" | "gcp" => {
            let mut project: Option<String> = None;
            let mut location: Option<String> = None;
            let mut no_login = false;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--project" => {
                        i += 1;
                        project = Some(
                            args.get(i)
                                .ok_or_else(|| {
                                    anyhow::anyhow!("Укажите GCP project ID после --project")
                                })?
                                .clone(),
                        );
                    }
                    "--location" => {
                        i += 1;
                        location = Some(
                            args.get(i)
                                .ok_or_else(|| anyhow::anyhow!("Укажите регион после --location (например us-central1 или global)"))?
                                .clone(),
                        );
                    }
                    "--no-login" => no_login = true,
                    other => anyhow::bail!("Неизвестный аргумент `kaic auth vertex`: {other}"),
                }
                i += 1;
            }
            if let Some(proj) = project.as_deref() {
                let loc = location.as_deref().unwrap_or("us-central1");
                let _ = vertex_ai_endpoint_url(proj, loc)?;
                set_dotenv_key(data_dir, VERTEX_PROJECT_ENV, proj)?;
                set_dotenv_key(data_dir, VERTEX_LOCATION_ENV, loc)?;
            } else if let Some(loc) = location.as_deref() {
                let _ = vertex_ai_endpoint_url("valid-project", loc)?;
                set_dotenv_key(data_dir, VERTEX_LOCATION_ENV, loc)?;
            }
            if !no_login {
                run_interactive_cli_command(
                    "gcloud",
                    &["auth", "application-default", "login"],
                    "Установите Google Cloud CLI (`gcloud`) и повторите `kaic auth vertex`.",
                )?;
            }
            if let Some(ep) = resolve_vertex_endpoint(Some(data_dir)) {
                println!("Vertex AI настроен: {ep}");
                println!("Запуск: kaic --provider vertex --model google/gemini-2.5-pro");
            } else {
                println!(
                    "Укажите проект: kaic auth vertex --project <GCP_PROJECT_ID> [--location us-central1]"
                );
            }
            Ok(())
        }
        "openrouter" | "or" => {
            let mut open_browser = true;
            let mut timeout_secs = 180u64;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--no-browser" => open_browser = false,
                    "--timeout" => {
                        i += 1;
                        timeout_secs = args
                            .get(i)
                            .ok_or_else(|| anyhow::anyhow!("Укажите секунды после --timeout"))?
                            .parse::<u64>()
                            .map_err(|_| anyhow::anyhow!("Некорректный --timeout"))?;
                    }
                    other => anyhow::bail!("Неизвестный аргумент `kaic auth openrouter`: {other}"),
                }
                i += 1;
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(run_openrouter_oauth_pkce(
                data_dir,
                None,
                None,
                open_browser,
                std::time::Duration::from_secs(timeout_secs.max(5)),
                |auth_url| {
                    println!("Откройте ссылку для авторизации OpenRouter OAuth PKCE:");
                    println!("{auth_url}");
                },
            ))?;
            println!(
                "OpenRouter подключён через OAuth PKCE: OPENROUTER_API_KEY сохранён в приватный .env (chmod 0600)."
            );
            Ok(())
        }
        "pool" => {
            let action = args.get(1).map(String::as_str).unwrap_or("list");
            match action {
                "list" | "ls" => {
                    let counts = kaic_harness::agent::list_pooled_api_keys(data_dir);
                    if counts.is_empty() {
                        println!("Пул API-ключей пуст.");
                    } else {
                        for (env_name, n) in counts {
                            println!("  {env_name:<24} — {n} ключей");
                        }
                    }
                }
                "add" => {
                    let target = args.get(2).ok_or_else(|| {
                        anyhow::anyhow!("Использование: kaic auth pool add <provider|ENV> <secret>")
                    })?;
                    let secret = args.get(3).ok_or_else(|| {
                        anyhow::anyhow!("Использование: kaic auth pool add <provider|ENV> <secret>")
                    })?;
                    kaic_subscriptions::reject_legacy_go_key(target)?;
                    let slot = kaic_harness::agent::add_pooled_api_key(data_dir, target, secret)?;
                    println!("Ключ добавлен в слот {slot} (приватный .env, chmod 0600).");
                }
                "clear" => {
                    let target = args.get(2).ok_or_else(|| {
                        anyhow::anyhow!("Использование: kaic auth pool clear <provider|ENV>")
                    })?;
                    let removed = kaic_harness::agent::clear_pooled_api_keys(data_dir, target)?;
                    println!("Удалено ключей из пула `{target}`: {removed}");
                }
                other => {
                    anyhow::bail!("Неизвестное действие `kaic auth pool {other}` (list|add|clear)")
                }
            }
            Ok(())
        }
        "key" => {
            let target = args.get(1).ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic auth key <provider|ENV> <secret>")
            })?;
            let secret = args.get(2).ok_or_else(|| {
                anyhow::anyhow!("Использование: kaic auth key <provider|ENV> <secret>")
            })?;
            let env_name = find_cloud_provider(target)
                .map(|p| p.env_var)
                .unwrap_or(target.as_str());
            kaic_subscriptions::reject_legacy_go_key(target)?;
            set_dotenv_key(data_dir, env_name, secret)?;
            println!("Ключ {env_name} сохранён в приватный .env (chmod 0600).");
            Ok(())
        }
        "clear" | "rm" => {
            let target = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("Использование: kaic auth clear <provider|ENV>"))?;
            let env_name = find_cloud_provider(target)
                .map(|p| p.env_var)
                .unwrap_or(target.as_str());
            if find_cloud_provider(target).is_some_and(|p| p.id == "opencode-go") {
                anyhow::bail!("Для отключения Go выполните kaic subscriptions disconnect go")
            }
            let removed = remove_dotenv_key(data_dir, env_name)?;
            if removed {
                println!("Ключ {env_name} удалён из приватного .env.");
            } else {
                println!("Ключ {env_name} не найден в приватном .env.");
            }
            Ok(())
        }
        other => {
            anyhow::bail!("Неизвестная подкоманда `kaic auth {other}`. См. `kaic auth --help`.")
        }
    }
}

fn run_effort_command(args: &[String]) -> anyhow::Result<()> {
    let mut provider: Option<ProviderKind> = None;
    let mut model: Option<String> = None;
    let mut as_json = false;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--provider" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing value after --provider"))?;
                provider = Some(parse_model_provider(raw, None)?.0);
            }
            "--model" | "-m" => {
                i += 1;
                model = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing value after --model"))?
                        .clone(),
                );
            }
            "--json" => as_json = true,
            other => anyhow::bail!("Unknown kaic effort argument: {other}"),
        }
        i += 1;
    }
    let data_dir = storage::kaic_data_dir()?;
    let prefs: Option<kaic_harness::tui::TuiPrefs> =
        storage::load_json(&data_dir.join("tui-prefs.json")).ok();
    let eff_provider = provider
        .or_else(|| prefs.as_ref().and_then(|p| p.last_provider))
        .unwrap_or(ProviderKind::LocalLlama);
    let eff_model = model
        .or_else(|| prefs.as_ref().and_then(|p| p.last_model.clone()))
        .unwrap_or_else(|| "gemma26".into());

    if let Some(p) = prefs {
        kaic_harness::agent::seed_codex_models_cache(p.cached_codex_models);
        kaic_harness::agent::seed_claude_models_cache(p.cached_claude_models);
        kaic_harness::agent::seed_agy_models_cache(p.cached_agy_models);
    }

    let caps = resolve_model_effort_capabilities(eff_provider, &eff_model);
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "provider": eff_provider.short_label(),
                "model": eff_model,
                "configurable": caps.is_configurable(),
                "effort_capabilities": caps,
            }))?
        );
    } else if !caps.is_configurable() {
        println!(
            "{} / {}: модель не поддерживает настройку reasoning effort.",
            eff_provider.short_label(),
            eff_model
        );
    } else {
        println!(
            "{} / {} · уровни: [{}] · default={} · wire={} · source={}",
            eff_provider.short_label(),
            eff_model,
            caps.supported_levels.join(", "),
            caps.default_level.as_deref().unwrap_or("none"),
            caps.wire_parameter.as_deref().unwrap_or("none"),
            caps.source.label_ru()
        );
    }
    Ok(())
}

fn run_swarm_command(args: &[String]) -> anyhow::Result<()> {
    let mut workspace: Option<PathBuf> = None;
    let mut policy = RoutingPolicy::Balanced;
    let mut as_json = false;
    let mut role_efforts: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut pos: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                workspace =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --workspace / -C")
                    })?));
            }
            "--routing" => {
                i += 1;
                policy = RoutingPolicy::parse_str(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing policy after --routing"))?,
                )?;
            }
            "--role-effort" => {
                i += 1;
                let spec = args.get(i).ok_or_else(|| {
                    anyhow::anyhow!("Expected <role>=<level> after --role-effort")
                })?;
                let (role, level) = spec.split_once('=').ok_or_else(|| {
                    anyhow::anyhow!("Expected <role>=<level> after --role-effort, got `{spec}`")
                })?;
                role_efforts.insert(role.trim().to_string(), level.trim().to_string());
            }
            "--json" => as_json = true,
            other => pos.push(other.to_string()),
        }
        i += 1;
    }
    let ws = resolve_abs_workspace(workspace)?;
    let sub = pos.first().map(String::as_str).unwrap_or("");
    anyhow::ensure!(
        sub == "plan",
        "Usage: kaic swarm plan \"<task>\" [-C <dir>] [--routing <policy>] [--role-effort <role>=<level>] [--json]"
    );
    let task = pos[1..].join(" ");
    anyhow::ensure!(
        !task.trim().is_empty(),
        "Specify task after `kaic swarm plan`"
    );

    let guard = WorkspaceGuard::new(&ws)?;
    let intel = ProjectIntelligenceIndex::load_or_build(&guard, None).ok();
    let profile = analyze_task_profile(
        &task,
        intel.as_ref(),
        matches!(policy, RoutingPolicy::LocalOnly),
    );
    let caps = probe_providers();
    let mut candidates = candidates_from_capabilities(&caps);
    if candidates.is_empty() {
        candidates.push(ModelCandidate {
            provider: ProviderKind::LocalLlama,
            model_id: "local-default".into(),
            is_local: true,
            context_window_tokens: 16_384,
            tool_reliability_prior: 0.85,
            reasoning_strength: 0.75,
            cost_per_1k_in_usd: 0.0,
            cost_per_1k_out_usd: 0.0,
            expected_latency_ms: 800,
            required_ram_mib: 0,
            required_vram_mib: 0,
            supports_tools: true,
            supports_vision: false,
            available: true,
        });
    }
    let mut plan = plan_adaptive_execution(&task, &profile, intel.as_ref(), &candidates, policy);
    let warnings = apply_role_efforts(&mut plan, &role_efforts);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        for w in &warnings {
            eprintln!("WARN: {w}");
        }
        println!(
            "Swarm 3.0 DAG-план ({:?}): {}",
            plan.strategy, plan.rationale_ru
        );
        for a in &plan.assignments {
            let eff = a
                .reasoning_effort
                .as_deref()
                .map(|e| format!(" · effort={e}"))
                .unwrap_or_default();
            println!(
                "  - [{}] {} · {}:{}{eff} · deps={:?} · paths={:?}",
                a.role.label(),
                a.title,
                a.assigned_provider.short_label(),
                a.assigned_model,
                a.depends_on,
                a.owned_paths
            );
        }
    }
    Ok(())
}

fn infer_cli_provider_for_model(model: &str) -> ProviderKind {
    let m = model.trim().to_ascii_lowercase();
    if m.starts_with("claude-") || m == "claude" {
        ProviderKind::ClaudeCli
    } else if m.starts_with("gpt-")
        || m.starts_with("codex")
        || m.starts_with("o3")
        || m.starts_with("o4")
    {
        ProviderKind::CodexCli
    } else if m.starts_with("gemini-") {
        ProviderKind::AgyCli
    } else {
        ProviderKind::OllamaLocal
    }
}

fn run_arena_command(args: &[String]) -> anyhow::Result<()> {
    let mut workspace: Option<PathBuf> = None;
    let mut models_arg: Option<String> = None;
    let mut check_cmd: Option<String> = None;
    let mut allow_external = false;
    let mut as_json = false;
    let mut task_parts: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                workspace =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --workspace / -C")
                    })?));
            }
            "--models" => {
                i += 1;
                models_arg = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing list after --models"))?
                        .clone(),
                );
            }
            "--check" => {
                i += 1;
                check_cmd = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing command after --check"))?
                        .clone(),
                );
            }
            "--allow-external" => allow_external = true,
            "--json" => as_json = true,
            other => task_parts.push(other.to_string()),
        }
        i += 1;
    }
    let task = task_parts.join(" ");
    anyhow::ensure!(
        !task.trim().is_empty(),
        "Usage: kaic arena \"<task>\" --models <m1,m2> [-C <dir>] [--check \"<cmd>\"] [--allow-external] [--json]"
    );
    let raw_models = models_arg
        .ok_or_else(|| anyhow::anyhow!("Укажите не менее 1–2 моделей через `--models <m1,m2>`"))?;
    let ws = resolve_abs_workspace(workspace)?;
    let data_dir = storage::kaic_data_dir()?;

    let mut slots = Vec::new();
    for (idx, model_name) in raw_models
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .enumerate()
    {
        let prov = infer_cli_provider_for_model(model_name);
        let is_local = matches!(prov, ProviderKind::LocalLlama | ProviderKind::OllamaLocal);
        let backend: Box<dyn AgentModelBackend> = match prov {
            ProviderKind::OllamaLocal => Box::new(OllamaBackend::new(
                "http://127.0.0.1:11434",
                model_name.to_string(),
                16_384,
            )?),
            ProviderKind::AnthropicApi => {
                let auth = resolve_api_auth(
                    ProviderKind::AnthropicApi,
                    "https://api.anthropic.com",
                    None,
                    Some(&data_dir),
                );
                Box::new(AnthropicApiBackend::new_with_auth(
                    "https://api.anthropic.com",
                    model_name.to_string(),
                    auth,
                    allow_external,
                )?)
            }
            ProviderKind::GeminiApi => {
                let auth = resolve_api_auth(
                    ProviderKind::GeminiApi,
                    "https://generativelanguage.googleapis.com",
                    None,
                    Some(&data_dir),
                );
                Box::new(GeminiApiBackend::new(
                    "https://generativelanguage.googleapis.com",
                    model_name.to_string(),
                    auth,
                    allow_external,
                )?)
            }
            ProviderKind::CodexCli | ProviderKind::ClaudeCli | ProviderKind::AgyCli => {
                anyhow::ensure!(
                    allow_external,
                    "Внешняя модель «{model_name}» требует флаг `--allow-external`"
                );
                Box::new(
                    CliModelBackend::new(
                        prov,
                        normalize_cli_model_arg(prov, model_name),
                        ReasoningEffort::Auto,
                        ws.clone(),
                        allow_external,
                    )?
                    .with_subscription_dir(&data_dir)
                    .for_subscription(),
                )
            }
            ProviderKind::OpenAiCompat => {
                let auth = resolve_api_auth(
                    ProviderKind::OpenAiCompat,
                    "https://api.openai.com/v1",
                    None,
                    Some(&data_dir),
                );
                Box::new(
                    OpenAiCompatBackend::new(
                        "https://api.openai.com/v1",
                        model_name.to_string(),
                        None,
                        allow_external,
                    )?
                    .with_auth(auth),
                )
            }
            ProviderKind::LocalLlama => anyhow::bail!("Используйте Ollama для `kaic arena`"),
        };
        slots.push(ArenaBackendSlot {
            spec: ArenaCandidateSpec {
                id: format!("cand-{}", idx + 1),
                label: model_name.to_string(),
                provider: prov,
                model: model_name.to_string(),
                endpoint: String::new(),
                model_size_b: if is_local { 3.0 } else { 70.0 },
                estimated_cost_per_1k_usd: if is_local { 0.0 } else { 0.006 },
            },
            backend,
        });
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let report = rt.block_on(run_arena(
        &ws,
        &task,
        check_cmd.as_deref(),
        slots,
        AgentLimits::default(),
        &Cancel::default(),
    ))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "Арена моделей ({:.1}s) — победитель: {}",
            report.elapsed_ms as f32 / 1000.0,
            report.winner_label.as_deref().unwrap_or("не выбран")
        );
        for c in &report.candidates {
            println!(
                "  - {} ({}) compiles={} tests={}/{} +{} -{} ({} ms)",
                c.label,
                c.candidate_id,
                c.compiles,
                c.tests_passed,
                c.tests_passed + c.tests_failed,
                c.diff_lines_added,
                c.diff_lines_removed,
                c.duration_ms
            );
        }
        println!("Обоснование: {}", report.arbitration_rationale);
    }
    Ok(())
}

fn run() -> anyhow::Result<i32> {
    let raw_args = std::env::args().skip(1).collect::<Vec<_>>();
    let (active_profile, args) = kaic_hermes::extract_global_profile(&raw_args)?;
    let profile_ref = active_profile.as_deref();
    match parse_cli(&args)? {
        KaicAction::Help => {
            print_help();
            Ok(0)
        }
        KaicAction::Version => {
            println!(
                "kaic {} (Kirpich AI Core Harness · Pure Rust)",
                env!("CARGO_PKG_VERSION")
            );
            Ok(0)
        }
        KaicAction::Doctor { json: as_json } => {
            run_doctor(as_json)?;
            Ok(0)
        }
        KaicAction::Providers { json: as_json } => {
            let mut caps = probe_providers();
            for cap in &mut caps {
                if cap.provider.subscription_binary().is_some() {
                    cap.execution_origin = ExecutionOrigin::KaicNativeAgent;
                    cap.approval_granularity = ApprovalGranularity::PerAction;
                    cap.streaming = false;
                    cap.notes = tr(
                        "Subscription model access through the installed CLI. KAIC runs workspace tools.",
                        "Доступ к модели по подписке через установленный CLI. Инструменты рабочей области выполняет KAIC.",
                    ).into();
                }
            }
            if as_json {
                println!("{}", serde_json::to_string_pretty(&caps)?);
            } else {
                for c in caps {
                    println!(
                        "{} [{}]\n  binary: {}",
                        tr(c.provider.label_en(), c.provider.label_ru()),
                        tr(
                            if c.available {
                                "available"
                            } else {
                                "unavailable"
                            },
                            c.status.label_ru()
                        ),
                        c.binary_path.as_deref().unwrap_or("not found"),
                    );
                }
            }
            Ok(0)
        }
        KaicAction::Models { json: as_json } => {
            let cwd = std::env::current_dir().ok();
            let data_dir = storage::kaic_data_dir()?;
            let (models, warnings) = kaic_harness::catalog::discover_with_workspace(
                std::path::Path::new(kaic_harness::catalog::MODEL_ROOT),
                Some(&data_dir),
                cwd.as_deref(),
            );
            for w in warnings {
                eprintln!("{w}");
            }
            if as_json {
                let items: Vec<_> = models
                    .iter()
                    .map(|m| {
                        let layout = kaic_harness::llama::inspect_gguf_layout(&m.path);
                        let arch = layout.as_ref().map(|l| l.architecture.as_str());
                        let lora = kaic_harness::catalog::find_model_lora(&m.path, arch)
                            .map(|p| p.display().to_string());
                        json!({
                            "alias": m.alias(),
                            "repo": m.repo,
                            "filename": m.filename,
                            "path": m.path,
                            "size": m.size,
                            "loadable": m.loadable(),
                            "supports_vision": m.supports_vision(),
                            "mmproj": kaic_harness::catalog::find_model_projector(&m.path).map(|p| p.display().to_string()),
                            "draft": kaic_harness::catalog::find_model_draft(&m.path).map(|p| p.display().to_string()),
                            "lora": lora,
                            "preferred_gpu_engine": "llama-cpp",
                            "effort_capabilities": resolve_model_effort_capabilities(ProviderKind::LocalLlama, m.alias()),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else {
                for m in &models {
                    println!("{} · {} ({})", m.alias(), m.filename, m.path.display());
                }
            }
            Ok(0)
        }
        KaicAction::Subscriptions(args) => {
            let (_, dir) = kaic_hermes::resolve_base_and_profile_dir(profile_ref)?;
            kaic_subscriptions::execute(&dir, &args)?;
            Ok(0)
        }
        KaicAction::Auth(args) => {
            let (_base, data_dir) = kaic_hermes::resolve_base_and_profile_dir(profile_ref)?;
            run_auth_command_with_dir(&data_dir, &args)?;
            Ok(0)
        }
        KaicAction::Setup(args) => {
            kaic_hermes::run_setup(&args, profile_ref)?;
            Ok(0)
        }
        KaicAction::Profile(args) => {
            kaic_hermes::run_profile(&args)?;
            Ok(0)
        }
        KaicAction::Cron(args) => {
            kaic_hermes::run_cron(&args, profile_ref)?;
            Ok(0)
        }
        KaicAction::Mcp(args) => {
            kaic_hermes::run_mcp(&args, profile_ref)?;
            Ok(0)
        }
        KaicAction::McpServe(args) => {
            kaic_hermes::run_mcp_serve(&args, profile_ref)?;
            Ok(0)
        }
        KaicAction::Gateway(args) => {
            kaic_hermes::run_gateway(&args, profile_ref)?;
            Ok(0)
        }
        KaicAction::Search(args) => {
            kaic_extensions::run_search(&args, profile_ref, false)?;
            Ok(0)
        }
        KaicAction::Auto(args) => {
            kaic_extensions::run_auto(&args, profile_ref)?;
            Ok(0)
        }
        KaicAction::Connector(args) => {
            kaic_extensions::run_connector(&args, profile_ref)?;
            Ok(0)
        }
        KaicAction::Plugin(args) => {
            kaic_extensions::run_plugin(&args, profile_ref)?;
            Ok(0)
        }
        KaicAction::Dynamic(args) => {
            kaic_extensions::run_dynamic(&args, profile_ref)?;
            Ok(0)
        }
        KaicAction::Effort(args) => {
            run_effort_command(&args)?;
            Ok(0)
        }
        KaicAction::ServeStatic {
            dir,
            port,
            log_file,
        } => {
            kaic_harness::agent::run_static_server_with_log(&dir, port, log_file.as_deref())?;
            Ok(0)
        }
        KaicAction::Run(cfg) => run_headless(cfg, profile_ref),
        KaicAction::Memory(args) => {
            let (_base, data_dir) = kaic_hermes::resolve_base_and_profile_dir(profile_ref)?;
            println!(
                "{}",
                memory::command(&data_dir, &std::env::current_dir()?, &args.join(" "))?
            );
            Ok(0)
        }
        KaicAction::Lsp(args) => {
            run_lsp_command(&args)?;
            Ok(0)
        }
        KaicAction::Intel(args) => {
            run_intel_command(&args)?;
            Ok(0)
        }
        KaicAction::Route(args) => {
            run_route_command(&args)?;
            Ok(0)
        }
        KaicAction::Env(args) => {
            run_env_command(&args)?;
            Ok(0)
        }
        KaicAction::BenchCpu(args) => {
            run_bench_cpu_command(&args)?;
            Ok(0)
        }
        KaicAction::Tx(args) => {
            run_tx_command(&args)?;
            Ok(0)
        }
        KaicAction::Skills(args) => {
            run_skills_command(&args, profile_ref)?;
            Ok(0)
        }
        KaicAction::Quota(args) => {
            run_quota_command(&args, profile_ref)?;
            Ok(0)
        }
        KaicAction::Swarm(args) => {
            run_swarm_command(&args)?;
            Ok(0)
        }
        KaicAction::Arena(args) => {
            run_arena_command(&args)?;
            Ok(0)
        }
        KaicAction::Telegram(args) => {
            kaic_telegram::run(&args)?;
            Ok(0)
        }
        KaicAction::Video(args) => {
            use kaic_harness::video;
            let guard = WorkspaceGuard::new(&std::env::current_dir()?)?;
            let cancel = Cancel::default();
            let result = match args.as_slice() {
                [command, file] if command == "inspect" => video::inspect(&guard, file, &cancel)?,
                [command, file] if command == "scenes" => video::scenes(&guard, file, &cancel)?,
                [command, plan, output] if command == "render" => {
                    video::render(video::prepare(&guard, plan, output)?, &cancel)?
                }
                [command, rest @ ..] if command == "cinema" => {
                    let (music, rest) = match rest {
                        [flag, track, rest @ ..] if flag == "--music" => {
                            (Some(track.as_str()), rest)
                        }
                        _ => (None, rest),
                    };
                    let [output, clips @ ..] = rest else {
                        anyhow::bail!("kaic video cinema [--music <track>] <output.mp4> <clip>...");
                    };
                    video::cinema(&guard, clips, music, output, &cancel)?
                }
                _ => anyhow::bail!(
                    "kaic video inspect <input> | kaic video scenes <input> | kaic video render <plan.json> <output.mp4> | kaic video cinema [--music <track>] <output.mp4> <clip>..."
                ),
            };
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(0)
        }
        KaicAction::Tui(cfg) => {
            let data = match cfg.data_dir {
                Some(p) => {
                    std::fs::create_dir_all(&p)?;
                    p
                }
                None => kaic_hermes::resolve_base_and_profile_dir(profile_ref)?.1,
            };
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
            kaic_harness::tui::run_harness_tui(TuiConfig {
                data_dir: data,
                workspace,
                provider: cfg.provider,
                model: cfg.model,
                endpoint: cfg.endpoint,
                policy: cfg.policy,
                exec_policy: cfg.exec_policy,
                allow_external: cfg.allow_external,
                pure_models_only: cfg.pure_models_only,
                allow_web: cfg.allow_web,
                dynamic_interaction: cfg.dynamic_interaction,
                resume_session: cfg.resume_session,
                color_override: cfg.no_color.then_some(ColorMode::Plain),
                theme_override: cfg.theme,
                logo_override: cfg.logo,
                device_override: cfg.device,
                explicit_model_cli: cfg.explicit_model_cli,
            })?;
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_providers_default_to_their_own_model_without_an_api_endpoint() {
        for (name, kind, model) in [
            ("codex_cli", ProviderKind::CodexCli, "codex-auto"),
            ("claude_cli", ProviderKind::ClaudeCli, "claude-auto"),
            ("agy", ProviderKind::AgyCli, "agy-auto"),
            ("antigravity", ProviderKind::AgyCli, "agy-auto"),
        ] {
            let args = ["--provider", name].map(str::to_string);
            let tui = parse_tui_args(&args).unwrap();
            let run = parse_run_args(&["Task", "--provider", name].map(str::to_string)).unwrap();
            assert_eq!(tui.provider, kind);
            assert_eq!(run.provider, kind);
            assert_eq!(tui.model, model);
            assert_eq!(run.model, model);
            assert!(tui.endpoint.is_empty() && run.endpoint.is_empty());
            assert!(!tui.allow_external && !run.allow_external);
        }
        let args = ["Task", "--provider", "claude", "--model", "claude-test"].map(str::to_string);
        let run = parse_run_args(&args).unwrap();
        assert_eq!(run.provider, ProviderKind::AnthropicApi);
        assert_eq!(run.endpoint, "https://api.anthropic.com");
    }

    #[test]
    fn cli_parses_native_gemini_github_huggingface_and_oauth_providers() {
        let g = parse_run_args(
            &["T", "--provider", "gemini-native", "-m", "gemini-2.5-pro"].map(str::to_string),
        )
        .unwrap();
        assert_eq!(g.provider, ProviderKind::GeminiApi);
        assert_eq!(g.endpoint, "https://generativelanguage.googleapis.com");
        assert!(g.oauth_provider.is_none());

        let gh = parse_run_args(&["T", "--provider", "github", "-m", "gpt-4o"].map(str::to_string))
            .unwrap();
        assert_eq!(gh.provider, ProviderKind::OpenAiCompat);
        assert_eq!(gh.endpoint, "https://models.github.ai/inference");

        let hf = parse_run_args(&["T", "--provider", "hf", "-m", "meta/llama"].map(str::to_string))
            .unwrap();
        assert_eq!(hf.provider, ProviderKind::OpenAiCompat);
        assert_eq!(hf.endpoint, "https://router.huggingface.co/v1");

        let oa = parse_run_args(
            &["T", "--provider", "oauth:google", "-m", "gemini-3-pro"].map(str::to_string),
        )
        .unwrap();
        assert_eq!(oa.provider, ProviderKind::GeminiApi);
        assert_eq!(oa.oauth_provider.as_deref(), Some("google"));
        assert_eq!(oa.endpoint, "https://generativelanguage.googleapis.com");

        let auth_dir = tempfile::tempdir().unwrap();
        run_auth_command_with_dir(auth_dir.path(), &["status".into(), "--json".into()]).unwrap();
        run_auth_command_with_dir(auth_dir.path(), &["revoke".into(), "google".into()]).unwrap();
    }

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

    #[test]
    fn cli_parses_doctor_and_run_telemetry_flags() {
        assert!(matches!(
            parse_cli(&["doctor".into(), "--json".into()]).unwrap(),
            KaicAction::Doctor { json: true }
        ));
        let run = parse_run_args(&[
            "fix bug".into(),
            "--max-steps".into(),
            "7".into(),
            "--max-secs".into(),
            "90".into(),
            "--telemetry-out".into(),
            "tel.json".into(),
            "--audit-log".into(),
            "audit.jsonl".into(),
        ])
        .unwrap();
        assert_eq!(run.max_steps, Some(7));
        assert_eq!(run.max_secs, Some(90));
        assert_eq!(run.telemetry_out, Some(PathBuf::from("tel.json")));
        assert_eq!(run.audit_log, Some(PathBuf::from("audit.jsonl")));

        let run_stage2 = parse_run_args(&[
            "task".into(),
            "--sandbox".into(),
            "required".into(),
            "--allow-docs-fetch".into(),
            "--session-dir".into(),
            "/tmp/kaic-sessions".into(),
        ])
        .unwrap();
        assert_eq!(run_stage2.sandbox_mode, Some(SandboxMode::Required));
        assert!(run_stage2.allow_docs_fetch);
        assert_eq!(
            run_stage2.session_dir,
            Some(PathBuf::from("/tmp/kaic-sessions"))
        );
        assert!(matches!(
            parse_cli(&["lsp".into(), "diagnostics".into(), "src/lib.rs".into()]).unwrap(),
            KaicAction::Lsp(_)
        ));
        let run_stage3 = parse_run_args(&[
            "--mode".into(),
            "engineering".into(),
            "--routing".into(),
            "local".into(),
            "--checkpoint-dir".into(),
            "/tmp/kaic-cp".into(),
            "--resume-checkpoint".into(),
            "task-42".into(),
        ])
        .unwrap();
        assert_eq!(run_stage3.workflow_mode, Some(WorkflowMode::Engineering));
        assert_eq!(run_stage3.routing_policy, RoutingPolicy::LocalOnly);
        assert_eq!(run_stage3.resume_checkpoint.as_deref(), Some("task-42"));
        assert!(matches!(
            parse_cli(&["intel".into(), "summary".into()]).unwrap(),
            KaicAction::Intel(_)
        ));
        assert!(matches!(
            parse_cli(&["route".into(), "fix cargo error".into()]).unwrap(),
            KaicAction::Route(_)
        ));
        assert!(matches!(
            parse_cli(&["env".into(), "--json".into()]).unwrap(),
            KaicAction::Env(_)
        ));
        assert!(matches!(
            parse_cli(&["bench-cpu".into(), "--json".into()]).unwrap(),
            KaicAction::BenchCpu(_)
        ));
        assert!(matches!(
            parse_cli(&["tx".into(), "list".into(), "--json".into()]).unwrap(),
            KaicAction::Tx(_)
        ));
    }
}

fn resolve_abs_workspace(raw: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let p = match raw {
        Some(w) if w.is_absolute() => w,
        Some(w) => cwd.join(w),
        None => cwd,
    };
    Ok(p.canonicalize().unwrap_or(p))
}

fn run_intel_command(args: &[String]) -> anyhow::Result<()> {
    let mut workspace: Option<PathBuf> = None;
    let mut as_json = false;
    let mut pos: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                workspace =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --workspace")
                    })?));
            }
            "--json" => as_json = true,
            other => pos.push(other.to_string()),
        }
        i += 1;
    }
    let ws = resolve_abs_workspace(workspace)?;
    let guard = WorkspaceGuard::new(&ws)?;
    let data_dir = storage::kaic_data_dir()?;
    let idx = ProjectIntelligenceIndex::load_or_build(&guard, Some(&data_dir))?;
    let sub = pos.first().map(String::as_str).unwrap_or("summary");
    match sub {
        "summary" => {
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "summary": idx.summary_text(),
                        "build_system": idx.build_system,
                        "build_files": idx.build_files,
                        "files": idx.files.len(),
                        "dependencies": idx.dependencies.len(),
                        "test_links": idx.test_links.len(),
                        "git": idx.git,
                    }))?
                );
            } else {
                println!("{}", idx.summary_text());
            }
        }
        "retrieve" => {
            let q = pos.get(1..).unwrap_or(&[]).join(" ");
            anyhow::ensure!(
                !q.trim().is_empty(),
                "Укажите запрос после `kaic intel retrieve`"
            );
            let ret = idx.retrieve_focused_context(&q, 8, 4096);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&ret)?);
            } else {
                println!("{}", ret.framed_context);
            }
        }
        "impact" => {
            let paths = pos.get(1..).unwrap_or(&[]).to_vec();
            anyhow::ensure!(!paths.is_empty(), "Укажите пути после `kaic intel impact`");
            let rep = idx.analyze_change_impact(&paths);
            println!("{}", serde_json::to_string_pretty(&rep)?);
        }
        other => {
            anyhow::bail!("Неизвестная подкоманда `kaic intel {other}` (summary|retrieve|impact)")
        }
    }
    Ok(())
}

fn run_route_command(args: &[String]) -> anyhow::Result<()> {
    let mut workspace: Option<PathBuf> = None;
    let mut policy = RoutingPolicy::Balanced;
    let mut local_only = false;
    let mut as_json = false;
    let mut task_parts = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                workspace =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --workspace")
                    })?));
            }
            "--routing" => {
                i += 1;
                policy = RoutingPolicy::parse_str(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("Missing policy after --routing"))?,
                )?;
            }
            "--local-only" => local_only = true,
            "--json" => as_json = true,
            other => task_parts.push(other.to_string()),
        }
        i += 1;
    }
    let task = task_parts.join(" ");
    anyhow::ensure!(
        !task.trim().is_empty(),
        "Укажите описание задачи для `kaic route`"
    );
    let ws = resolve_abs_workspace(workspace)?;
    let guard = WorkspaceGuard::new(&ws)?;
    let data_dir = storage::kaic_data_dir()?;
    let idx = ProjectIntelligenceIndex::load_or_build(&guard, Some(&data_dir)).ok();
    let profile = analyze_task_profile(&task, idx.as_ref(), local_only);
    let caps = probe_providers();
    let cands = candidates_from_capabilities(&caps);
    let ram = read_linux_mem_total_mib().unwrap_or(16_384);
    let hw = HardwareBudget {
        available_ram_mib: ram,
        available_vram_mib: 0,
    };
    let stats = load_outcome_stats(&data_dir);
    let decision = route_model(&profile, &cands, policy, hw, Some(&stats))?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "profile": profile,
                "decision": decision,
            }))?
        );
    } else {
        println!("{}", decision.explanation_ru);
    }
    Ok(())
}

fn run_env_command(args: &[String]) -> anyhow::Result<()> {
    let mut workspace: Option<PathBuf> = None;
    let mut as_json = false;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                workspace =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --workspace")
                    })?));
            }
            "--json" => as_json = true,
            other => anyhow::bail!("Неизвестный аргумент `kaic env`: {other}"),
        }
        i += 1;
    }
    let ws = resolve_abs_workspace(workspace)?;
    let prof = detect_engineering_environment(&ws);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&prof)?);
    } else {
        println!("KAIC Engineering Environment ({})", prof.workspace);
        println!("  Сборочные системы: {:?}", prof.build_systems);
        println!("  Workflows: {:?}", prof.recommended_workflows);
        println!(
            "  Embedded ready: {} · OSdev ready: {}",
            prof.embedded_ready, prof.osdev_ready
        );
    }
    Ok(())
}

fn run_lsp_command(args: &[String]) -> anyhow::Result<()> {
    let mut workspace: Option<PathBuf> = None;
    let mut line: Option<usize> = None;
    let mut col: Option<usize> = None;
    let mut as_json = false;
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" | "-C" => {
                i += 1;
                workspace =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        anyhow::anyhow!("Missing path after --workspace")
                    })?));
            }
            "--line" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing value after --line"))?;
                line = Some(raw.parse::<usize>()?.max(1));
            }
            "--col" | "--character" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("Missing value after --col"))?;
                col = Some(raw.parse::<usize>()?.max(1));
            }
            "--json" => as_json = true,
            other => positional.push(other.to_string()),
        }
        i += 1;
    }
    if positional.len() < 2 {
        anyhow::bail!(
            "Использование: kaic lsp <diagnostics|definition|references|hover> <path> [--line N] [--col N] [-C workspace] [--json]"
        );
    }
    let action = LspAction::parse_str(&positional[0])?;
    let path = positional[1].clone();
    let ws = resolve_abs_workspace(workspace)?;
    let guard = WorkspaceGuard::new(&ws)?;
    let res = query_lsp(
        &guard,
        &LspQueryRequest {
            action,
            path: path.clone(),
            line,
            character: col,
            max_results: None,
            server_override: None,
        },
        &Cancel::default(),
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&res)?);
    } else {
        println!(
            "LSP {} ({}, v{}, sync={})",
            res.server_program, res.language_id, res.document_version, res.sync_mode
        );
        match action {
            LspAction::Diagnostics => {
                if res.diagnostics.is_empty() {
                    println!("  Диагностика: 0 проблем.");
                } else {
                    for d in &res.diagnostics {
                        let code = d
                            .code
                            .as_deref()
                            .map(|c| format!(" [{c}]"))
                            .unwrap_or_default();
                        println!(
                            "  {path}:{}:{} [{}]{code} {}",
                            d.line, d.character, d.severity, d.message
                        );
                    }
                }
            }
            LspAction::Definition | LspAction::References => {
                for loc in &res.locations {
                    println!("  {}:{}:{}", loc.path, loc.line, loc.character);
                }
            }
            LspAction::Hover => {
                println!(
                    "{}",
                    res.hover_text.as_deref().unwrap_or("(нет данных hover)")
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod stage6_cli_tests {
    use super::*;

    #[test]
    fn parse_run_args_supports_persistent_effort_and_budgets() {
        let args: Vec<String> = [
            "--provider",
            "openai",
            "--model",
            "o3",
            "--persistent",
            "--effort",
            "high",
            "--max-tokens-budget",
            "50000",
            "--max-model-calls-budget",
            "40",
            "проверь код",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed = parse_run_args(&args).expect("parse run args");
        assert_eq!(parsed.execution_mode, ExecutionMode::Persistent);
        assert_eq!(parsed.effort.as_deref(), Some("high"));
        assert_eq!(parsed.max_tokens_budget, Some(50_000));
        assert_eq!(parsed.max_model_calls_budget, Some(40));

        let bad_mode: Vec<String> = ["--execution-mode", "24h", "task"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(parse_run_args(&bad_mode).is_err());
    }

    #[test]
    fn auth_cli_supports_vertex_config_and_hermes_style_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let args: Vec<String> = [
            "add",
            "vertex",
            "--project",
            "kaic-demo-proj",
            "--location",
            "global",
            "--no-login",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        run_auth_command_with_dir(dir.path(), &args).unwrap();
        assert_eq!(
            resolve_vertex_endpoint(Some(dir.path())).as_deref(),
            Some(
                "https://aiplatform.googleapis.com/v1beta1/projects/kaic-demo-proj/locations/global/endpoints/openapi"
            )
        );

        let (kind, ep) = parse_model_provider("vertex", Some(dir.path())).unwrap();
        assert_eq!(kind, ProviderKind::OpenAiCompat);
        assert_eq!(
            ep.as_deref(),
            Some(
                "https://aiplatform.googleapis.com/v1beta1/projects/kaic-demo-proj/locations/global/endpoints/openapi"
            )
        );

        let key_args: Vec<String> = ["add", "nous", "sk-nous-mock"]
            .into_iter()
            .map(String::from)
            .collect();
        run_auth_command_with_dir(dir.path(), &key_args).unwrap();
        let nous = find_cloud_provider("nous").unwrap();
        assert_eq!(
            resolve_preset_api_key(nous, Some(dir.path()))
                .unwrap()
                .expose(),
            "sk-nous-mock"
        );
    }
}

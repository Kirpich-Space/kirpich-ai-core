//! Живой CPU-only бенчмарк на реальной локальной GGUF-модели (`llama-server`).
//! Строго запрещено трогать GPU/VRAM (Klinker training): используется `ComputeDevice::Cpu`,
//! а до и после запуска проверяется `nvidia-smi`.

use anyhow::{Context, Result};
use kaic_harness::{
    agent::{
        AgentLimits, AgentPolicy, ApprovalGate, ExecPolicy, ManagedServerBackend, SandboxMode,
        run_agent_with_policies,
    },
    catalog::{MODEL_ROOT, discover_with_workspace},
    llama::{ComputeDevice, ManagedServer},
    network::Cancel,
};
use serde_json::json;
use std::{fs, path::Path, process::Command, time::Instant};

fn read_gpu_vram_mib() -> Result<(u64, u64)> {
    let out = Command::new("nvidia-smi")
        .args([
            "--query-gpu=memory.used,memory.free",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .context("Не удалось вызвать nvidia-smi")?;
    anyhow::ensure!(out.status.success(), "nvidia-smi завершился с ошибкой");
    let line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    let mut parts = line.split(',').map(|s| s.trim().parse::<u64>());
    let used = parts
        .next()
        .transpose()?
        .context("отсутствует memory.used")?;
    let free = parts
        .next()
        .transpose()?
        .context("отсутствует memory.free")?;
    Ok((used, free))
}

#[tokio::test]
#[ignore = "Запускает реальный llama-server на CPU с локальными весами (~2.6 ГБ GGUF); вызывается явно --ignored"]
async fn bench_real_cpu_local_gguf_granite() -> Result<()> {
    let vram_before = read_gpu_vram_mib().ok();

    let ws = tempfile::tempdir()?;
    fs::write(
        ws.path().join("calc.py"),
        "def add(a, b):\n    return a - b\n",
    )?;
    fs::write(
        ws.path().join("test_calc.py"),
        "from calc import add\nassert add(2, 3) == 5, f'got {add(2, 3)}'\nprint('CALC_TEST_PASS')\n",
    )?;

    let (models, _) = discover_with_workspace(Path::new(MODEL_ROOT), None, Some(ws.path()));
    let model = models
        .iter()
        .find(|m| {
            m.loadable()
                && (m.filename == "granite-4.2-3b-Q5_K_M.gguf" || m.alias().contains("granite-4.2"))
        })
        .or_else(|| {
            models
                .iter()
                .find(|m| m.loadable() && m.alias().contains("Granite"))
        })
        .context("Подходящая проверенная модель Granite GGUF не найдена в локальном каталоге")?;

    let cancel = Cancel::default();
    let t_load = Instant::now();
    let mut server =
        ManagedServer::start_with_device(model, 4096, ComputeDevice::Cpu, &cancel, |_| {}).await?;
    let load_ms = t_load.elapsed().as_millis() as u64;

    let alias = model.alias().to_string();
    let filename = model.filename.clone();
    let res = {
        let mut backend = ManagedServerBackend::new(&mut server, alias.clone());
        let limits = AgentLimits {
            max_steps: 6,
            max_wall_secs: 120,
            sandbox_mode: SandboxMode::Auto,
            ..AgentLimits::default()
        };
        let t_run = Instant::now();
        let res = run_agent_with_policies(
            &mut backend,
            ws.path(),
            "В файле calc.py есть ошибка в функции add(a, b). Исправь add на a + b и проверь test_calc.py через run_check.",
            &[],
            AgentPolicy::WorkspaceWrite,
            ExecPolicy::AllowWorkspaceBuilds,
            limits,
            &cancel,
            &ApprovalGate::deny_all(),
            |_| {},
        )
        .await?;
        let wall_ms = t_run.elapsed().as_millis() as u64;
        (res, wall_ms)
    };
    let (res, wall_ms) = res;
    drop(server);

    let vram_after = read_gpu_vram_mib().ok();
    let test_check = Command::new("python3")
        .arg(ws.path().join("test_calc.py"))
        .output();
    let test_passed = test_check.as_ref().is_ok_and(|o| o.status.success());

    let secs = (wall_ms as f64 / 1000.0).max(0.001);
    let approx_tps = res.telemetry.output_tokens_reported as f64 / secs;
    let report = json!({
        "model_alias": alias,
        "model_filename": filename,
        "device": "CPU (ComputeDevice::Cpu, GPU disabled)",
        "load_ms": load_ms,
        "wall_ms": wall_ms,
        "output_tokens_reported": res.telemetry.output_tokens_reported,
        "approx_effective_tok_s": (approx_tps * 100.0).round() / 100.0,
        "server_gen_tok_s_last": res.telemetry.last_gen_tok_s_x100.map(|v| f64::from(v) / 100.0),
        "server_gen_tok_s_peak": res.telemetry.peak_gen_tok_s_x100.map(|v| f64::from(v) / 100.0),
        "model_calls": res.telemetry.model_calls,
        "tool_calls_total": res.telemetry.tool_calls_total,
        "tool_calls_succeeded": res.telemetry.tool_calls_succeeded,
        "enforced_sandbox_runs": res.telemetry.enforced_sandbox_runs,
        "changed_files": res.changed_files,
        "blocked": res.blocked,
        "cancelled": res.cancelled,
        "completion_outcome": res.completion_outcome,
        "verified_on_step_limit": res.telemetry.verified_on_step_limit,
        "failure_fingerprints_seen": res.telemetry.failure_fingerprints_seen,
        "python_test_passed": test_passed,
        "vram_before_used_free_mib": vram_before,
        "vram_after_used_free_mib": vram_after,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);

    assert!(!res.cancelled, "CPU benchmark run should not be cancelled");
    Ok(())
}

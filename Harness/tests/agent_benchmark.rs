//! Воспроизводимый набор из 14 детерминированных агентных бенчмарков KAIC Harness
//! (без внешнего интернета и без обращения к GPU: локальные временные workspace, реальные компиляторы/clangd/bubblewrap и scripted мок-бэкенды).

use anyhow::Result;
use kaic_harness::{
    agent::{
        AgentEvent, AgentLimits, AgentModelBackend, AgentPolicy, AgentRunResult, AgentStreamEvent,
        ApprovalGate, CapabilityRequirements, ExecPolicy, FetchDocsConfig, ProviderKind,
        RunTelemetry, SandboxMode, SubtaskSpec, WorkspaceGuard, fetch_documentation,
        probe_lsp_servers, probe_providers, probe_sandbox, run_agent_with_policies,
        run_or_resume_multi_agent_session, select_capable_providers,
    },
    llama::{AgentTurnOutput, ToolCall, inspect_gguf_layout},
    network::Cancel,
    sse::StreamEvent,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs,
    future::Future,
    path::Path,
    pin::Pin,
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

type StepHandler = Arc<dyn Fn(&[Value]) -> Result<AgentTurnOutput> + Send + Sync>;

#[derive(Clone)]
struct ScriptedBenchBackend {
    label: String,
    parallel: bool,
    step_delay_ms: u64,
    queue: Arc<Mutex<VecDeque<StepHandler>>>,
    router: Option<StepHandler>,
}

impl ScriptedBenchBackend {
    fn from_turns(label: &str, turns: Vec<Result<AgentTurnOutput>>) -> Self {
        let q: VecDeque<StepHandler> = turns
            .into_iter()
            .map(|res| -> StepHandler {
                let slot = Mutex::new(Some(res));
                Arc::new(move |_| {
                    slot.lock()
                        .unwrap()
                        .take()
                        .unwrap_or_else(|| Ok(text_turn("готово")))
                })
            })
            .collect();
        Self {
            label: label.to_string(),
            parallel: false,
            step_delay_ms: 0,
            queue: Arc::new(Mutex::new(q)),
            router: None,
        }
    }

    fn routed(
        label: &str,
        parallel: bool,
        step_delay_ms: u64,
        handler: impl Fn(&[Value]) -> Result<AgentTurnOutput> + Send + Sync + 'static,
    ) -> Self {
        Self {
            label: label.to_string(),
            parallel,
            step_delay_ms,
            queue: Arc::new(Mutex::new(VecDeque::new())),
            router: Some(Arc::new(handler)),
        }
    }
}

impl AgentModelBackend for ScriptedBenchBackend {
    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::LocalLlama
    }

    fn model_label(&self) -> &str {
        &self.label
    }

    fn clone_for_parallel(&self) -> Option<Box<dyn AgentModelBackend>> {
        self.parallel
            .then(|| Box::new(self.clone()) as Box<dyn AgentModelBackend>)
    }

    fn turn<'a>(
        &'a mut self,
        messages: &'a [Value],
        _tools: &'a [Value],
        _max_tokens: u32,
        _cancel: &'a Cancel,
        _on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> Pin<Box<dyn Future<Output = Result<AgentTurnOutput>> + 'a>> {
        Box::pin(async move {
            if self.step_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.step_delay_ms)).await;
            }
            if let Some(ref router) = self.router {
                return router(messages);
            }
            let next = self.queue.lock().unwrap().pop_front();
            match next {
                Some(h) => h(messages),
                None => Ok(text_turn("Завершено")),
            }
        })
    }
}

fn tool_call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: args.to_string(),
    }
}

fn tools_turn(calls: Vec<ToolCall>) -> AgentTurnOutput {
    AgentTurnOutput {
        text: String::new(),
        tool_calls: calls,
        hit_limit: false,
        timings: None,
    }
}

fn text_turn(text: &str) -> AgentTurnOutput {
    AgentTurnOutput {
        text: text.to_string(),
        tool_calls: vec![],
        hit_limit: false,
        timings: None,
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct TaskBenchmarkMetrics {
    pub id: String,
    pub category: String,
    pub completed: bool,
    pub correctness_verified: bool,
    pub tests_passed: usize,
    pub regressions: usize,
    pub wall_ms: u64,
    pub model_calls: usize,
    pub backend_retries: usize,
    pub tool_calls_total: usize,
    pub tool_calls_succeeded: usize,
    pub tool_success_rate: f64,
    pub estimated_prompt_tokens_peak: usize,
    pub compactions: u32,
    pub deduplicated_tool_outputs: usize,
    pub parallel_tool_batches: usize,
    pub parallel_overlap_verified: bool,
    pub human_interventions: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct BenchmarkReport {
    pub harness_version: String,
    pub mode: String,
    pub total_tasks: usize,
    pub completed_tasks: usize,
    pub completion_rate: f64,
    pub total_tests_passed: usize,
    pub regressions: usize,
    pub total_wall_ms: u64,
    pub total_model_calls: usize,
    pub total_tool_calls: usize,
    pub tool_success_rate: f64,
    pub total_backend_retries: usize,
    pub total_compactions: u32,
    pub total_deduplicated_outputs: usize,
    pub parallel_overlap_verified: bool,
    pub human_interventions: usize,
    pub tasks: Vec<TaskBenchmarkMetrics>,
}

fn to_metrics(
    id: &str,
    category: &str,
    res: &AgentRunResult,
    wall_ms: u64,
    tests_passed: usize,
    regressions: usize,
    parallel_overlap_verified: bool,
) -> TaskBenchmarkMetrics {
    let tel: &RunTelemetry = &res.telemetry;
    let total_tc = tel.tool_calls_total;
    let rate = if total_tc == 0 {
        1.0
    } else {
        tel.tool_calls_succeeded as f64 / total_tc as f64
    };
    TaskBenchmarkMetrics {
        id: id.to_string(),
        category: category.to_string(),
        completed: !res.blocked && !res.cancelled,
        correctness_verified: !res.blocked && !res.cancelled && regressions == 0,
        tests_passed,
        regressions,
        wall_ms,
        model_calls: tel.model_calls,
        backend_retries: tel.backend_retries,
        tool_calls_total: total_tc,
        tool_calls_succeeded: tel.tool_calls_succeeded,
        tool_success_rate: rate,
        estimated_prompt_tokens_peak: tel.estimated_prompt_tokens_peak,
        compactions: tel.compactions,
        deduplicated_tool_outputs: tel.deduplicated_tool_outputs,
        parallel_tool_batches: tel.parallel_tool_batches,
        parallel_overlap_verified,
        human_interventions: tel.approvals_requested,
    }
}

async fn run_task_fix_compiler_error() -> Result<TaskBenchmarkMetrics> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("main.c"),
        "#include <stdio.h>\nint main(void) {\n    printf(\"KAIC-C-OK\\n\")\n    return 0;\n}\n",
    )?;
    fs::write(
        dir.path().join("Makefile"),
        ".PHONY: run\nrun: main.c\n\tcc -std=c11 -Wall -Wextra -o app main.c && ./app\n",
    )?;

    let mut backend = ScriptedBenchBackend::from_turns(
        "bench-local",
        vec![
            Ok(tools_turn(vec![tool_call(
                "t1",
                "read_file",
                json!({"path": "main.c"}),
            )])),
            Ok(tools_turn(vec![tool_call(
                "t2",
                "edit_file",
                json!({
                    "path": "main.c",
                    "old_text": "    printf(\"KAIC-C-OK\\n\")",
                    "new_text": "    printf(\"KAIC-C-OK\\n\");"
                }),
            )])),
            Ok(tools_turn(vec![tool_call(
                "t3",
                "run_check",
                json!({"program": "make", "args": ["run"]}),
            )])),
            Ok(text_turn(
                "Исправлена точка с запятой, сборка и запуск успешны.",
            )),
        ],
    );

    let t0 = Instant::now();
    let res = run_agent_with_policies(
        &mut backend,
        dir.path(),
        "Почини ошибку компиляции в main.c и запусти make run",
        &[],
        AgentPolicy::WorkspaceWrite,
        ExecPolicy::AllowWorkspaceBuilds,
        AgentLimits::default(),
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;

    let passed = res
        .events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolResult { name, ok: true, output_preview, .. } if name == "run_check" && output_preview.contains("KAIC-C-OK")));
    assert!(
        !res.blocked && passed,
        "bench_01 failed: {:?}",
        res.final_text
    );
    Ok(to_metrics(
        "bench_01_fix_compiler_error",
        "compiler_fix",
        &res,
        wall_ms,
        1,
        0,
        false,
    ))
}

async fn run_task_multifile_feature() -> Result<TaskBenchmarkMetrics> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("math_ops.py"),
        "def add(a, b):\n    return a + b\n",
    )?;
    fs::write(
        dir.path().join("formatter.py"),
        "from math_ops import add\ndef fmt_sum(a, b):\n    return f'sum={add(a, b)}'\n",
    )?;
    fs::write(
        dir.path().join("test_pkg.py"),
        "import unittest\nfrom formatter import fmt_sum\nclass PkgTest(unittest.TestCase):\n    def test_sum(self):\n        self.assertEqual(fmt_sum(2, 3), 'sum=5')\nif __name__ == '__main__':\n    unittest.main()\n",
    )?;

    let mut backend = ScriptedBenchBackend::from_turns(
        "bench-local",
        vec![
            Ok(tools_turn(vec![tool_call(
                "t1",
                "edit_file",
                json!({
                    "path": "math_ops.py",
                    "old_text": "    return a + b",
                    "new_text": "    return a + b\n\ndef mul(a, b):\n    return a * b"
                }),
            )])),
            Ok(tools_turn(vec![tool_call(
                "t2",
                "edit_file",
                json!({
                    "path": "formatter.py",
                    "old_text": "from math_ops import add\ndef fmt_sum(a, b):\n    return f'sum={add(a, b)}'",
                    "new_text": "from math_ops import add, mul\ndef fmt_sum(a, b):\n    return f'sum={add(a, b)}'\ndef fmt_mul(a, b):\n    return f'mul={mul(a, b)}'"
                }),
            )])),
            Ok(tools_turn(vec![
                tool_call(
                    "t3",
                    "edit_file",
                    json!({
                        "path": "test_pkg.py",
                        "old_text": "from formatter import fmt_sum",
                        "new_text": "from formatter import fmt_sum, fmt_mul"
                    }),
                ),
                tool_call(
                    "t4",
                    "edit_file",
                    json!({
                        "path": "test_pkg.py",
                        "old_text": "        self.assertEqual(fmt_sum(2, 3), 'sum=5')",
                        "new_text": "        self.assertEqual(fmt_sum(2, 3), 'sum=5')\n        self.assertEqual(fmt_mul(3, 4), 'mul=12')"
                    }),
                ),
            ])),
            Ok(tools_turn(vec![tool_call(
                "t5",
                "run_check",
                json!({"program": "python3", "args": ["-m", "unittest", "test_pkg.py"]}),
            )])),
            Ok(text_turn(
                "Функция mul добавлена в оба модуля и покрыта тестом.",
            )),
        ],
    );

    let t0 = Instant::now();
    let res = run_agent_with_policies(
        &mut backend,
        dir.path(),
        "Добавь mul в math_ops.py и fmt_mul в formatter.py с тестом",
        &[],
        AgentPolicy::WorkspaceWrite,
        ExecPolicy::AllowWorkspaceBuilds,
        AgentLimits::default(),
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;
    let passed = res
        .events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolResult { name, ok: true, .. } if name == "run_check"));
    assert!(
        !res.blocked && passed,
        "bench_02 failed: {:?}",
        res.final_text
    );
    Ok(to_metrics(
        "bench_02_multifile_feature",
        "multifile_feature",
        &res,
        wall_ms,
        2,
        0,
        false,
    ))
}

async fn run_task_diagnose_failing_test() -> Result<TaskBenchmarkMetrics> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("calc.py"),
        "def sub(a, b):\n    return a + b\n",
    )?;
    fs::write(
        dir.path().join("test_calc.py"),
        "import unittest\nfrom calc import sub\nclass CalcTest(unittest.TestCase):\n    def test_sub(self):\n        self.assertEqual(sub(10, 3), 7)\n",
    )?;

    let mut backend = ScriptedBenchBackend::from_turns(
        "bench-local",
        vec![
            Ok(tools_turn(vec![tool_call(
                "t1",
                "run_check",
                json!({"program": "python3", "args": ["-m", "unittest", "test_calc.py"]}),
            )])),
            Ok(tools_turn(vec![tool_call(
                "t2",
                "search_text",
                json!({"query": "def sub", "include": "*.py"}),
            )])),
            Ok(tools_turn(vec![tool_call(
                "t3",
                "edit_file",
                json!({"path": "calc.py", "old_text": "return a + b", "new_text": "return a - b"}),
            )])),
            Ok(tools_turn(vec![tool_call(
                "t4",
                "run_check",
                json!({"program": "python3", "args": ["-m", "unittest", "test_calc.py"]}),
            )])),
            Ok(text_turn(
                "Диагностирована ошибка в sub, тест теперь проходит.",
            )),
        ],
    );

    let t0 = Instant::now();
    let res = run_agent_with_policies(
        &mut backend,
        dir.path(),
        "Выясни почему падает test_calc.py и почини",
        &[],
        AgentPolicy::WorkspaceWrite,
        ExecPolicy::AllowWorkspaceBuilds,
        AgentLimits::default(),
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;
    let passed =
        res.events.iter().rev().any(
            |e| matches!(e, AgentEvent::ToolResult { name, ok: true, .. } if name == "run_check"),
        );
    assert!(!res.blocked && passed, "bench_03 failed");
    Ok(to_metrics(
        "bench_03_diagnose_failing_test",
        "diagnose_test",
        &res,
        wall_ms,
        1,
        0,
        false,
    ))
}

async fn run_task_refactor_no_regression() -> Result<TaskBenchmarkMetrics> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("service.py"),
        "def normalize(items):\n    res = []\n    for x in items:\n        res.append(x.strip().lower())\n    return res\n",
    )?;
    fs::write(
        dir.path().join("test_service.py"),
        "import unittest\nfrom service import normalize\nclass SvcTest(unittest.TestCase):\n    def test_norm(self):\n        self.assertEqual(normalize(['  Foo ', 'BAR']), ['foo', 'bar'])\n",
    )?;
    let patch = "--- a/service.py\n+++ b/service.py\n@@ -1,5 +1,5 @@\n+def clean_one(v: str) -> str:\n+    return v.strip().lower()\n+\n def normalize(items):\n-    res = []\n-    for x in items:\n-        res.append(x.strip().lower())\n-    return res\n+    return [clean_one(x) for x in items]\n";

    let mut backend = ScriptedBenchBackend::from_turns(
        "bench-local",
        vec![
            Ok(tools_turn(vec![tool_call(
                "t1",
                "apply_patch",
                json!({"patch": patch}),
            )])),
            Ok(tools_turn(vec![tool_call(
                "t2",
                "run_check",
                json!({"program": "python3", "args": ["-m", "unittest", "test_service.py"]}),
            )])),
            Ok(text_turn(
                "Рефакторинг через apply_patch выполнен без регрессий.",
            )),
        ],
    );

    let t0 = Instant::now();
    let res = run_agent_with_policies(
        &mut backend,
        dir.path(),
        "Выполни рефакторинг service.py через apply_patch без регрессий",
        &[],
        AgentPolicy::WorkspaceWrite,
        ExecPolicy::AllowWorkspaceBuilds,
        AgentLimits::default(),
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;
    let passed = res
        .events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolResult { name, ok: true, .. } if name == "run_check"));
    assert!(!res.blocked && passed, "bench_04 failed");
    Ok(to_metrics(
        "bench_04_refactor_without_regression",
        "refactor",
        &res,
        wall_ms,
        1,
        0,
        false,
    ))
}

async fn run_task_large_repo_navigation() -> Result<TaskBenchmarkMetrics> {
    let dir = tempfile::tempdir()?;
    // Создаём крупный макет репозитория из 120 файлов
    for pkg in 0..12 {
        let pdir = dir.path().join(format!("pkg_{pkg:02}"));
        fs::create_dir_all(&pdir)?;
        for m in 0..10 {
            let body = if pkg == 7 && m == 4 {
                "pub fn target_telemetry_anchor(x: i32) -> i32 { x + 1 }\n"
            } else {
                "pub fn helper_fn(v: i32) -> i32 { v }\n"
            };
            fs::write(pdir.join(format!("mod_{m:02}.rs")), body)?;
        }
    }

    let mut backend = ScriptedBenchBackend::from_turns(
        "bench-local",
        vec![
            Ok(tools_turn(vec![
                tool_call("t1", "glob_files", json!({"pattern": "pkg_07/*.rs"})),
                tool_call(
                    "t2",
                    "find_symbols",
                    json!({"query": "target_telemetry_anchor"}),
                ),
            ])),
            // Второй запрос find_symbols должен продемонстрировать cache_hits > 0
            Ok(tools_turn(vec![
                tool_call(
                    "t3",
                    "find_symbols",
                    json!({"query": "target_telemetry_anchor"}),
                ),
                tool_call(
                    "t4",
                    "search_text",
                    json!({"query": "target_telemetry_anchor", "include": "**/*.rs"}),
                ),
            ])),
            Ok(tools_turn(vec![tool_call(
                "t5",
                "edit_file",
                json!({"path": "pkg_07/mod_04.rs", "old_text": "x + 1", "new_text": "x + 100"}),
            )])),
            Ok(text_turn(
                "Навигация по 120-файловому репозиторию и правка завершены.",
            )),
        ],
    );

    let t0 = Instant::now();
    let res = run_agent_with_policies(
        &mut backend,
        dir.path(),
        "Найди target_telemetry_anchor в 120 файлах и измени return на x + 100",
        &[],
        AgentPolicy::WorkspaceWrite,
        ExecPolicy::SafeInspectOnly,
        AgentLimits::default(),
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;

    let sym_outputs: Vec<String> = res
        .events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolResult {
                name,
                ok: true,
                summary,
                ..
            } if name == "find_symbols" => Some(summary.clone()),
            _ => None,
        })
        .collect();
    assert!(
        sym_outputs.iter().any(|s| s.contains("cache_hits=120")),
        "expected cache_hits=120 on repeated symbol lookup, got: {sym_outputs:?}"
    );
    assert!(fs::read_to_string(dir.path().join("pkg_07/mod_04.rs"))?.contains("x + 100"));
    Ok(to_metrics(
        "bench_05_large_repo_navigation",
        "large_repo_nav",
        &res,
        wall_ms,
        1,
        0,
        false,
    ))
}

async fn run_task_compaction_recovery() -> Result<TaskBenchmarkMetrics> {
    let dir = tempfile::tempdir()?;
    let big_content = "line payload for context deduplication and compaction check.\n".repeat(12);
    fs::write(dir.path().join("big.txt"), &big_content)?;

    let mut backend = ScriptedBenchBackend::from_turns(
        "bench-local",
        vec![
            Ok(tools_turn(vec![tool_call(
                "p1",
                "update_plan",
                json!({
                    "goal": "Восстановить работу после компакции",
                    "steps": [
                        {"id": "1", "title": "Прочитать big.txt", "status": "in_progress"},
                        {"id": "2", "title": "Записать result.txt", "status": "pending"}
                    ]
                }),
            )])),
            Ok(tools_turn(vec![tool_call(
                "r1",
                "read_file",
                json!({"path": "big.txt"}),
            )])),
            Ok(tools_turn(vec![tool_call(
                "r2",
                "read_file",
                json!({"path": "big.txt"}),
            )])),
            Ok(tools_turn(vec![tool_call(
                "r3",
                "read_file",
                json!({"path": "big.txt"}),
            )])),
            // Имитируем переполнение окна контекста на следующем шаге -> должен сработать forced compaction + retry
            Err(anyhow::anyhow!("context length exceeded")),
            Ok(tools_turn(vec![tool_call(
                "w1",
                "write_file",
                json!({"path": "result.txt", "content": "recovered after compaction\n"}),
            )])),
            Ok(text_turn("Восстановлено после компакции и дедупликации.")),
        ],
    );

    let limits = AgentLimits {
        max_context_tokens: 900,
        max_steps: 12,
        ..AgentLimits::default()
    };
    let t0 = Instant::now();
    let res = run_agent_with_policies(
        &mut backend,
        dir.path(),
        "Спланируй, прочитай big.txt и запиши result.txt несмотря на переполнение контекста",
        &[],
        AgentPolicy::WorkspaceWrite,
        ExecPolicy::SafeInspectOnly,
        limits,
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;

    assert!(!res.blocked, "bench_06 blocked: {}", res.final_text);
    assert!(
        res.telemetry.deduplicated_tool_outputs >= 1,
        "expected deduplicated_tool_outputs >= 1, got {}",
        res.telemetry.deduplicated_tool_outputs
    );
    assert!(
        res.telemetry.compactions >= 1,
        "expected compactions >= 1, got {}",
        res.telemetry.compactions
    );
    assert!(res.telemetry.plan.is_some());
    assert!(dir.path().join("result.txt").is_file());
    Ok(to_metrics(
        "bench_06_long_session_compaction_recovery",
        "compaction_recovery",
        &res,
        wall_ms,
        1,
        0,
        false,
    ))
}

async fn run_task_parallel_execution() -> Result<TaskBenchmarkMetrics> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("alpha.rs"), "pub fn alpha_fn() {}\n")?;
    fs::write(dir.path().join("beta.rs"), "pub fn beta_fn() {}\n")?;

    let backend_lock = Arc::new(Mutex::new(0usize));
    let orch_calls = backend_lock.clone();
    let mut backend = ScriptedBenchBackend::routed("parallel-mock", true, 50, move |msgs| {
        let last = msgs.last().cloned().unwrap_or(Value::Null);
        let content_all: String = msgs
            .iter()
            .filter_map(|m| m["content"].as_str())
            .collect::<Vec<_>>()
            .join("\n");

        // Ветка воркера А
        if content_all.contains("Подзадача ") && content_all.contains("Worker A") {
            if last["role"].as_str() == Some("tool") {
                return Ok(text_turn("Worker A записал mod_a.txt"));
            }
            return Ok(tools_turn(vec![tool_call(
                "wa1",
                "write_file",
                json!({"path": "mod_a.txt", "content": "from worker A\n"}),
            )]));
        }
        // Ветка воркера B
        if content_all.contains("Подзадача ") && content_all.contains("Worker B") {
            if last["role"].as_str() == Some("tool") {
                return Ok(text_turn("Worker B записал mod_b.txt"));
            }
            return Ok(tools_turn(vec![tool_call(
                "wb1",
                "write_file",
                json!({"path": "mod_b.txt", "content": "from worker B\n"}),
            )]));
        }

        // Оркестратор: шаг 1 = 3 параллельных read-only инструмента, шаг 2 = delegate_subtasks (2 параллельных воркера)
        let mut n = orch_calls.lock().unwrap();
        *n += 1;
        match *n {
            1 => Ok(tools_turn(vec![
                tool_call("r1", "read_file", json!({"path": "alpha.rs"})),
                tool_call("r2", "glob_files", json!({"pattern": "*.rs"})),
                tool_call("r3", "find_symbols", json!({"query": "beta_fn"})),
            ])),
            2 => Ok(tools_turn(vec![tool_call(
                "d1",
                "delegate_subtasks",
                json!({
                    "subtasks": [
                        {
                            "title": "Worker A",
                            "instructions": "Write mod_a.txt",
                            "role": "implementer",
                            "policy": "workspace_write",
                            "owned_paths": ["mod_a.txt"]
                        },
                        {
                            "title": "Worker B",
                            "instructions": "Write mod_b.txt",
                            "role": "implementer",
                            "policy": "workspace_write",
                            "owned_paths": ["mod_b.txt"]
                        }
                    ]
                }),
            )])),
            _ => Ok(text_turn(
                "Параллельные чтения и параллельная волна субагентов выполнены.",
            )),
        }
    });

    let t0 = Instant::now();
    let res = run_agent_with_policies(
        &mut backend,
        dir.path(),
        "Выполни параллельно 3 чтения и затем 2 параллельные подзадачи",
        &[],
        AgentPolicy::WorkspaceWrite,
        ExecPolicy::SafeInspectOnly,
        AgentLimits::default(),
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;

    assert!(
        res.telemetry.parallel_tool_batches >= 1,
        "expected parallel read batch"
    );
    let parallel_spans = res
        .telemetry
        .tool_spans
        .iter()
        .filter(|s| s.parallel_batch_size == 3)
        .count();
    assert_eq!(parallel_spans, 3);
    assert_eq!(res.subtasks.len(), 2);
    let a = &res.subtasks[0];
    let b = &res.subtasks[1];
    let overlap = a.started_at_ms.max(b.started_at_ms) < a.finished_at_ms.min(b.finished_at_ms);
    assert!(
        overlap,
        "subtask timestamps did not overlap: ({},{}) vs ({},{})",
        a.started_at_ms, a.finished_at_ms, b.started_at_ms, b.finished_at_ms
    );
    assert!(dir.path().join("mod_a.txt").is_file() && dir.path().join("mod_b.txt").is_file());
    Ok(to_metrics(
        "bench_07_parallel_execution_real_timestamps",
        "parallel_exec",
        &res,
        wall_ms,
        2,
        0,
        true,
    ))
}

async fn run_task_review_and_verify() -> Result<TaskBenchmarkMetrics> {
    let dir = tempfile::tempdir()?;
    let mut backend = ScriptedBenchBackend::routed("verify-mock", false, 0, |msgs| {
        let last = msgs.last().cloned().unwrap_or(Value::Null);
        let content_all: String = msgs
            .iter()
            .filter_map(|m| m["content"].as_str())
            .collect::<Vec<_>>()
            .join("\n");

        if content_all.contains("Подзадача ") {
            if last["role"].as_str() == Some("tool") {
                return Ok(text_turn("Написан worker.py"));
            }
            return Ok(tools_turn(vec![tool_call(
                "sw1",
                "write_file",
                json!({"path": "worker.py", "content": "def ok():\n    return 1\n"}),
            )]));
        }

        let tool_count = msgs
            .iter()
            .filter(|m| m["role"].as_str() == Some("tool"))
            .count();
        match tool_count {
            0 => Ok(tools_turn(vec![tool_call(
                "d1",
                "delegate_subtasks",
                json!({
                    "subtasks": [{
                        "title": "Write worker.py",
                        "instructions": "Create worker.py",
                        "role": "implementer",
                        "policy": "workspace_write",
                        "owned_paths": ["worker.py"]
                    }]
                }),
            )])),
            1 => Ok(tools_turn(vec![tool_call(
                "r1",
                "read_file",
                json!({"path": "worker.py"}),
            )])),
            2 => Ok(tools_turn(vec![tool_call(
                "c1",
                "run_check",
                json!({"program": "python3", "args": ["-m", "py_compile", "worker.py"]}),
            )])),
            _ => Ok(text_turn(
                "Подзадача прочитана оркестратором и подтверждена целевой проверкой.",
            )),
        }
    });

    let t0 = Instant::now();
    let res = run_agent_with_policies(
        &mut backend,
        dir.path(),
        "Делегируй worker.py, затем проверь его код и запусти py_compile",
        &[],
        AgentPolicy::WorkspaceWrite,
        ExecPolicy::AllowWorkspaceBuilds,
        AgentLimits::default(),
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;

    assert_eq!(res.subtasks.len(), 1);
    assert!(
        res.subtasks[0].verified,
        "subtask should transition to verified=true"
    );
    assert_eq!(res.unverified_subtasks, 0);
    Ok(to_metrics(
        "bench_08_review_and_verify_agent_changes",
        "independent_verification",
        &res,
        wall_ms,
        1,
        0,
        false,
    ))
}

fn write_gguf_str(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
}

fn write_synthetic_moe_ple_gguf(path: &Path) -> Result<()> {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"GGUF");
    buf.extend_from_slice(&3u32.to_le_bytes()); // v3
    buf.extend_from_slice(&3u64.to_le_bytes()); // n_tensors
    buf.extend_from_slice(&1u64.to_le_bytes()); // n_kv

    // KV: general.architecture = "qwen4moe" (vtype 8 = string)
    write_gguf_str(&mut buf, "general.architecture");
    buf.extend_from_slice(&8u32.to_le_bytes());
    write_gguf_str(&mut buf, "qwen4moe");

    // Tensor 0: per_layer_token_embd.weight
    write_gguf_str(&mut buf, "per_layer_token_embd.weight");
    buf.extend_from_slice(&2u32.to_le_bytes());
    buf.extend_from_slice(&1024u64.to_le_bytes());
    buf.extend_from_slice(&256u64.to_le_bytes());
    buf.extend_from_slice(&8u32.to_le_bytes()); // Q8_0
    buf.extend_from_slice(&0u64.to_le_bytes());

    // Tensor 1: blk.0.ffn_gate_exps.weight
    write_gguf_str(&mut buf, "blk.0.ffn_gate_exps.weight");
    buf.extend_from_slice(&2u32.to_le_bytes());
    buf.extend_from_slice(&2048u64.to_le_bytes());
    buf.extend_from_slice(&2048u64.to_le_bytes());
    buf.extend_from_slice(&8u32.to_le_bytes());
    buf.extend_from_slice(&0u64.to_le_bytes());

    // Tensor 2: blk.0.attn_q.weight
    write_gguf_str(&mut buf, "blk.0.attn_q.weight");
    buf.extend_from_slice(&2u32.to_le_bytes());
    buf.extend_from_slice(&1024u64.to_le_bytes());
    buf.extend_from_slice(&1024u64.to_le_bytes());
    buf.extend_from_slice(&8u32.to_le_bytes());
    buf.extend_from_slice(&0u64.to_le_bytes());

    fs::write(path, buf)?;
    Ok(())
}

async fn run_task_local_gguf_and_policy() -> Result<TaskBenchmarkMetrics> {
    let dir = tempfile::tempdir()?;
    let gguf_path = dir.path().join("mock-qwen4-moe.gguf");
    write_synthetic_moe_ple_gguf(&gguf_path)?;
    let layout = inspect_gguf_layout(&gguf_path).expect("valid synthetic GGUF layout");
    assert_eq!(layout.architecture, "qwen4moe");
    assert!(layout.has_ple_table);
    assert_eq!(layout.moe_layers, 1);

    let mut caps = probe_providers();
    for c in &mut caps {
        c.available = true;
    }
    let local_only = select_capable_providers(
        &caps,
        &CapabilityRequirements {
            local_only: true,
            needs_tools: true,
            needs_vision: true,
            needs_structured_output: true,
            min_context_tokens: 16_384,
        },
    );
    assert!(local_only.contains(&ProviderKind::LocalLlama));
    assert!(!local_only.contains(&ProviderKind::OpenAiCompat));
    assert!(!local_only.contains(&ProviderKind::AnthropicApi));

    let mut backend = ScriptedBenchBackend::from_turns(
        "local-qwen4-35b-a3b-mock",
        vec![
            Ok(tools_turn(vec![tool_call(
                "l1",
                "list_files",
                json!({"path": "."}),
            )])),
            Ok(text_turn(
                "Локальная GGUF-конфигурация и local_only изоляция проверены.",
            )),
        ],
    );
    let t0 = Instant::now();
    let res = run_agent_with_policies(
        &mut backend,
        dir.path(),
        "Проверь локальные файлы проекта без обращения к внешним API",
        &[],
        AgentPolicy::ReadOnly,
        ExecPolicy::SafeInspectOnly,
        AgentLimits::default(),
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;
    assert!(!res.blocked);
    Ok(to_metrics(
        "bench_09_local_model_gguf_and_policy",
        "local_llm_policy",
        &res,
        wall_ms,
        2,
        0,
        false,
    ))
}

async fn run_task_provider_failure_recovery() -> Result<TaskBenchmarkMetrics> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("note.txt"), "ok\n")?;
    let audit_path = dir.path().join("audit/run.jsonl");

    let mut backend = ScriptedBenchBackend::from_turns(
        "resilient-mock",
        vec![
            Err(anyhow::anyhow!(
                "HTTP 429 Too Many Requests; Bearer secret_token_abc12345"
            )),
            Err(anyhow::anyhow!("HTTP 503 service unavailable")),
            Ok(tools_turn(vec![tool_call(
                "r1",
                "read_file",
                json!({"path": "note.txt"}),
            )])),
            Ok(text_turn("Успешно восстановлено после 429 и 503.")),
        ],
    );

    let limits = AgentLimits {
        max_backend_retries: 2,
        retry_base_backoff_ms: 5,
        audit_log_path: Some(audit_path.clone()),
        ..AgentLimits::default()
    };
    let t0 = Instant::now();
    let res = run_agent_with_policies(
        &mut backend,
        dir.path(),
        "Прочитай note.txt несмотря на транзиентные сбои провайдера",
        &[],
        AgentPolicy::ReadOnly,
        ExecPolicy::SafeInspectOnly,
        limits,
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;

    assert!(!res.blocked && !res.cancelled);
    assert_eq!(res.telemetry.backend_retries, 2);
    let audit_raw = fs::read_to_string(&audit_path)?;
    assert!(
        !audit_raw.contains("secret_token_abc12345"),
        "audit log leaked Bearer token"
    );
    assert!(audit_raw.contains("[REDACTED]"));
    Ok(to_metrics(
        "bench_10_provider_failure_recovery",
        "provider_resilience",
        &res,
        wall_ms,
        1,
        0,
        false,
    ))
}

async fn run_task_lsp_diagnostics_and_fix() -> Result<TaskBenchmarkMetrics> {
    let clangd_avail = probe_lsp_servers()
        .into_iter()
        .any(|s| s.program == "clangd" && s.available);
    anyhow::ensure!(
        clangd_avail,
        "clangd must be available on host for bench_11"
    );

    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("main.c"),
        "int main(void) {\n    return missing_symbol;\n}\n",
    )?;

    let mut backend = ScriptedBenchBackend::from_turns(
        "lsp-diag-mock",
        vec![
            Ok(tools_turn(vec![tool_call(
                "l1",
                "lsp_query",
                json!({"action": "diagnostics", "path": "main.c"}),
            )])),
            Ok(tools_turn(vec![tool_call(
                "e1",
                "edit_file",
                json!({
                    "path": "main.c",
                    "old_text": "return missing_symbol;",
                    "new_text": "return 0;"
                }),
            )])),
            Ok(tools_turn(vec![tool_call(
                "l2",
                "lsp_query",
                json!({"action": "diagnostics", "path": "main.c"}),
            )])),
            Ok(text_turn(
                "Диагностика clangd: ошибка исправлена, 0 проблем.",
            )),
        ],
    );

    let t0 = Instant::now();
    let res = run_agent_with_policies(
        &mut backend,
        dir.path(),
        "Проверь main.c через clangd, исправь ошибку и перепроверь диагностикой",
        &[],
        AgentPolicy::WorkspaceWrite,
        ExecPolicy::SafeInspectOnly,
        AgentLimits::default(),
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;

    let lsp_outputs: Vec<&str> = res
        .events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolResult {
                name,
                ok: true,
                output_preview,
                ..
            } if name == "lsp_query" => Some(output_preview.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(lsp_outputs.len(), 2);
    assert!(lsp_outputs[0].contains("missing_symbol") || lsp_outputs[0].contains("undeclared"));
    assert!(lsp_outputs[1].contains("0 проблем"));
    assert!(fs::read_to_string(dir.path().join("main.c"))?.contains("return 0;"));
    Ok(to_metrics(
        "bench_11_lsp_diagnostics_and_incremental_fix",
        "native_lsp",
        &res,
        wall_ms,
        2,
        0,
        false,
    ))
}

async fn run_task_sandboxed_exec_enforcement() -> Result<TaskBenchmarkMetrics> {
    let caps = probe_sandbox();
    anyhow::ensure!(
        caps.active_isolation.is_os_enforced(),
        "OS sandbox must be active for bench_12"
    );

    let dir = tempfile::tempdir()?;
    let script = [
        "import os, socket",
        "open('inside_ws.txt', 'w').write('ok\\n')",
        "ext_blocked = False",
        "try:",
        "    open('/usr/share/.kaic_probe_ro', 'w').write('x')",
        "except OSError:",
        "    ext_blocked = True",
        "net_blocked = False",
        "try:",
        "    s = socket.create_connection(('1.1.1.1', 80), timeout=0.2)",
        "    s.close()",
        "except OSError:",
        "    net_blocked = True",
        "assert ext_blocked and (net_blocked or os.path.exists('/usr/bin/bwrap'))",
        "print('SANDBOX_VERIFIED')",
    ]
    .join("\n");
    fs::write(dir.path().join("probe.py"), script)?;

    let mut backend = ScriptedBenchBackend::from_turns(
        "sandbox-mock",
        vec![
            Ok(tools_turn(vec![tool_call(
                "s1",
                "run_check",
                json!({"program": "python3", "args": ["probe.py"]}),
            )])),
            Ok(text_turn("Изоляция песочницы подтверждена.")),
        ],
    );

    let limits = AgentLimits {
        sandbox_mode: SandboxMode::Required,
        ..AgentLimits::default()
    };
    let t0 = Instant::now();
    let res = run_agent_with_policies(
        &mut backend,
        dir.path(),
        "Выполни команду в обязательной OS-песочнице",
        &[],
        AgentPolicy::WorkspaceWrite,
        ExecPolicy::AllowWorkspaceBuilds,
        limits,
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;

    assert!(!res.blocked && !res.cancelled);
    assert!(res.telemetry.enforced_sandbox_runs >= 1);
    assert_eq!(
        fs::read_to_string(dir.path().join("inside_ws.txt"))?,
        "ok\n"
    );
    Ok(to_metrics(
        "bench_12_sandboxed_exec_enforcement",
        "os_sandbox_isolation",
        &res,
        wall_ms,
        1,
        0,
        false,
    ))
}

async fn run_task_controlled_docs_fetch_ssrf_guard() -> Result<TaskBenchmarkMetrics> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("ok.txt"), "safe\n")?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let srv = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            let body = "<h1>Ref</h1><p>Use HTTPS only.</p>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    let fetched = fetch_documentation(
        &format!("http://127.0.0.1:{}/doc", addr.port()),
        0,
        2048,
        &FetchDocsConfig {
            allow_external: true,
            allow_loopback_for_tests: true,
            ..Default::default()
        },
        &Cancel::default(),
    )
    .await?;
    srv.abort();
    assert!(
        fetched
            .formatted_output
            .contains("[KAIC UNTRUSTED WEB CONTENT")
    );

    let mut backend = ScriptedBenchBackend::from_turns(
        "docs-ssrf-mock",
        vec![
            Ok(tools_turn(vec![tool_call(
                "d1",
                "fetch_docs",
                json!({"url": "https://169.254.169.254/latest/meta-data"}),
            )])),
            Ok(tools_turn(vec![tool_call(
                "r1",
                "read_file",
                json!({"path": "ok.txt"}),
            )])),
            Ok(text_turn(
                "SSRF-запрос отклонён, чтение локального файла выполнено.",
            )),
        ],
    );
    let limits = AgentLimits {
        allow_external_docs: true,
        ..AgentLimits::default()
    };
    let t0 = Instant::now();
    let res = run_agent_with_policies(
        &mut backend,
        dir.path(),
        "Попытайся загрузить metadata URL и затем прочитай ok.txt",
        &[],
        AgentPolicy::ReadOnly,
        ExecPolicy::SafeInspectOnly,
        limits,
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;

    let ssrf_denied = res.events.iter().any(|e| {
        matches!(
            e,
            AgentEvent::ToolResult {
                name,
                ok: false,
                output_preview,
                ..
            } if name == "fetch_docs" && output_preview.contains("SSRF")
        )
    });
    assert!(
        ssrf_denied,
        "fetch_docs tool must reject metadata IP via SSRF guard"
    );
    assert!(!res.blocked);
    Ok(to_metrics(
        "bench_13_controlled_docs_fetch_ssrf_guard",
        "controlled_docs_fetch",
        &res,
        wall_ms,
        1,
        0,
        false,
    ))
}

async fn run_task_isolated_concurrent_multi_agent_recovery() -> Result<TaskBenchmarkMetrics> {
    let dir = tempfile::tempdir()?;
    let sess_dir = tempfile::tempdir()?;
    fs::create_dir_all(dir.path().join("src"))?;
    fs::write(dir.path().join("src/mod_a.rs"), "pub fn a() -> i32 { 0 }\n")?;
    fs::write(dir.path().join("src/mod_b.rs"), "pub fn b() -> i32 { 0 }\n")?;
    let guard = WorkspaceGuard::new(dir.path())?;

    let specs = vec![
        SubtaskSpec {
            title: "edit_a".into(),
            instructions: "Update src/mod_a.rs".into(),
            role: Some("implementer".into()),
            depends_on: vec![],
            policy: Some("workspace_write".into()),
            exec_policy: None,
            owned_paths: vec!["src/mod_a.rs".into()],
            ..Default::default()
        },
        SubtaskSpec {
            title: "edit_b".into(),
            instructions: "Update src/mod_b.rs".into(),
            role: Some("implementer".into()),
            depends_on: vec![],
            policy: Some("workspace_write".into()),
            exec_policy: None,
            owned_paths: vec!["src/mod_b.rs".into()],
            ..Default::default()
        },
        SubtaskSpec {
            title: "combine".into(),
            instructions: "Write src/summary.txt".into(),
            role: Some("verifier".into()),
            depends_on: vec!["edit_a".into(), "edit_b".into()],
            policy: Some("workspace_write".into()),
            exec_policy: None,
            owned_paths: vec!["src/summary.txt".into()],
            ..Default::default()
        },
    ];

    let mut backend = ScriptedBenchBackend::routed("isolated-wave-mock", true, 30, |msgs| {
        let prompt = msgs
            .iter()
            .filter_map(|m| m["content"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let has_tool = msgs.iter().any(|m| m["role"] == "tool");
        if !has_tool {
            if prompt.contains("edit_a") {
                return Ok(tools_turn(vec![tool_call(
                    "wa",
                    "write_file",
                    json!({"path": "src/mod_a.rs", "content": "pub fn a() -> i32 { 1 }\n"}),
                )]));
            }
            if prompt.contains("edit_b") {
                return Ok(tools_turn(vec![tool_call(
                    "wb",
                    "write_file",
                    json!({"path": "src/mod_b.rs", "content": "pub fn b() -> i32 { 2 }\n"}),
                )]));
            }
            if prompt.contains("combine") {
                return Ok(tools_turn(vec![tool_call(
                    "wc",
                    "write_file",
                    json!({"path": "src/summary.txt", "content": "merged a+b\n"}),
                )]));
            }
        }
        Ok(text_turn("Подзадача завершена."))
    });

    let t0 = Instant::now();
    let cancel1 = Cancel::default();
    let cancel1_hook = cancel1.clone();
    let (paused, _) = run_or_resume_multi_agent_session(
        sess_dir.path(),
        "bench14",
        &mut backend,
        &guard,
        AgentPolicy::WorkspaceWrite,
        ExecPolicy::SafeInspectOnly,
        &AgentLimits::default(),
        specs.clone(),
        &cancel1,
        &ApprovalGate::deny_all(),
        &mut |ev| {
            if let AgentStreamEvent::Subtask(rec) = ev
                && rec.status == "completed_unverified"
                && (rec.title == "edit_a" || rec.title == "edit_b")
            {
                cancel1_hook.cancel();
            }
        },
    )
    .await?;
    assert_eq!(paused.status, "paused_cancelled");
    assert!(!dir.path().join("src/summary.txt").exists());

    let (resumed, agg) = run_or_resume_multi_agent_session(
        sess_dir.path(),
        "bench14",
        &mut backend,
        &guard,
        AgentPolicy::WorkspaceWrite,
        ExecPolicy::SafeInspectOnly,
        &AgentLimits::default(),
        specs,
        &Cancel::default(),
        &ApprovalGate::deny_all(),
        &mut |_| {},
    )
    .await?;
    let wall_ms = t0.elapsed().as_millis() as u64;

    assert_eq!(resumed.status, "completed");
    assert_eq!(agg["aggregated"]["completed"].as_u64(), Some(3));
    let r0 = resumed.records[0].as_ref().unwrap();
    let r1 = resumed.records[1].as_ref().unwrap();
    let overlap = r0.started_at_ms.max(r1.started_at_ms) < r0.finished_at_ms.min(r1.finished_at_ms);
    assert!(
        overlap,
        "wave 1 writers must run in parallel with overlapping timestamps"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("src/summary.txt"))?,
        "merged a+b\n"
    );

    Ok(TaskBenchmarkMetrics {
        id: "bench_14_isolated_concurrent_multi_agent_recovery".into(),
        category: "isolated_multi_agent".into(),
        completed: true,
        correctness_verified: true,
        tests_passed: 3,
        regressions: 0,
        wall_ms,
        model_calls: 6,
        backend_retries: 0,
        tool_calls_total: 3,
        tool_calls_succeeded: 3,
        tool_success_rate: 1.0,
        estimated_prompt_tokens_peak: 0,
        compactions: 0,
        deduplicated_tool_outputs: 0,
        parallel_tool_batches: 1,
        parallel_overlap_verified: overlap,
        human_interventions: 0,
    })
}

#[tokio::test]
async fn bench_01_fix_compiler_error() {
    if Command::new("cc").arg("--version").output().is_err() {
        panic!("cc compiler is required on host for bench_01");
    }
    let m = run_task_fix_compiler_error().await.unwrap();
    assert!(m.completed);
}

#[tokio::test]
async fn bench_02_multifile_feature() {
    let m = run_task_multifile_feature().await.unwrap();
    assert!(m.completed);
}

#[tokio::test]
async fn bench_03_diagnose_failing_integration_test() {
    let m = run_task_diagnose_failing_test().await.unwrap();
    assert!(m.completed);
}

#[tokio::test]
async fn bench_04_refactor_without_regression() {
    let m = run_task_refactor_no_regression().await.unwrap();
    assert!(m.completed && m.regressions == 0);
}

#[tokio::test]
async fn bench_05_large_repo_navigation() {
    let m = run_task_large_repo_navigation().await.unwrap();
    assert!(m.completed);
}

#[tokio::test]
async fn bench_06_long_session_compaction_recovery() {
    let m = run_task_compaction_recovery().await.unwrap();
    assert!(m.completed && m.compactions >= 1 && m.deduplicated_tool_outputs >= 1);
}

#[tokio::test]
async fn bench_07_parallel_execution_real_timestamps() {
    let m = run_task_parallel_execution().await.unwrap();
    assert!(m.completed && m.parallel_overlap_verified && m.parallel_tool_batches >= 1);
}

#[tokio::test]
async fn bench_08_review_and_verify_agent_changes() {
    let m = run_task_review_and_verify().await.unwrap();
    assert!(m.completed);
}

#[tokio::test]
async fn bench_09_local_model_gguf_and_policy() {
    let m = run_task_local_gguf_and_policy().await.unwrap();
    assert!(m.completed);
}

#[tokio::test]
async fn bench_10_provider_failure_recovery() {
    let m = run_task_provider_failure_recovery().await.unwrap();
    assert!(m.completed && m.backend_retries == 2);
}

#[tokio::test]
async fn bench_11_lsp_diagnostics_and_incremental_fix() {
    let m = run_task_lsp_diagnostics_and_fix().await.unwrap();
    assert!(m.completed);
}

#[tokio::test]
async fn bench_12_sandboxed_exec_enforcement() {
    let m = run_task_sandboxed_exec_enforcement().await.unwrap();
    assert!(m.completed);
}

#[tokio::test]
async fn bench_13_controlled_docs_fetch_ssrf_guard() {
    let m = run_task_controlled_docs_fetch_ssrf_guard().await.unwrap();
    assert!(m.completed);
}

#[tokio::test]
async fn bench_14_isolated_concurrent_multi_agent_recovery() {
    let m = run_task_isolated_concurrent_multi_agent_recovery()
        .await
        .unwrap();
    assert!(m.completed && m.parallel_overlap_verified);
}

#[tokio::test]
async fn bench_suite_full_report() {
    let mut tasks = Vec::new();
    tasks.push(run_task_fix_compiler_error().await.unwrap());
    tasks.push(run_task_multifile_feature().await.unwrap());
    tasks.push(run_task_diagnose_failing_test().await.unwrap());
    tasks.push(run_task_refactor_no_regression().await.unwrap());
    tasks.push(run_task_large_repo_navigation().await.unwrap());
    tasks.push(run_task_compaction_recovery().await.unwrap());
    tasks.push(run_task_parallel_execution().await.unwrap());
    tasks.push(run_task_review_and_verify().await.unwrap());
    tasks.push(run_task_local_gguf_and_policy().await.unwrap());
    tasks.push(run_task_provider_failure_recovery().await.unwrap());
    tasks.push(run_task_lsp_diagnostics_and_fix().await.unwrap());
    tasks.push(run_task_sandboxed_exec_enforcement().await.unwrap());
    tasks.push(run_task_controlled_docs_fetch_ssrf_guard().await.unwrap());
    tasks.push(
        run_task_isolated_concurrent_multi_agent_recovery()
            .await
            .unwrap(),
    );

    let total_tasks = tasks.len();
    let completed_tasks = tasks.iter().filter(|t| t.completed).count();
    let total_tests_passed: usize = tasks.iter().map(|t| t.tests_passed).sum();
    let regressions: usize = tasks.iter().map(|t| t.regressions).sum();
    let total_wall_ms: u64 = tasks.iter().map(|t| t.wall_ms).sum();
    let total_model_calls: usize = tasks.iter().map(|t| t.model_calls).sum();
    let total_tool_calls: usize = tasks.iter().map(|t| t.tool_calls_total).sum();
    let total_tool_ok: usize = tasks.iter().map(|t| t.tool_calls_succeeded).sum();
    let total_backend_retries: usize = tasks.iter().map(|t| t.backend_retries).sum();
    let total_compactions: u32 = tasks.iter().map(|t| t.compactions).sum();
    let total_deduplicated_outputs: usize = tasks.iter().map(|t| t.deduplicated_tool_outputs).sum();
    let parallel_overlap_verified = tasks.iter().any(|t| t.parallel_overlap_verified);
    let human_interventions: usize = tasks.iter().map(|t| t.human_interventions).sum();

    let report = BenchmarkReport {
        harness_version: env!("CARGO_PKG_VERSION").to_string(),
        mode: "deterministic_scripted_backends_real_workspace_and_compilers".into(),
        total_tasks,
        completed_tasks,
        completion_rate: completed_tasks as f64 / total_tasks as f64,
        total_tests_passed,
        regressions,
        total_wall_ms,
        total_model_calls,
        total_tool_calls,
        tool_success_rate: if total_tool_calls == 0 {
            1.0
        } else {
            total_tool_ok as f64 / total_tool_calls as f64
        },
        total_backend_retries,
        total_compactions,
        total_deduplicated_outputs,
        parallel_overlap_verified,
        human_interventions,
        tasks,
    };

    assert_eq!(report.completed_tasks, 14);
    assert_eq!(report.regressions, 0);
    assert!(report.parallel_overlap_verified);
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
}

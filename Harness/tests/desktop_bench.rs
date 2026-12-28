use anyhow::Result;
use kaic_harness::agent::{
    AgentLimits, AgentModelBackend, AgentPolicy, ApprovalGate, DynamicGuardMode, ExecPolicy,
    ProviderKind, desktop_bench::run_simulated_desktop_bench, run_agent_with_policies,
};
use kaic_harness::llama::{AgentTurnOutput, ToolCall};
use kaic_harness::network::Cancel;
use kaic_harness::sse::StreamEvent;
use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

struct ScriptedDesktopBackend {
    label: String,
    vision: bool,
    step: usize,
    seen_image_markers: Arc<Mutex<usize>>,
    seen_text_only_notice: Arc<Mutex<bool>>,
    calls: Vec<AgentTurnOutput>,
}

impl AgentModelBackend for ScriptedDesktopBackend {
    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::LocalLlama
    }

    fn model_label(&self) -> &str {
        &self.label
    }

    fn supports_vision(&self) -> bool {
        self.vision
    }

    fn turn<'a>(
        &'a mut self,
        messages: &'a [Value],
        _tools: &'a [Value],
        _max_tokens: u32,
        _cancel: &'a Cancel,
        _on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> Pin<Box<dyn Future<Output = Result<AgentTurnOutput>> + 'a>> {
        for m in messages {
            if m.get("kaic_image_path").is_some() {
                *self.seen_image_markers.lock().unwrap() += 1;
            }
            if let Some(txt) = m["content"].as_str()
                && txt.contains("text-only (без vision/mmproj)")
            {
                *self.seen_text_only_notice.lock().unwrap() = true;
            }
        }
        let out = self
            .calls
            .get(self.step)
            .cloned()
            .unwrap_or_else(|| AgentTurnOutput {
                text: "done".into(),
                ..Default::default()
            });
        self.step += 1;
        Box::pin(async move { Ok(out) })
    }
}

#[test]
fn simulated_desktop_bench_passes_all_tasks() {
    let report = run_simulated_desktop_bench();
    assert_eq!(report.tasks.len(), 8);
    assert_eq!(
        report.task_success_rate,
        1.0,
        "failed tasks: {:?}",
        report
            .tasks
            .iter()
            .filter(|t| !t.passed)
            .map(|t| (&t.id, &t.detail))
            .collect::<Vec<_>>()
    );
    assert!(report.action_accuracy >= 0.90);
    assert_eq!(report.recovery_success_rate, 1.0);
    assert_eq!(report.total_unnecessary_actions, 0);
}

#[tokio::test]
async fn dynamic_guard_modes_strict_balanced_and_off_enforce_policies() {
    let tmp = tempfile::tempdir().unwrap();
    let cancel = Cancel::default();

    // Strict blocks benign click when ApprovalGate denies
    let mut backend_strict = ScriptedDesktopBackend {
        label: "granite-text".into(),
        vision: false,
        step: 0,
        seen_image_markers: Arc::new(Mutex::new(0)),
        seen_text_only_notice: Arc::new(Mutex::new(false)),
        calls: vec![
            AgentTurnOutput {
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "os_input".into(),
                    arguments: json!({"action": "click_at", "x": 100, "y": 100}).to_string(),
                }],
                ..Default::default()
            },
            AgentTurnOutput {
                text: "stopped".into(),
                ..Default::default()
            },
        ],
    };
    let mut lim_strict = AgentLimits::default();
    lim_strict.dynamic_interaction_enabled = true;
    lim_strict.dynamic_guard = DynamicGuardMode::Strict;
    let res = run_agent_with_policies(
        &mut backend_strict,
        tmp.path(),
        "click",
        &[],
        AgentPolicy::ReadOnly,
        ExecPolicy::ConfirmUserCode,
        lim_strict,
        &cancel,
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await
    .unwrap();
    let denied_strict = res.events.iter().any(|ev| {
        matches!(
            ev,
            kaic_harness::agent::AgentEvent::ToolResult { name, ok: false, summary, output_preview, .. }
            if name == "os_input" && (summary.contains("отклонено") || output_preview.to_lowercase().contains("отклонено"))
        )
    });
    assert!(
        denied_strict,
        "Strict guard must block click without approval: {:?}",
        res.events
    );

    // Balanced blocks destructive Alt+F4 when ApprovalGate denies
    let mut backend_bal = ScriptedDesktopBackend {
        label: "granite-text".into(),
        vision: false,
        step: 0,
        seen_image_markers: Arc::new(Mutex::new(0)),
        seen_text_only_notice: Arc::new(Mutex::new(false)),
        calls: vec![
            AgentTurnOutput {
                tool_calls: vec![ToolCall {
                    id: "c2".into(),
                    name: "os_input".into(),
                    arguments: json!({"action": "key_combo", "keys": ["alt", "f4"]}).to_string(),
                }],
                ..Default::default()
            },
            AgentTurnOutput {
                text: "blocked".into(),
                ..Default::default()
            },
        ],
    };
    let mut lim_bal = AgentLimits::default();
    lim_bal.dynamic_interaction_enabled = true;
    lim_bal.dynamic_guard = DynamicGuardMode::Balanced;
    let res_bal = run_agent_with_policies(
        &mut backend_bal,
        tmp.path(),
        "close",
        &[],
        AgentPolicy::ReadOnly,
        ExecPolicy::ConfirmUserCode,
        lim_bal,
        &cancel,
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await
    .unwrap();
    let denied_bal = res_bal.events.iter().any(|ev| {
        matches!(
            ev,
            kaic_harness::agent::AgentEvent::ToolResult { name, ok: false, .. }
            if name == "os_input"
        )
    });
    assert!(
        denied_bal,
        "Balanced guard must block Alt+F4 without approval"
    );

    // Off dry-run allows observation preview cleanly without touching /dev/uinput
    let mut backend_off = ScriptedDesktopBackend {
        label: "granite-text".into(),
        vision: false,
        step: 0,
        seen_image_markers: Arc::new(Mutex::new(0)),
        seen_text_only_notice: Arc::new(Mutex::new(false)),
        calls: vec![
            AgentTurnOutput {
                tool_calls: vec![ToolCall {
                    id: "c3".into(),
                    name: "os_input".into(),
                    arguments: json!({"action": "click_at", "x": 100, "y": 100, "dry_run": true})
                        .to_string(),
                }],
                ..Default::default()
            },
            AgentTurnOutput {
                text: "preview ok".into(),
                ..Default::default()
            },
        ],
    };
    let seen_images = Arc::clone(&backend_off.seen_image_markers);
    let seen_notice = Arc::clone(&backend_off.seen_text_only_notice);
    let mut lim_off = AgentLimits::default();
    lim_off.dynamic_interaction_enabled = true;
    lim_off.dynamic_guard = DynamicGuardMode::Off;
    let res_off = run_agent_with_policies(
        &mut backend_off,
        tmp.path(),
        "preview click",
        &[],
        AgentPolicy::ReadOnly,
        ExecPolicy::Unrestricted,
        lim_off,
        &cancel,
        &ApprovalGate::deny_all(),
        |_| {},
    )
    .await
    .unwrap();
    assert!(res_off.final_text.contains("preview ok"));
    // Text-only backend must never receive kaic_image_path markers!
    assert_eq!(*seen_images.lock().unwrap(), 0);
    // If the host captured a dry-run image, the honest text-only notice must have been sent.
    let dry_run_had_image = res_off.events.iter().any(|ev| {
        matches!(
            ev,
            kaic_harness::agent::AgentEvent::ToolResult { name, output_preview, .. }
            if name == "os_input" && output_preview.contains("Dry-run превью")
        )
    });
    if dry_run_had_image {
        assert!(
            *seen_notice.lock().unwrap(),
            "Text-only backend must receive honest no-vision notice"
        );
    }
}

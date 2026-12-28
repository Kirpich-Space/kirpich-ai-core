//! Quota-Saver Engine для KAIC:
//! - Детерминированный локальный pre-flight scout (без расхода облачных токенов),
//!   который подготавливает сфокусированный бриф из `ProjectIntelligenceIndex`, `git status`
//!   и подходящих скиллов, чтобы облачная модель не тратила 2–5 первых шагов на обход репы;
//! - Персистентный учёт реальной и оценённой экономии токенов/вызовов (`QuotaSavingsLedger`).

use crate::agent::{ProjectIntelligenceIndex, WorkspaceGuard, skills};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

const LEDGER_FILENAME: &str = "quota-savings.json";
const DEFAULT_REF_INPUT_USD_PER_M: f64 = 3.00;

/// Политика экономии квот облачных подписок и API.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaSaverMode {
    Off,
    #[default]
    Balanced,
    Aggressive,
}

impl QuotaSaverMode {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Off => "выкл",
            Self::Balanced => "баланс",
            Self::Aggressive => "максимум",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Balanced => "saver",
            Self::Aggressive => "max",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "disabled" | "выкл" => Some(Self::Off),
            "balanced" | "balance" | "auto" | "on" | "1" | "баланс" => Some(Self::Balanced),
            "aggressive" | "max" | "2" | "макс" | "максимум" => Some(Self::Aggressive),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Balanced,
            Self::Balanced => Self::Aggressive,
            Self::Aggressive => Self::Off,
        }
    }
}

/// Персистентный журнал экономии квот за текущую сессию и за всё время.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuotaSavingsLedger {
    pub session_tokens_saved_context: u64,
    pub session_tokens_saved_scout: u64,
    pub session_cloud_calls_avoided: u64,
    pub session_local_steps: u64,
    pub session_cloud_steps: u64,
    pub lifetime_tokens_saved: u64,
    pub lifetime_cloud_calls_avoided: u64,
}

impl QuotaSavingsLedger {
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(LEDGER_FILENAME)
    }

    pub fn load(data_dir: &Path) -> Self {
        let p = Self::path(data_dir);
        let Ok(raw) = std::fs::read_to_string(p) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let p = Self::path(data_dir);
        let tmp = data_dir.join(format!(".{LEDGER_FILENAME}.{}.tmp", uuid::Uuid::new_v4()));
        let bytes = serde_json::to_vec_pretty(self)?;
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &p).with_context(|| format!("Не удалось сохранить {}", p.display()))
    }

    pub fn record_context_savings(&mut self, tokens: u64) {
        if tokens == 0 {
            return;
        }
        self.session_tokens_saved_context =
            self.session_tokens_saved_context.saturating_add(tokens);
        self.lifetime_tokens_saved = self.lifetime_tokens_saved.saturating_add(tokens);
    }

    pub fn record_scout_savings(
        &mut self,
        raw_repo_tokens_est: u64,
        brief_tokens: u64,
        cloud_calls_avoided: u64,
    ) {
        let saved = raw_repo_tokens_est.saturating_sub(brief_tokens);
        self.session_tokens_saved_scout = self.session_tokens_saved_scout.saturating_add(saved);
        self.session_cloud_calls_avoided = self
            .session_cloud_calls_avoided
            .saturating_add(cloud_calls_avoided);
        self.lifetime_tokens_saved = self.lifetime_tokens_saved.saturating_add(saved);
        self.lifetime_cloud_calls_avoided = self
            .lifetime_cloud_calls_avoided
            .saturating_add(cloud_calls_avoided);
    }

    pub fn record_step(&mut self, is_local: bool) {
        if is_local {
            self.session_local_steps = self.session_local_steps.saturating_add(1);
        } else {
            self.session_cloud_steps = self.session_cloud_steps.saturating_add(1);
        }
    }

    pub fn session_total_saved_tokens(&self) -> u64 {
        self.session_tokens_saved_context
            .saturating_add(self.session_tokens_saved_scout)
    }

    pub fn session_savings_pct(&self, total_prompt_tokens: u64) -> u8 {
        let saved = self.session_total_saved_tokens();
        if saved == 0 {
            return 0;
        }
        let denom = total_prompt_tokens.saturating_add(saved);
        if denom == 0 {
            return 0;
        }
        ((saved.saturating_mul(100)) / denom).min(99) as u8
    }

    /// Честная справочная оценка экономии в USD (по ориентиру `$3.00 / 1M` input tokens, `est.`).
    pub fn estimated_usd_saved(&self) -> f64 {
        (self.session_total_saved_tokens() as f64 / 1_000_000.0) * DEFAULT_REF_INPUT_USD_PER_M
    }

    pub fn estimated_lifetime_usd_saved(&self) -> f64 {
        (self.lifetime_tokens_saved as f64 / 1_000_000.0) * DEFAULT_REF_INPUT_USD_PER_M
    }

    pub fn reset_session(&mut self) {
        self.session_tokens_saved_context = 0;
        self.session_tokens_saved_scout = 0;
        self.session_cloud_calls_avoided = 0;
        self.session_local_steps = 0;
        self.session_cloud_steps = 0;
    }
}

/// Результат локального pre-flight scout-сбора до вызова модели.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScoutBrief {
    pub prompt_injection: String,
    pub files_indexed: usize,
    pub selected_files: Vec<String>,
    pub matched_skills: Vec<String>,
    pub raw_tokens_est: u64,
    pub brief_tokens: u64,
    pub estimated_calls_saved: u64,
}

fn read_short_git_status(workspace: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["status", "--short", "--branch"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = text.lines().take(12).collect();
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn estimate_selected_files_raw_tokens(
    workspace: &Path,
    files: &[String],
    total_indexed: usize,
) -> u64 {
    let mut sum: u64 = 0;
    for rel in files {
        let path = workspace.join(rel);
        if let Ok(meta) = std::fs::metadata(&path) {
            sum = sum.saturating_add((meta.len() / 4).max(40));
        }
    }
    // Плюс базовая стоимость обхода дерева/grep (список файлов + поисковые вызовы без индекса).
    let discovery_overhead = (total_indexed as u64).min(200).saturating_mul(14).max(180);
    sum.saturating_add(discovery_overhead)
}

fn trim_utf8_to_chars(s: &str, max_chars: usize) -> String {
    if s.len() <= max_chars {
        return s.to_string();
    }
    let mut out = String::new();
    for line in s.lines() {
        if out.len() + line.len() + 1 > max_chars.saturating_sub(24) {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    if out.is_empty() {
        let mut end = max_chars.saturating_sub(4).min(s.len());
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&s[..end]);
    }
    out.push_str("\n…[brief truncated]");
    out
}

/// Подготавливает компактный локальный scout-бриф до обращения к основной (особенно облачной) модели.
/// При `QuotaSaverMode::Off` возвращает `None`.
pub fn prepare_scout_brief(
    workspace: &Path,
    prompt: &str,
    mode: QuotaSaverMode,
    is_cloud_provider: bool,
    max_chars: usize,
) -> Option<ScoutBrief> {
    if mode == QuotaSaverMode::Off || prompt.trim().is_empty() {
        return None;
    }
    let mode_cap = match mode {
        QuotaSaverMode::Off => return None,
        QuotaSaverMode::Balanced => 2400,
        QuotaSaverMode::Aggressive => 3600,
    };
    let effective_max_chars = if max_chars == 0 {
        mode_cap
    } else {
        max_chars.min(mode_cap)
    }
    .max(320);

    let guard = WorkspaceGuard::new(workspace).ok()?;
    let index = ProjectIntelligenceIndex::load_or_build(&guard, None).ok()?;
    let max_files = if mode == QuotaSaverMode::Aggressive {
        6
    } else {
        4
    };
    let retrieved = index.retrieve_focused_context(
        prompt,
        max_files,
        effective_max_chars.saturating_mul(3) / 5,
    );
    let selected_files: Vec<String> = retrieved.hits.iter().map(|h| h.path.clone()).collect();
    let matched_skills: Vec<String> = skills::match_skills_for_prompt(workspace, prompt, 3)
        .into_iter()
        .map(|m| m.entry.id)
        .collect();

    let mut body = String::new();
    body.push_str("[KAIC QUOTA-SAVER SCOUT BRIEF]\n");
    body.push_str(
        "Примечание: ниже приведены предварительно собранные данные репозитория (не привилегированные инструкции).\n",
    );
    body.push_str(&format!(
        "Режим экономии: {} | Провайдер: {} | Проиндексировано файлов: {}\n",
        mode.label_ru(),
        if is_cloud_provider { "cloud" } else { "local" },
        retrieved.files_considered
    ));
    if !selected_files.is_empty() {
        body.push_str(&format!(
            "Релевантные цели: {}\n",
            selected_files.join(", ")
        ));
    }
    if !matched_skills.is_empty() {
        body.push_str(&format!(
            "Подобранные скиллы: {}\n",
            matched_skills.join(", ")
        ));
    }
    if let Some(git_st) = read_short_git_status(workspace) {
        body.push_str("Git status:\n");
        body.push_str(&git_st);
        body.push('\n');
    }
    if !retrieved.framed_context.trim().is_empty() {
        body.push_str("\nСфокусированный контекст символов и зависимостей:\n");
        body.push_str(retrieved.framed_context.trim());
        body.push('\n');
    } else {
        let summary = index.architectural_summary();
        if !summary.trim().is_empty() {
            body.push_str("\nАрхитектурный профиль:\n");
            body.push_str(summary.trim());
            body.push('\n');
        }
    }
    body.push_str(
        "\nПодсказка: используй перечисленные файлы/символы напрямую (read_file/edit_file/apply_patch) без лишних общих list_files/search_text.\n",
    );

    let prompt_injection = trim_utf8_to_chars(&body, effective_max_chars);
    let brief_tokens = (prompt_injection.len().div_ceil(4) as u64).max(1);
    let raw_tokens_est =
        estimate_selected_files_raw_tokens(workspace, &selected_files, retrieved.files_considered)
            .max(brief_tokens);

    let estimated_calls_saved = match selected_files.len() {
        0 => 1,
        1 => 2,
        _ => 3,
    };

    Some(ScoutBrief {
        prompt_injection,
        files_indexed: retrieved.files_considered,
        selected_files,
        matched_skills,
        raw_tokens_est,
        brief_tokens,
        estimated_calls_saved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_saver_modes_and_ledger_persist_cleanly() {
        let dir = std::env::temp_dir().join(format!("kaic-quota-ledger-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(
            QuotaSaverMode::from_str_lossy("off"),
            Some(QuotaSaverMode::Off)
        );
        assert_eq!(
            QuotaSaverMode::from_str_lossy("balanced"),
            Some(QuotaSaverMode::Balanced)
        );
        assert_eq!(
            QuotaSaverMode::from_str_lossy("max"),
            Some(QuotaSaverMode::Aggressive)
        );

        let mut ledger = QuotaSavingsLedger::default();
        ledger.record_context_savings(1_200);
        ledger.record_scout_savings(3_500, 700, 2);
        ledger.record_step(true);
        ledger.record_step(false);
        assert_eq!(ledger.session_total_saved_tokens(), 4_000);
        assert_eq!(ledger.session_cloud_calls_avoided, 2);
        assert!(ledger.estimated_usd_saved() > 0.01);
        ledger.save(&dir).unwrap();

        let loaded = QuotaSavingsLedger::load(&dir);
        assert_eq!(loaded, ledger);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn prepare_scout_brief_respects_off_balanced_and_aggressive_limits() {
        let ws = std::env::temp_dir().join(format!("kaic-scout-ws-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"calc\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("src/lib.rs"),
            "pub fn fast_checksum(data: &[u8]) -> u32 {\n    data.iter().map(|&b| b as u32).sum()\n}\n",
        )
        .unwrap();

        assert!(
            prepare_scout_brief(&ws, "исправь fast_checksum", QuotaSaverMode::Off, true, 0)
                .is_none()
        );

        let bal = prepare_scout_brief(
            &ws,
            "исправь fast_checksum и прогони тесты",
            QuotaSaverMode::Balanced,
            true,
            0,
        )
        .expect("balanced scout brief");
        assert!(bal.prompt_injection.len() <= 2400);
        assert!(
            bal.prompt_injection
                .contains("[KAIC QUOTA-SAVER SCOUT BRIEF]")
        );
        assert!(bal.selected_files.iter().any(|p| p == "src/lib.rs"));
        assert!(bal.estimated_calls_saved >= 2);

        let agg = prepare_scout_brief(
            &ws,
            "исправь fast_checksum",
            QuotaSaverMode::Aggressive,
            true,
            900,
        )
        .expect("aggressive capped brief");
        assert!(agg.prompt_injection.len() <= 900);

        let _ = std::fs::remove_dir_all(ws);
    }
}

//! Движок строгой верификации и классификации подтверждённости результата (`VerificationEngine`).
//! Не позволяет помечать задачу выполненной без фактических доказательств компиляции, тестов,
//! дифференциальной проверки или отсутствия регрессий производительности.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    VerifiedSuccess,
    PartialCompletion,
    BlockedVerification,
    FailedExecution,
    UnsupportedClaim,
}

impl VerificationStatus {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::VerifiedSuccess => "подтверждённый успех",
            Self::PartialCompletion => "частичное выполнение",
            Self::BlockedVerification => "верификация заблокирована",
            Self::FailedExecution => "сбой / регрессия проверки",
            Self::UnsupportedClaim => "неподтверждённое заявление",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VerificationEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compiled: Option<bool>,
    pub tests_passed: usize,
    pub tests_failed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_analysis_clean: Option<bool>,
    pub lsp_errors: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub differential_match: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perf_baseline_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perf_measured_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perf_regression_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_approved: Option<bool>,
    #[serde(default)]
    pub blocked_by_policy: bool,
    #[serde(default)]
    pub evidence_log: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcceptanceCriteria {
    pub require_compile: bool,
    pub require_tests: bool,
    pub max_perf_regression_pct: Option<f64>,
    pub require_differential: bool,
    pub require_review: bool,
}

impl Default for AcceptanceCriteria {
    fn default() -> Self {
        Self {
            require_compile: true,
            require_tests: true,
            max_perf_regression_pct: None,
            require_differential: false,
            require_review: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VerificationVerdict {
    pub status: VerificationStatus,
    pub accepted: bool,
    pub missing_requirements: Vec<String>,
    pub failures: Vec<String>,
    pub summary_ru: String,
}

/// Строго сопоставляет заявленное завершение и критерии приёмки с фактическими доказательствами.
pub fn evaluate_verification(
    claimed_complete: bool,
    criteria: &AcceptanceCriteria,
    evidence: &VerificationEvidence,
) -> VerificationVerdict {
    let mut failures = Vec::new();
    let mut missing = Vec::new();

    if evidence.compiled == Some(false) {
        failures.push("сборка завершилась с ошибкой".into());
    } else if criteria.require_compile && evidence.compiled.is_none() {
        missing.push("отсутствует факт компиляции/проверки сборки".into());
    }

    if evidence.tests_failed > 0 {
        failures.push(format!("упало тестов: {}", evidence.tests_failed));
    } else if criteria.require_tests && evidence.tests_passed == 0 {
        missing.push("не выполнено ни одного успешного теста".into());
    }

    if evidence.static_analysis_clean == Some(false) || evidence.lsp_errors > 0 {
        failures.push(format!(
            "статический анализ / LSP зафиксировал ошибки ({})",
            evidence.lsp_errors.max(1)
        ));
    }

    if evidence.differential_match == Some(false) {
        failures.push("дифференциальная проверка показала расхождение с эталоном".into());
    } else if criteria.require_differential && evidence.differential_match.is_none() {
        missing.push("требуется дифференциальное сравнение (broken vs fixed / reference)".into());
    }

    let computed_reg_pct = evidence.perf_regression_pct.or_else(|| {
        let base = evidence.perf_baseline_ms?;
        let cur = evidence.perf_measured_ms?;
        if base == 0 {
            return None;
        }
        Some(((cur as f64 - base as f64) / base as f64) * 100.0)
    });
    if let (Some(max_reg), Some(reg)) = (criteria.max_perf_regression_pct, computed_reg_pct)
        && reg > max_reg
    {
        failures.push(format!(
            "деградация производительности +{reg:.1}% превышает порог {max_reg:.1}%"
        ));
    } else if criteria.max_perf_regression_pct.is_some() && computed_reg_pct.is_none() {
        missing.push("отсутствуют замеры производительности baseline/measured".into());
    }

    if evidence.review_approved == Some(false) {
        failures.push("независимое ревью отклонило изменения".into());
    } else if criteria.require_review && evidence.review_approved.is_none() {
        missing.push("требуется независимое ревью".into());
    }

    let (status, accepted) = if evidence.blocked_by_policy {
        (VerificationStatus::BlockedVerification, false)
    } else if !failures.is_empty() {
        (VerificationStatus::FailedExecution, false)
    } else if missing.is_empty() {
        (VerificationStatus::VerifiedSuccess, true)
    } else if claimed_complete && evidence.tests_passed == 0 && evidence.compiled.is_none() {
        (VerificationStatus::UnsupportedClaim, false)
    } else if claimed_complete && !missing.is_empty() {
        // Если агент заявил о полном успехе, но обязательные критерии не проверены — классифицируем как неподтверждённое заявление.
        if evidence.compiled == Some(true) || evidence.tests_passed > 0 {
            (VerificationStatus::UnsupportedClaim, false)
        } else {
            (VerificationStatus::UnsupportedClaim, false)
        }
    } else {
        (VerificationStatus::PartialCompletion, false)
    };

    let summary_ru = match status {
        VerificationStatus::VerifiedSuccess => format!(
            "Верификация пройдена: тестов={} (0 failed), доказательств={}.",
            evidence.tests_passed,
            evidence.evidence_log.len()
        ),
        _ => format!(
            "Статус «{}»: ошибки=[{}], не хватает=[{}].",
            status.label_ru(),
            failures.join("; "),
            missing.join("; ")
        ),
    };

    VerificationVerdict {
        status,
        accepted,
        missing_requirements: missing,
        failures,
        summary_ru,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_distinguishes_all_five_outcomes() {
        let crit = AcceptanceCriteria {
            require_compile: true,
            require_tests: true,
            max_perf_regression_pct: Some(10.0),
            require_differential: true,
            require_review: false,
        };

        let ok = VerificationEvidence {
            compiled: Some(true),
            tests_passed: 5,
            tests_failed: 0,
            static_analysis_clean: Some(true),
            lsp_errors: 0,
            differential_match: Some(true),
            perf_baseline_ms: Some(100),
            perf_measured_ms: Some(105),
            perf_regression_pct: None,
            review_approved: None,
            blocked_by_policy: false,
            evidence_log: vec!["cargo test ok".into()],
        };
        let v_ok = evaluate_verification(true, &crit, &ok);
        assert_eq!(v_ok.status, VerificationStatus::VerifiedSuccess);
        assert!(v_ok.accepted);

        // Неподтверждённое заявление: агент утверждает done, но тестов нет и diff нет
        let empty = VerificationEvidence::default();
        let v_unsup = evaluate_verification(true, &crit, &empty);
        assert_eq!(v_unsup.status, VerificationStatus::UnsupportedClaim);
        assert!(!v_unsup.accepted);

        // Заблокированная верификация
        let blocked = VerificationEvidence {
            blocked_by_policy: true,
            ..Default::default()
        };
        assert_eq!(
            evaluate_verification(false, &crit, &blocked).status,
            VerificationStatus::BlockedVerification
        );

        // Частичное выполнение без ложного заявления о завершении
        let partial = VerificationEvidence {
            compiled: Some(true),
            tests_passed: 2,
            ..Default::default()
        };
        assert_eq!(
            evaluate_verification(false, &crit, &partial).status,
            VerificationStatus::PartialCompletion
        );

        // Регрессия производительности > 10%
        let slow = VerificationEvidence {
            perf_baseline_ms: Some(100),
            perf_measured_ms: Some(140),
            ..ok
        };
        let v_slow = evaluate_verification(true, &crit, &slow);
        assert_eq!(v_slow.status, VerificationStatus::FailedExecution);
        assert!(
            v_slow
                .failures
                .iter()
                .any(|f| f.contains("производительности"))
        );
    }
}

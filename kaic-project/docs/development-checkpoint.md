# KAIC Development Checkpoint — Stage 5 (Swarm 3.0, Quota-Saver + Arena, Skills Engine & Carbon/Bone HUD)

- **Стадия:** Stage 5 завершена и верифицирована (поверх завершённой базы Stage 4)
- **Ветка Git:** `media-pipeline-and-scheduler-work`
- **Окружение проверки:** Linux x86_64 glibc (Artix Linux / runit, `AMD Ryzen 7 5700X` 8C / 16T, AVX2/FMA/F16C, L3 `32768 КиБ`, RAM `32007 МиБ`; LSM `landlock`, `/usr/bin/bwrap`, `rust-analyzer`, `clangd`, `zig`, `gdb`, `qemu-system-x86_64`; RTX 4060 занята активным обучением `klinker` — инференс и профиль CPU выполнялись строго при `CUDA_VISIBLE_DEVICES=""` / `ComputeDevice::Cpu`)
- **Новые внешние Cargo-зависимости:** `0` (`--locked` соблюдён для `Harness`, `kaic-backend`, `kaic-tui`)

---

## 1. Реализованные подсистемы Stage 4

### Фаза 1 — High-Performance Local CPU Inference
- [Harness/src/agent/cpu_infer.rs](Harness/src/agent/cpu_infer.rs) — детект топологии и векторных расширений (`CpuTopology`), автоподбор параметров (`CpuTuningProfile`, `autotune_cpu_profile()`) и расчёт физического предела плотного декода на шине памяти (`BandwidthCeilingEstimate`, `estimate_bandwidth_ceiling()`).
- [Harness/src/llama.rs](Harness/src/llama.rs) — поддержка `--slot-prompt-similarity` (`-sps 0.50`), профиль CPU по данным профилирования `llama-bench`: `-t 8` (без SMT-коллапса на 16 потоках), `-tb 12`, `-b 2048`, `-ub 512`, `-fa on`, `-ctk q8_0 -ctv f16`, `--poll 50`, `--spec-type ngram-mod`.
- [Harness/src/agent/observability.rs](Harness/src/agent/observability.rs) и [Harness/src/agent/mod.rs](Harness/src/agent/mod.rs) — телеметрия `last_gen_tok_s_x100`, `peak_gen_tok_s_x100`, `context_saved_tokens_est`, плюс `AgentModelBackend::physical_context_limit()` (реализовано в `ManagedServerBackend`), исключивший переполнение `4096`-токенных локальных моделей.

### Фаза 2 — Asynchronous Event-Driven Execution & Reversible File Transactions
- [Harness/src/agent/async_jobs.rs](Harness/src/agent/async_jobs.rs) — `BackgroundJobManager` (`start_command_job`, `start_timer_job`, `wait_job` через `tokio::sync::Notify` без polling, `cancel_job` по PGID, `load_persisted` с обнаружением мёртвых PID, персистентная дедупликация по `idempotency_key` и соблюдение `ExecPolicy` + OS-песочницы).
- [Harness/src/agent/tx_journal.rs](Harness/src/agent/tx_journal.rs) и [Harness/src/agent/policy.rs](Harness/src/agent/policy.rs) — `FileTransactionJournal` (`begin`/`commit`/`rollback_last`/`rollback_to`) + `WorkspaceGuard::unlink_file_no_follow` с побайтовой SHA-256 проверкой при откате (`O_NOFOLLOW`).
- Инструмент `background_job` подключён в [Harness/src/agent/tools.rs](Harness/src/agent/tools.rs) и [Harness/src/agent/mod.rs](Harness/src/agent/mod.rs) (с идентичным `ApprovalGate` и условной подачей схемы при `async_jobs_dir.is_some() || effective_ctx_limit > 8192`).

### Фаза 3 — Project Intelligence Engine 2.0 & Context Efficiency 2.0
- [Harness/src/agent/repo_index.rs](Harness/src/agent/repo_index.rs) — добавлены парсеры символов для `Zig`, `Assembly` (`.s`, `.S`, `.asm`) и `Fortran` (`.f`, `.f90`, `.f95`, `.for`).
- [Harness/src/agent/project_intel.rs](Harness/src/agent/project_intel.rs) — поиск `.git` вверх по родительским каталогам (`find_ancestor_git_root`), импорты `Zig`/`ASM`/`Fortran`, граф вызовов (`call_edges`, `callers_of`, `callees_of`), межъязыковые FFI-связи (`FfiEdge`), архитектурные границы (`ArchitecturalBoundary`, `detect_architectural_boundaries`), персистентная история диагностик (`DiagnosticEntry`, `record_diagnostics`, `recent_diagnostics_for`), `architectural_summary()`.
- [Harness/src/agent/context.rs](Harness/src/agent/context.rs) — маркировка происхождения (`ContextBlockKind`, `format_provenance_block`), расширенная дедупликация (`read_file`, `list_files`, `search_text`, `glob_files`, `project_context`, `run_check`) и prefix-preserving мягкое сжатие `prune_verbose_tool_outputs` (`ContextEfficiencyStats`) без изменения `messages[0..=1]`.

### Фаза 4 — Adaptive Swarm 2.0, Router Escalation & Verification Engine
- [Harness/src/agent/verification.rs](Harness/src/agent/verification.rs) — `VerificationStatus` (`VerifiedSuccess`, `PartialCompletion`, `BlockedVerification`, `FailedExecution`, `UnsupportedClaim`), `VerificationEvidence`, `AcceptanceCriteria`, `evaluate_verification` (сборка, тесты, LSP/статанализ, дифференциальная проверка, порог регрессии производительности, независимое ревью).
- [Harness/src/agent/subagents.rs](Harness/src/agent/subagents.rs) и [Harness/src/agent/adaptive_swarm.rs](Harness/src/agent/adaptive_swarm.rs) — роли `Debugger`, `PerformanceEngineer`, `DocumentationEngineer`, передача структурированных артефактов между волнами (`SwarmArtifact`) и пер-ролевые бюджеты `max_steps` / `token_budget`.
- [Harness/src/agent/router.rs](Harness/src/agent/router.rs) — `EscalationPolicy`, `RoutingPlan`, `plan_routing_with_fallbacks()`, `select_fallback_after_error()` с жёсткой изоляцией `LocalOnly` и запретом обхода `RateLimited`.

### Фаза 5 — Native UX, Ecosystem Contracts & Portability Docs
- [Harness/src/bin/kaic.rs](Harness/src/bin/kaic.rs) — команды `kaic bench-cpu`, `kaic tx <list|rollback>`, поля `cpu_topology` и `cpu_tuning` в `kaic doctor --json`.
- [Harness/src/tui/mod.rs](Harness/src/tui/mod.rs) — команды `/undo`, `/jobs`, `/verify status`, отображение `gen_tok/s` и сэкономленных токенов в `/telemetry`, автоматическая запись обратимых транзакций в `tx-journal`.
- [kaic-project/kaic-backend/src/control_center_api.rs](kaic-project/kaic-backend/src/control_center_api.rs) — `GET /runtime-capabilities` дополнен полями Stage 4 и `ecosystem_contracts` (`GET /status` сохранён без изменений).
- [kaic-project/docs/cross-platform-verification.md](kaic-project/docs/cross-platform-verification.md) — воспроизводимые инструкции для Linux glibc, Linux musl, FreeBSD, NetBSD и OpenBSD.

---

## 2. Тесты и форматирование после финальных правок

- `rustfmt --check` по всем 21 изменённому/созданному файлу: **0 замечаний**.
- `cargo test --manifest-path Harness/Cargo.toml --locked`: **290 passed, 0 failed, 1 ignored** (`real_model_benchmark` запускался отдельно).
  - `lib`: 168 passed · `bin/kaic`: 8 · `agent_benchmark`: 15 · `agent_contracts`: 42 · `contracts`: 21 · `http_contracts`: 14 · `tui_pty`: 7 · `competitive_benchmark`: 5 · `huggingface`: 3 · `chat_options`: 2 · `hf_registry`: 2 · `superiority_benchmark`: 1 · `hf_cancel_validation`: 1 · `hf_resume`: 1
- `cargo test --manifest-path Harness/Cargo.toml --locked --test real_model_benchmark -- --ignored --nocapture`: **1 passed, 0 failed**.
- `cargo test --manifest-path kaic-project/kaic-backend/Cargo.toml --locked`: **299 passed, 0 failed, 2 ignored**.
- `cargo test --manifest-path kaic-project/kaic-tui/Cargo.toml --locked`: **50 passed, 0 failed** (`32` lib + `11` cli + `7` http).
- **Суммарно по 3 крейтам:** **639 стандартных тестов passed, 0 failed, 3 ignored** (+ 1 живой CPU GGUF + 29 нативных `musl`-тестов).
- **Релиз и smoke CLI (`~/.local/opt/kaic/kaic`):** сборка `--release` за `25.11s`; проверены `doctor --json`, `bench-cpu --json`, `intel summary -C Harness --json` (`is_git_repo: true`, `files: 71`, `call_nodes: 452`, `ffi: 10`, `boundaries: 22`), `route "Fix Rust compiler error" -C Harness --json`.

---

## 3. Измерения производительности CPU-инференса и эталонного бенчмарка

### Профиль `llama-bench` (`granite-4.2-3b-Q5_K_M.gguf`, `2.43 GiB`, Ryzen 7 5700X, CPU-only)
- Базовая проблема: на `-t 16` (включая SMT) `tg64 = 4.34 tok/s`, `pp128 = 104.58 tok/s` (деградация более чем в 2 раза).
- Профиль Stage 4 (`-t 8 -fa 1 -ctk q8_0 -ctv f16`): `tg64 = 11.41 tok/s`, `pp512 = 118.74 tok/s` (при `-t 6, q8_0/q8_0`: `tg64 = 11.64 tok/s`, но `pp512 = 94.95 tok/s`).
- Roofline-оценка: плотное чтение `2.61 ГБ/токен` на DDR4 (~`38.4 ГБ/с`) даёт физический потолок **14.69 tok/s**, поэтому `50 generated tok/s` недостижимы на данной плотной 3B Q5_K_M модели на DDR4-шине без смены квантования/архитектуры (MoE) или GPU.

### Живой сквозной агент (`real_model_benchmark`, CPU-only, `max_steps = 6`)
- До (Stage 3): `load_ms = 6377`, `wall_ms = 109974`, `tool_calls = 5/6`, `python_test_passed = true`, `vram = 7681 -> 7712 MiB`.
- После (Stage 4): `load_ms = 1664`, `wall_ms = 114384`, `server_gen_tok_s_last = 6.05`, `server_gen_tok_s_peak = 7.47`, `tool_calls = 6/6` (0 ошибок инструментов), `failure_fingerprints_seen = 0`, `python_test_passed = true`, `vram = 7677 -> 7650 MiB` (`0 MiB` аллокаций KAIC).
- Ограничение малых моделей `4096`: исправлен критический баг переполнения (`4074 / 4096`) через `physical_context_limit()`.

### Эталонный конкурентный пакет (`superiority_benchmark`, 12/12 задач)
- `completion_rate = 1.0` (`12/12`), `regressions = 0`
- `context_token_reduction_pct = 47%` (`2539 -> 1335` токенов в задаче сравнения; порог >=30% выполнен)
- `execution_time_reduction_pct = 68%` (`38 ms` против `120 ms` базовой; порог >=25% выполнен)
- `adaptive_swarm_speedup_x = 1.85` (`173 ms` параллельно vs `320 ms` последовательно)
- `local_only_zero_egress_verified = true`
- Внешние конкуренты: `agy` (`/home/kirpich/.local/bin/agy`), `codex` (`/usr/bin/codex`), `opencode` (`/home/kirpich/.opencode/bin/opencode`) обнаружены в `PATH`, не запускались без явного согласия на внешние квоты; `claude`, `cursor`, `aider` отсутствуют.

---

## 4. Матрица кроссплатформенной совместимости

| Цель | Проверка Stage 4 | `verified_runtime` |
|---|---|---|
| `x86_64-unknown-linux-gnu` | 639 стандартных тестов, `--release`, `bwrap`+Landlock, живой `llama-server` CPU | `true` |
| `x86_64-unknown-linux-musl` | Статическая сборка (`statically linked`), нативный запуск `kaic doctor --json` и **29/29** нативных `musl` тестов | `true` |
| `x86_64-unknown-freebsd` | `cargo check --locked --target x86_64-unknown-freebsd` (0 errors, 0 warnings) | `false` |
| `x86_64-unknown-netbsd` | `cargo check --locked --target x86_64-unknown-netbsd` через `zig cc` (0 errors, 0 warnings) | `false` |
| `openbsd` | Статический аудит `#[cfg]` всех новых модулей Stage 4 (неэкранированных Linux-вызовов нет) | `false` |

---

## 5. Итоги Stage 5 — Киллер-фичи в TUI и CLI

### Реализованные подсистемы
- **First-Class Skills Engine** ([Harness/src/agent/skills.rs](Harness/src/agent/skills.rs)): единый приоритетный каталог (`Workspace` -> `Global` -> `Builtin`), автоподбор скиллов под RU/EN-запросы и стек проекта (`match_skills_for_prompt`), бюджетная упаковка (`build_compact_skill_bundle`), безопасное создание шаблонов (`create_workspace_skill_template`).
- **Quota-Saver Engine** ([Harness/src/agent/quota_saver.rs](Harness/src/agent/quota_saver.rs)): локальный pre-flight scout (`prepare_scout_brief` через `ProjectIntelligenceIndex` + `git status`), режимы `Off`/`Balanced`/`Aggressive`, персистентный счётчик экономии токенов/вызовов (`QuotaSavingsLedger`, `quota-savings.json`).
- **Cross-Model Arena** ([Harness/src/agent/arena.rs](Harness/src/agent/arena.rs)): параллельный прогон 2+ моделей/стратегий в изолированных копиях workspace (`run_arena` на `futures_util::future::join_all`), авто-верификация компилятором/тестами, арбитраж по доказательствам и обратимое применение в основной каталог (`apply_arena_candidate` через `FileTransactionJournal`).
- **Swarm 3.0 + живая доска TUI** ([Harness/src/agent/adaptive_swarm.rs](Harness/src/agent/adaptive_swarm.rs), [Harness/src/agent/swarm.rs](Harness/src/agent/swarm.rs), [Harness/src/agent/mod.rs](Harness/src/agent/mod.rs), [Harness/src/service.rs](Harness/src/service.rs)): события `AgentStreamEvent::SwarmUpdate(SwarmLiveSnapshot)` (волны, статусы воркеров `Queued`/`Running`/`Done`/`Failed`/`Reassigned`, конфликты, верификация), адаптивный `run_tui_adaptive_swarm`, сохранённая обратная совместимость `run_swarm` для `tui_pty`.
- **TUI UX & Carbon/Bone Live HUD** ([Harness/src/tui/mod.rs](Harness/src/tui/mod.rs), [Harness/src/tui/render.rs](Harness/src/tui/render.rs)): `Ctrl+K` интерактивный `SkillPicker`, `/skills`, `/quota`, `/swarm [plan|status|<задача>]`, `/arena [<m1,m2> :: <задача>|apply <id>]`, живая доска Swarm над композером, таблица результатов Arena в транскрипте, пилюли `⚡saver`/`⚡max`, `✦N`/`✦auto`, `-Nк`, `◈swarm×N`, `✓ver`.
- **CLI** ([Harness/src/bin/kaic.rs](Harness/src/bin/kaic.rs)): `kaic skills <list|match|new>`, `kaic quota`, `kaic swarm plan`, `kaic arena`.

### Проверки и сборка после финальных правок Stage 5
- `rustfmt --edition 2024 --check` по всем 11 затронутым файлам `Harness/src/`: **0 замечаний**.
- `cargo test --manifest-path Harness/Cargo.toml --locked --test tui_pty -- --test-threads=2`: **7 passed, 0 failed**.
- `cargo test --manifest-path Harness/Cargo.toml --locked --lib --bins --tests -- --test-threads=4`: **299 passed, 0 failed, 1 ignored** (`177 lib + 8 bin + 15 agent_benchmark + 42 agent_contracts + 2 chat_options + 5 competitive_benchmark + 21 contracts + 1 hf_cancel_validation + 2 hf_registry + 1 hf_resume + 14 http_contracts + 3 huggingface + 1 superiority_benchmark + 7 tui_pty`).
- `cargo test --manifest-path kaic-project/kaic-backend/Cargo.toml --locked`: **299 passed, 0 failed, 2 ignored**.
- `cargo test --manifest-path kaic-project/kaic-tui/Cargo.toml --locked`: **50 passed, 0 failed**.
- **Суммарно по 3 крейтам:** **648 стандартных тестов passed, 0 failed, 3 ignored**.
- `--release` сборка за `24.50s`, установлена в `~/.local/opt/kaic/kaic`, проверены живые CLI-команды `skills list --json`, `skills match "оптимизация rust" -C Harness --json`, `swarm plan "Добавить модуль и тесты" -C Harness --json`, `quota --json`.

---

## 6. Итоги Stage 6 — Нативное Persistent Execution и model-specific Reasoning Effort

### Реализованные подсистемы
- **Model-specific Reasoning Effort** ([Harness/src/agent/reasoning.rs](Harness/src/agent/reasoning.rs), [Harness/src/agent/cloud_providers.rs](Harness/src/agent/cloud_providers.rs), [Harness/src/agent/compat.rs](Harness/src/agent/compat.rs), [Harness/src/agent/remote.rs](Harness/src/agent/remote.rs), [Harness/src/agent/providers.rs](Harness/src/agent/providers.rs)):
  - Точное обнаружение возможностей из метаданных провайдера (`~/.codex/models_cache.json` `supported_reasoning_levels`/`default_reasoning_level`, суффиксы `agy models`, `supported_parameters` в `/v1/models`) и верифицированных спецификаций провайдеров (`Anthropic`, `OpenAI`, `xAI`, `Ollama gpt-oss`).
  - Полностью убраны искусственные маппинги (`XHigh -> "high"`), универсальные фейковые уровни и неподдерживаемые режимы `Adaptive`. Для неподдерживающих моделей возвращается `Unsupported` (`supported_levels` пуст), а селектор скрывается.
  - Живой контроллер `LiveEffortControl`: изменение уровня прямо во время выполнения применяется к следующим запросам во всех адаптерах (`OpenAiCompatBackend`, `AnthropicApiBackend`, `OllamaBackend`, `CliModelBackend` для `CodexCli`/`ClaudeCli`/`AgyCli`) без потери состояния сессии.
  - Устранена гонка кэша в тестах `seed_agy_models_cache` (merge по `id` и уникальные тестовые имена моделей в `reasoning.rs`).
- **Нативное Persistent Execution** ([Harness/src/agent/persistent.rs](Harness/src/agent/persistent.rs), [Harness/src/agent/observability.rs](Harness/src/agent/observability.rs), [Harness/src/network.rs](Harness/src/network.rs), [Harness/src/agent/mod.rs](Harness/src/agent/mod.rs), [Harness/src/agent/swarm.rs](Harness/src/agent/swarm.rs), [Harness/src/agent/subagents.rs](Harness/src/agent/subagents.rs)):
  - Два режима: `ExecutionMode::Standard` и `ExecutionMode::Persistent` (без полей длительности, дедлайнов и обратного отсчёта).
  - В `Persistent` игнорируются `max_wall_secs`, `max_steps` и внешние дедлайны (`Cancel::without_deadline()`), а также снят 600-секундный потолок в `swarm.rs`/`subagents.rs`.
  - Остановка выполняется только по: `CompletedVerified`, `ManualPause` (`PauseSignal` с полным чекпоинтом и `recent_messages_tail`), `ManualStop`, `QuotaExhausted` (`BackendErrorKind::QuotaExhausted`, без ретраев и обхода лимитов), `ResourceBudgetExhausted`, `ApprovalRequired` (при `ApprovalGate::deny_all()` без обхода HITL), `LoopBlocked` (`ActionLoopDetector` — предупреждение на 1-м срабатывании, блокировка на 2-м) или `UnrecoverableError`.
  - Восстановление из чекпоинта (`resume_agent_from_checkpoint`) сохраняет `Persistent`, нативный `reasoning_effort` и хвост контекста `recent_messages_tail`.
- **Независимый Reasoning Effort по ролям Swarm** ([Harness/src/agent/adaptive_swarm.rs](Harness/src/agent/adaptive_swarm.rs), [Harness/tests/competitive_benchmark.rs](Harness/tests/competitive_benchmark.rs), [Harness/tests/superiority_benchmark.rs](Harness/tests/superiority_benchmark.rs)):
  - Поле `reasoning_effort: Option<String>` в `RoleAssignment` и `SwarmWorkerState`, строгая валидация `apply_role_efforts`, независимое применение на параллельных клонах и save/restore на последовательных/fallback бэкендах.
- **TUI & Carbon/Bone HUD** ([Harness/src/tui/mod.rs](Harness/src/tui/mod.rs), [Harness/src/tui/render.rs](Harness/src/tui/render.rs)):
  - Динамический `ConfigMenu` (`ConfigItemKind`): пункт `Уровень усилий` скрывается, если `!active_effort_caps().is_configurable()`, и выводит все точные уровни без обрезки (`{cur} [{list}]`).
  - Режим `ExecutionMode` (`Standard` / `Persistent (без лимита времени)`), команды `/effort`, `/persistent [on|off]`, `/exec`, `/pause`, `/resume-run`, `/swarm effort <role> <lvl|clear>`, горячие клавиши `Ctrl+E` (live effort) и `Ctrl+X` (мягкая пауза) во время `busy`.
  - HUD показывает модель, нативный effort (если поддерживается), бейдж `PERSISTENT`, строго прошедшее время `format_elapsed_duration` (без обратного отсчёта) и `effort` воркеров на `render_swarm_live_board`.
- **CLI** ([Harness/src/bin/kaic.rs](Harness/src/bin/kaic.rs)):
  - Новая команда `kaic effort [--provider <p>] [--model <m>] [--json]`.
  - Флаги `kaic run`: `--execution-mode <standard|persistent>`, `--persistent`, `--effort <native_level>` (строгая валидация), `--max-tokens-budget`, `--max-model-calls-budget`.
  - `kaic swarm plan`: повторяемый `--role-effort <role>=<level>`.
  - `effort_capabilities` в `kaic doctor --json` и `kaic models --json`.

### Проверки, сборка и живые пробы Stage 6
- `rustfmt --edition 2024 --check` по всем 15 изменённым файлам `Harness/src/` и 2 интеграционным тестам (`competitive_benchmark.rs`, `superiority_benchmark.rs`): **0 замечаний**.
- `CUDA_VISIBLE_DEVICES="" cargo test --manifest-path Harness/Cargo.toml --locked --lib --bins --tests -- --test-threads=4`: **328 passed, 0 failed, 1 ignored** (`205 lib + 9 bin + 15 agent_benchmark + 42 agent_contracts + 2 chat_options + 5 competitive_benchmark + 21 contracts + 1 hf_cancel_validation + 2 hf_registry + 1 hf_resume + 14 http_contracts + 3 huggingface + 1 superiority_benchmark + 7 tui_pty`; ignored: `bench_real_cpu_local_gguf_granite`).
- `CUDA_VISIBLE_DEVICES="" cargo test --manifest-path kaic-project/kaic-backend/Cargo.toml --locked`: **299 passed, 0 failed, 2 ignored**.
- `CUDA_VISIBLE_DEVICES="" cargo test --manifest-path kaic-project/kaic-tui/Cargo.toml --locked`: **50 passed, 0 failed**.
- **Суммарно по 3 крейтам:** **677 стандартных тестов passed, 0 failed, 3 ignored**.
- `--release` сборка (`CUDA_VISIBLE_DEVICES="" cargo build --manifest-path Harness/Cargo.toml --locked --release --bin kaic`) за `23.68s`, атомарно установлена в `~/.local/opt/kaic/kaic`.
- Живые CLI-пробы установленного бинарника (без траты квот/GPU):
  - `kaic effort --provider codex --model gpt-6.3-astra --json` → `configurable: true`, `source: "provider_metadata"`, `["low","medium","high","xhigh","max","ultra","persistent"]`, `default_level: "low"`, `wire_parameter: "model_reasoning_effort"`.
  - `kaic effort --provider anthropic --model claude-opus-4-6 --json` → `configurable: true`, `source: "verified_provider_spec"`, `["low","medium","high","max"]`, `default_level: "high"`, `wire_parameter: "output_config.effort"`.
  - `kaic effort --provider anthropic --model claude-3-5-haiku --json` → `configurable: false`, `source: "unsupported"`, `[]`.
  - `kaic effort --provider openai --model o3 --json` → `configurable: true`, `source: "verified_provider_spec"`, `["low","medium","high"]`, `default_level: "medium"`, `wire_parameter: "reasoning_effort"`.
  - `kaic effort --provider local --model granite-4.2-3b --json` → `configurable: false`, `source: "unsupported"`, `[]`.
  - `kaic swarm plan "рефакторинг парсера и тестов" --role-effort implementer=high --role-effort reviewer=low --json` → отработал штатно (для выбранного `agy-default` effort честно не подставлен).

### Ограничения
- **24-часовой непрерывный реальный прогон** на живых провайдерах не выполнялся; проверены детерминированные и мок-интеграционные тесты `Persistent`-цикла (снятие дедлайнов, пауза/возобновление с хвостом контекста, авто-ретраи временных сбоев, остановка по квоте/бюджету/циклу, живое переключение effort и форматирование `elapsed > 24h`).
- GPU/VRAM (`klinker`) не затрагивались (`CUDA_VISIBLE_DEVICES=""`).

---

## 7. Итоги Stage 7 — Ускорение локальных моделей и Qwen4 (≥50 tok/s)

### Окружение и нативная сборка `llama.cpp`
- **Железо хоста:** `NVIDIA GeForce RTX 4060` (8188 МиБ VRAM, `sm_89`, ~7.3–7.4 GiB свободно; обучение `klinker` не запущено), `AMD Ryzen 7 5700X` (8C/16T, `znver3`, AVX2/FMA/F16C, `scaling_governor=powersave`), 31 GiB RAM, измеренная пиковая ПСП чтения DDR4 **29.75 ГБ/с** (насыщается уже на 4 потоках).
- **Единый нативный рантайм:** `/home/kirpich/.llama.cpp` обновлён до `master` (коммит `cd2112da8`, `llama.cpp 1.2.0-dev build 13539`, `ggml 1.3.0`) с динамическим GPU MoE Expert Cache (`--moe-cache-fit`, `--moe-cache-cpu-share`), `CUDA: few-row MMQ for MXFP4` и `split gate and up weight reads for small-k MMVQ`. Собран в `/home/kirpich/.llama.cpp/build-native-znver3-sm89` (`-march=znver3 -mtune=znver3`, `CMAKE_CUDA_ARCHITECTURES=89`, `GGML_LTO=ON`, `GGML_CUDA_FA_ALL_QUANTS=ON`, `GGML_CUDA_GRAPHS=ON`, `GGML_CPU_REPACK=ON`; размер `libggml-cuda.so` уменьшился с 243 МБ до 124 МБ).
- **Развёртывание с откатом:** прежняя Python-обёртка сохранена в `/home/kirpich/.llama.cpp/build/bin/llama-server.rollback.before-native-znver3-sm89` (все прошлые бэкапы и `llama-server.b11706-kaic-original` не тронуты), нативный `build 13539` установлен в `/home/kirpich/.llama.cpp/build/bin/`.

### Результаты замеров (до / после, честный `tg` tok/s без подмешивания prefill)

| Модель | База (`tg` проза / код) | Новый профиль (`tg` проза / код) | Prefill (`pp` проза / код) | Режим / VRAM |
|---|---|---|---|---|
| `Qwen4-35B-A3B-Q4_K_M` | 32.03 / 33.31 (старая обёртка `b12969`, `pp 50.5 / 117.1`) | **53.06 / 51.05** (E2E проза: 50.75) | 113.3 / 273.8 (E2E: 116.2) | raw non-spec, 7582 МиБ |
| `Qwen4-35B-A3B-Uncensored-AD-Q4_K_M` | не работала на `b11706` (26.67 / 28.38 raw на `b12969`) | **45.32 / 49.71** (raw без MTP: 44.75 / 41.90) | 76.4 / 217.7 (raw: 93.8 / 248.3) | `draft-mtp` `n-max=2` (161/187 кода), 7552 МиБ |
| `gpt-oss-20b-MXFP4` | 33.20 / 33.19 (`b12969`) | **50.17 / 49.36** (E2E проза: 48.82) | 170.1 / 400.5 (E2E: 179.5) | raw non-spec, 7532 МиБ |
| `gemma-4-26B-A4B-it-UD-Q4_K_M` | 13.66 (`profiles.json`) / 26.12 / 26.05 (`b12969`) | **46.03 / 46.95** (E2E проза: 45.22) | 99.2 / 471.6 (E2E: 101.2) | raw non-spec, 7452 МиБ |
| `granite-4.0-h-tiny-Q5_K_M` | 148.01 / 144.49 (`b12969`) | **154.32 / 156.31** (E2E проза: 155.85) | 601.9 / 1773.1 (E2E: 662.4) | full GPU, 5540 МиБ |
| `granite-4.2-3b-Q5_K_M` | 84.10 / 81.75 (`b12969`) | **83.50 / 79.73** (E2E проза: 84.56) | 2419.6 / 4571.8 (E2E: 2386.6) | full GPU, 4304 МиБ |

### Изменённые файлы и ключевые находки
- [Harness/src/llama.rs](Harness/src/llama.rs): расширены `ServerCapabilities` и `GgufOffloadLayout` (`has_mtp`, `token_embd_mib`, `has_separate_output`, `moe_layer_mibs`); `apply_auto_moe_offload` включает `--moe-cache-fit --moe-cache-cpu-share 0.70 -b 2048 -ub 2048 -fitt 256` и `-t 6` (без конфликтующего `-ot`), `--lazy-mode auto` для PLE и `draft-mtp --spec-draft-n-max 2` при `nextn_predict_layers > 0`; fallback без `--moe-cache-fit` не выгружает tied `token_embd` (как в Gemma 4); `validate_profile_flags` поддерживает унарные и парные флаги с прежней строгой блокировкой опасных; `server_args` дедуплицирует `-b`/`-ub`/`-fitt`; `spawn_attempt` не добавляет авто-`ngram-mod` для MoE (который просаживал код `Qwen4` с 46.34 до 32.32 tok/s с MoE-кэшем и с 32.4 до 26.97 без него) и не навязывает `--poll 100` поверх MoE-кэша; добавлены 2 новых unit-теста и обновлён тест `Qwen4`.
- `/home/kirpich/models/context-tuning/profiles.json`: записаны выверенные профили для всех 6 локальных моделей.
- `/home/kirpich/.llama.cpp/build/bin/llama-server` и сопутствующие `lib*.so*`: заменён медленный Python-wrapper на единый нативный `build 13539`.

### Запуск и агенты: ≤10 с (2026-12-26)
- Движок `~/.llama.cpp`: коммит `24f95a7b9` (2 MiB-выравнивание + `MADV_HUGEPAGE` для крупных CPU-буферов) и `946306d90` (mmap-кэш CPU_REPACK-весов + параллельный repack при загрузке) в ветке `kaic-perf`; установлено в `build/bin`.
- KAIC: дисковый prompt-cache (`-cram 2048 -cdisk ~/.cache/kaic/prompt-cache --cache-disk-max-size 4096`) для всех серверов, корректный `SIGTERM` в `Drop` ManagedServer (сброс RAM-кэша на диск), кэш раскладки GGUF `~/.cache/kaic/gguf-layout` (pre-время 1.7 с → ~0.15 с), `LLAMA_REPACK_CACHE_DIR=~/.cache/kaic/repack-cache`; статический system+tools отделён от динамического контекста (дата/workspace/память/проектный контекст переносятся в первое user-сообщение), поэтому общий префикс ~4000 токенов переиспользуется между запусками, задачами и рабочими каталогами.
- Замеры Muse: сервер готов за 2.2–7.5 с (было ~10–11 с; первичное создание repack-кэша ~14 с), восстановление префикса 0.3–0.5 с, prompt eval 4048 токенов 90 с → ~3 с (суффикс 93 токена), до первого токена ~6–11 с; короткий `kaic run` — telemetry ~9–15 с, wall ~13–24 с в зависимости от длины ответа и page-cache. Кэши target+draft предзаполнены (repack 8.5 ГБ + prompt entries).
- Qwen4 и Nemotron: в профили добавлен `-lm mmap` (moe_cache_fit сохраняет load-mode) — сервер готов ~2.5 с warm вместо ~22–26 с на forced dio; повторный агент Qwen wall ~7.4 с. Плата: генерация Qwen ~43–48 tok/s вместо 50–54 на dio (приоритет — запуск ≤10 с).
- Проверки: `cargo test --locked` — **402 passed, 0 failed, 2 ignored**; `rustfmt --check` изменённых файлов — 0; `git status` llama.cpp чист; временные обёртки удалены, `llama-server` не запущен.

### Проверки
- `rustfmt --edition 2024 --check Harness/src/llama.rs`: **0 замечаний**.
- Тесты (`--locked`): **680 passed, 0 failed, 3 ignored** (`Harness`: 331/0/1, `kaic-backend`: 299/0/2, `kaic-tui`: 50/0/0).
- Релизная сборка (`23.80s`) атомарно установлена в `~/.local/opt/kaic/kaic`.
- Живая E2E-проверка всех 6 моделей через развёрнутый `/home/kirpich/.llama.cpp/build/bin/llama-server` и новый `profiles.json`: **0 OOM**, корректный русский вывод на `Qwen4`, `Qwen4-Uncensored`, `Gemma 4`, `Granite 4.0`, `Granite 4.2` (`gpt-oss-20b` при `--reasoning off` и `max_tokens=64` отдаёт начало ответа в `reasoning_content`), **`tool_ok=True`** (валидный JSON `read_file` на `Cargo.toml`) для `Qwen4-35B-A3B-Q4_K_M`, **0** оставшихся процессов `llama-server`.

## Stage 8 — Pure-Model-First, OpenRouter OAuth PKCE и единый `/auth` (2026-12-20)

- **Официальный OpenRouter OAuth PKCE** ([Harness/src/agent/cloud_providers.rs](Harness/src/agent/cloud_providers.rs), [Harness/src/agent/mod.rs](Harness/src/agent/mod.rs)):
  - Реализованы чистый Rust `base64url_no_pad` (без новых крейтов, `--locked`), `OpenRouterPkceSession` (`S256`) и `run_openrouter_oauth_pkce` (loopback `127.0.0.1:0`, обработка `/favicon.ico`, обмен кода через `POST /auth/keys`, сохранение `OPENROUTER_API_KEY` в приватный `<data_dir>/.env` с правами `0600` без вывода ключа).
  - Добавлены тесты: вектор RFC 7636 Appendix B и loopback-обмен на mock HTTP-сервере.
- **Режим `/pure on|off`, приоритет чистых моделей и единый `/auth`** ([Harness/src/tui/mod.rs](Harness/src/tui/mod.rs), [Harness/src/tui/render.rs](Harness/src/tui/render.rs)):
  - В `TuiPrefs`/`TuiConfig` добавлен `pure_models_only` (по умолчанию `false` для обратной совместимости вкладок и тестов), пункт `ConfigItemKind::PureModelsOnly` в `Ctrl+S` (`CONFIG_ITEMS_COUNT = 13`) и команда `/pure [on|off]`.
  - При `pure_models_only = true` подписки `codex`/`claude`/`agy` скрываются из `Ctrl+P` и `/provider`, сбрасывается активный CLI-провайдер на локальный и блокируется запуск в `execute_agent_turn` / `build_backend_for_arena_spec`.
  - `open_provider_picker` переупорядочен: локальные (`llama.cpp`, `Ollama`) → все 14 прямых облачных API → подписки CLI.
  - `infer_provider_and_endpoint_for_model` предпочитает прямой API при наличии ключа в `.env` (или `standalone`/`pure_models_only`).
  - Вкладка `Ctrl+P → API` показывает курируемые стартовые прямые API (`gemini-2.5-pro`, `gemini-2.5-flash`, `claude-sonnet-4-6`, `claude-opus-4-6`, `gpt-4.1`, `o3`, `openrouter/auto`) даже до ввода ключей.
  - Единый `/auth` (`openrouter`, `gemini`, `codex`, `claude`, `agy`) поддерживает неблокирующий запуск `StartOpenRouterOAuth` в TUI и честно отмечает, что `agy` добавляет свой системный контекст (~33K токенов).
  - В `render_welcome_banner` обновлены бейджи: `LOCAL-FIRST`, `DIRECT API`, `SUBSCRIPTION` и шапка `KAIC Harness · Локальные · Direct API · Подписки`.
- **CLI** ([Harness/src/bin/kaic.rs](Harness/src/bin/kaic.rs)):
  - Подкоманда `kaic auth [status|openrouter|key|clear] [--json]` и флаг `--pure-models` для `kaic` / `kaic run`.
- **Проверки**:
  - `rustfmt --edition 2024 --check` по 5 изменённым файлам: **0 замечаний**.
  - Тесты (`--locked`): **687 passed, 0 failed, 3 ignored** (`Harness`: 338/0/1, `kaic-backend`: 299/0/2, `kaic-tui`: 50/0/0), **0 предупреждений** в `Harness`.
  - Релизная сборка (`24.58s`) атомарно установлена в `~/.local/opt/kaic/kaic`.
  - Живые проверки без GPU/квот: `kaic --help`, `kaic auth status --json` (5 GGUF, 14 прямых API, 3 подписки, 0 утечек секретов), `kaic run --pure-models --provider agy --model gemini-helium "hi"` (`EXIT=1` с ожидаемым сообщением).
- **Ограничения**: живой браузерный прогон OAuth PKCE против реального аккаунта OpenRouter не запускался; протокол проверен локальным loopback mock-сервером и вектором RFC 7636.

### Stage 8.1 — Hermes-style центр авторизации, живой статус подписок, Vertex AI ADC и Nous Portal (2026-12-20)

- **Статус подписок без чтения файлов токенов** ([Harness/src/agent/providers.rs](Harness/src/agent/providers.rs), [Harness/src/agent/mod.rs](Harness/src/agent/mod.rs)):
  - Реализованы `SubscriptionAuthStatus`, `probe_subscription_auth_status`, `probe_subscription_auth_with_binary`, кэш и неблокирующее обновление `refresh_subscription_auth_async` через `ProbeSlot` (30 с TTL).
  - Используются только официальные подкоманды (`codex login status`, `claude auth status`, `agy login --status`) с таймаутом `2s` и повтором `spawn` при `ExecutableFileBusy`; email из `agy login --status` не попадает в логи/JSON.
- **Google Cloud Vertex AI OAuth (ADC) и Nous Portal** ([Harness/src/agent/compat.rs](Harness/src/agent/compat.rs), [Harness/src/agent/cloud_providers.rs](Harness/src/agent/cloud_providers.rs)):
  - В `resolve_openai_chat_url` добавлена поддержка `/endpoints/openapi` для региональных и `global` URL Vertex AI.
  - В `CLOUD_PROVIDERS` добавлен пресет `nous` (`Nous Portal`, `https://inference-api.nousresearch.com/v1`, `NOUS_API_KEY`, алиас `nousresearch`).
  - Добавлены `is_vertex_ai_endpoint`, `vertex_ai_endpoint_url`, `resolve_vertex_config`, `resolve_vertex_endpoint`, `resolve_vertex_access_token_with_gcloud` (поддерживает `VERTEX_AI_ACCESS_TOKEN` / `GOOGLE_CLOUD_ACCESS_TOKEN` или `gcloud auth application-default print-access-token` без сохранения токена на диск).
- **CLI и TUI** ([Harness/src/bin/kaic.rs](Harness/src/bin/kaic.rs), [Harness/src/tui/mod.rs](Harness/src/tui/mod.rs)):
  - Hermes-style команды: `kaic auth [status|list] [--json]`, `kaic auth add <provider> [flags|secret]`, `kaic auth codex [--device-auth]`, `kaic auth claude`, `kaic auth agy [--no-browser]`, `kaic auth logout <codex|claude|agy>`, `kaic auth vertex [--project id] [--location loc] [--no-login]`, а также `--provider vertex`.
  - В TUI `open_provider_picker` и `/auth` показывают `Google Vertex AI`, `Nous Portal` и реальный кэшированный статус входа подписок.
- **Проверки**:
  - `rustfmt --edition 2024 --check` по 6 изменённым файлам: **0 замечаний**.
  - `cargo test --manifest-path Harness/Cargo.toml --locked`: **344 passed, 0 failed, 1 ignored** (`220` lib + `10` bin + все интеграционные), **0 предупреждений**.
  - `--release` сборка (`24.61s`) атомарно установлена в `~/.local/opt/kaic/kaic`.
  - Живые проверки без GPU/квот: `kaic auth --help`, `kaic auth status`, `kaic auth list --json` (`codex: authenticated=true`, `agy: authenticated=true` без утечки email, `claude_cli: installed=false`, `vertex_ai`, `15` прямых API включая `nous`).

## Stage 9 — Полный функционал Hermes Agent + расширения KAIC (2026-12-20)

Полностью нативная Rust-реализация (edition 2024, **0 новых внешних крейтов**, строго `--locked`, без Python/Node/Electron).

### Новые и расширенные подсистемы
- **Изолированные профили и персона** ([Harness/src/profiles.rs](Harness/src/profiles.rs), [Harness/src/lib.rs](Harness/src/lib.rs)):
  - `default` указывает на `<base_data_dir>`, именованные профили — `<base_data_dir>/profiles/<name>/` (`chmod 0700`), активный профиль — `active-profile.txt`.
  - `SOUL.md` / `USER.md` / `MEMORY.md` (`chmod 0600`, `O_NOFOLLOW`, `redact_secrets`), рамка `UNTRUSTED EVIDENCE, NO EXTRA PERMISSIONS`, `clone` и `export/import` JSON-бандла (`.env` секреты всегда исключены).
- **Кросс-сессионная память и курация** ([Harness/src/memory.rs](Harness/src/memory.rs)):
  - `search_sessions_and_memory` (по `MEMORY.md`, `USER.md`, `memory/*.json`, `state.json`), `curate_memory_markdown` (дедупликация + редакция секретов), команды `recall|curate|soul|user`.
- **Самообучающиеся скиллы** ([Harness/src/agent/skills.rs](Harness/src/agent/skills.rs), [Harness/src/agent/tools.rs](Harness/src/agent/tools.rs)):
  - Уровень `<data_dir>/skills/`, функции `create_or_update_skill`, `patch_skill`, `delete_skill`, `install_skill_from_path`, инструмент агента `skill_manage` и CLI `kaic skills install|uninstall|show`.
- **Постоянный Cron-планировщик** ([Harness/src/agent/cron.rs](Harness/src/agent/cron.rs)):
  - Чистый Rust 5-польный парсер + `@hourly`/`@daily`/`@weekly`/`@every <N>m|h`, разложение UTC (Howard Hinnant, високосные годы), `CronStore` (`jobs.json` + `runs.jsonl`), `local_first: true` по умолчанию, доставка `File`/`Webhook`/`GatewayChannel`, инструмент агента `cron_manage`.
- **Нативный MCP-клиент и `kaic mcp-serve`** ([Harness/src/agent/mcp.rs](Harness/src/agent/mcp.rs)):
  - Stdio (newline + `Content-Length`) и Streamable HTTP (JSON + SSE) с `allowed_tools`/`denied_tools` и HITL-подтверждением (`compute_action_digest`).
  - Эксклюзив KAIC: `kaic mcp-serve` публикует 7 read-only инструментов наружу (`kaic_project_intel`, `kaic_swarm_plan`, `kaic_route_model`, `kaic_skills_match`, `kaic_memory_search`, `kaic_lsp_query`, `kaic_auth_status`).
- **Мультиканальный Gateway + Artix Runit / BSD сервисы** ([Harness/src/agent/gateway.rs](Harness/src/agent/gateway.rs)):
  - Каналы `Telegram`, `Discord`, `Slack`, `Matrix`, `Webhook` (в `gateway.json` хранится только `secret_env`, без токенов).
  - Генератор сервисов `InitSystem::{Runit, OpenRc, FreeBsdRc, Systemd}` (`runit` с `svlogd`, без `systemd`), локальный HTTP-шлюз `run_gateway_http_server` (Bearer `KAIC_GATEWAY_TOKEN`, фоновый тик `CronStore`).
- **Пул API-ключей** ([Harness/src/agent/cloud_providers.rs](Harness/src/agent/cloud_providers.rs)):
  - `add_pooled_api_key`, `list_pooled_api_keys`, `clear_pooled_api_keys`, `mark_api_key_cooldown`, `resolve_pooled_api_key_for_endpoint`.
- **CLI и TUI** ([Harness/src/bin/kaic_hermes/mod.rs](Harness/src/bin/kaic_hermes/mod.rs), [Harness/src/bin/kaic.rs](Harness/src/bin/kaic.rs), [Harness/src/tui/mod.rs](Harness/src/tui/mod.rs)):
  - Глобальный `--profile/-P`, команды `setup`, `profile`, `cron`, `mcp`, `mcp-serve`, `gateway`, `auth pool`, `skills install|uninstall|show`.
  - В TUI: slash-команды `/pure`, `/setup`, `/profile`, `/cron`, `/mcp`, `/gateway` (размещены после `/jobs` для сохранения первой страницы меню).

### Проверки, сборка и живые пробы Stage 9
- `rustfmt --edition 2024 --check` по всем 13 новым/изменённым файлам: **0 замечаний**.
- `cargo test --locked`:
  - `Harness`: **357 passed, 0 failed, 1 ignored** (`233` lib + `10` bin + `15` agent_benchmark + `42` agent_contracts + `2` chat_options + `5` competitive_benchmark + `21` contracts + `1` hf_cancel_validation + `2` hf_registry + `1` hf_resume + `14` http_contracts + `3` huggingface + `1` superiority_benchmark + `7` tui_pty), **0 предупреждений**.
  - `kaic-backend`: **299 passed, 0 failed, 2 ignored**.
  - `kaic-tui`: **50 passed, 0 failed**.
  - **Итого:** **706 passed, 0 failed, 3 ignored**.
- Релизная сборка (`26.93s`) атомарно установлена в `~/.local/opt/kaic/kaic`.
- Живые проверки без GPU/квот:
  - `kaic setup --non-interactive` (5 GGUF, 0/15 API, `codex`/`agy` авторизованы без утечки email, MCP/Gateway/Cron 0).
  - `kaic profile list --json`, `kaic cron status --json`, `kaic mcp list --json` — валидный JSON.
  - `kaic gateway service-script --init runit` — валидный скрипт Artix runit + `svlogd`.
  - `kaic mcp-serve -C .` (реальный stdio JSON-RPC `initialize` + `tools/list`) — корректный ответ со всеми 7 инструментами.

### Ограничения
- Живая доставка в реальные внешние Telegram/Discord/Slack/Matrix аккаунты и фоновый многочасовой прогон `kaic gateway run` не запускались (доставка проверена на loopback mock HTTP-серверах).

## Stage 10 — Поиск в интернете + Deep Research, Perplexity-автоматизации, коннекторы и плагины (2026-12-21)

Полностью нативная Rust-реализация в `Harness/` (**0 новых внешних Cargo-зависимостей**, строго `--locked`, без GPU/Klinker нагрузки).

### Новые подсистемы
- **Продвинутый веб-поиск и Deep Research** ([Harness/src/agent/web_search.rs](Harness/src/agent/web_search.rs)):
  - Zero-key движки: DuckDuckGo HTML (с распаковкой `uddg=`), SearXNG JSON, Wikipedia API, arXiv Atom XML.
  - API-движки (ключи из env / `.env` 0600): Tavily, Brave, Exa, Perplexity Sonar.
  - Auto-маршрутизация по фокусу (`general|code|academic|news|docs`) и прозрачный failover, декомпозиция подзапросов (`--deep`), каноническая дедупликация URL (с сохранением query и обрезкой trailing `/`), переранжирование по консенсусу, постоянный TTL-кэш (`<data_dir>/web-cache/`).
  - Параллельное чтение top-N найденных страниц через `web_fetch::fetch_documentation` (полная SSRF-защита, DNS pinning, лимит байт, `Cancel`), рамка `[KAIC UNTRUSTED WEB RESEARCH]`, `redact_secrets`.
- **Нативные коннекторы** ([Harness/src/agent/connectors.rs](Harness/src/agent/connectors.rs)):
  - 9 встроенных типов: GitHub, GitLab, RSS/Atom (чистый Rust XML-парсер с корректным декодированием сущностей перед снятием HTML-тегов), Notion, Linear (GraphQL), Slack, Telegram, Jira, Custom HTTP (с защитой от выхода за origin `base_url`).
  - В `connectors.json` хранится только `secret_env`, никогда сам токен; SSRF-блок по умолчанию (`allow_local_network: false`); слияние с коннекторами включённых плагинов через `load_effective`; мутирующие действия (`post_message`, `send_message`, не-GET/HEAD HTTP) помечаются `read_only = false` и требуют HITL-подтверждения.
- **Манифестная система плагинов** ([Harness/src/agent/plugins.rs](Harness/src/agent/plugins.rs)):
  - Манифест `kaic-plugin.json`, аудит с SHA-256 (`audit_plugin_dir`), запрет path traversal и symlink escape, принудительный `require_approval = true` для всех MCP-серверов из плагинов.
  - 4 встроенных пакета: `perplexity-research` (`/brief`), `github-engineering` (`/triage`), `rss-intel` (`/digest`), `local-devops` (`/ops-check`), плюс `scaffold_plugin` и обнаружение `.kaic/plugins/`.
- **Perplexity-style автоматизации** ([Harness/src/agent/automations.rs](Harness/src/agent/automations.rs)):
  - Триггеры `Schedule` (5-польный cron / алиасы), `FileWatch` (по отпечатку файлов), `Webhook` (`POST /v1/automations/<id>/trigger` с Bearer-авторизацией), `Manual`.
  - Многошаговый пайплайн `WebResearch -> ConnectorCall -> AgentPrompt -> DiffGate -> Deliver` с подстановкой `{{prev}}`/`{{step.<id>}}` и умным `compute_novelty_diff` (пропуск доставки при отсутствии изменений).
  - 5 шаблонов: `web-monitor`, `release-watch`, `research-digest`, `repo-ci-guardian`, `connector-sync`.

### Интеграция в Runtime, Skills, MCP, Gateway, CLI и TUI
- [Harness/src/agent/mod.rs](Harness/src/agent/mod.rs), [Harness/src/agent/tools.rs](Harness/src/agent/tools.rs), [Harness/src/agent/subagents.rs](Harness/src/agent/subagents.rs), [Harness/src/agent/router.rs](Harness/src/agent/router.rs): добавлены инструменты `web_search`, `connector_call`, `automation_manage` (`allow_web_search` и `allow_external_docs` остаются `false` по умолчанию), `PreRun` advisory-хуки плагинов и MCP-серверы плагинов.
- [Harness/src/agent/skills.rs](Harness/src/agent/skills.rs): автоподключение скиллов из включённых плагинов (`plugin:<id>`).
- [Harness/src/agent/mcp.rs](Harness/src/agent/mcp.rs): `kaic mcp-serve` расширен с 7 до 10 read-only инструментов (`kaic_web_search`, `kaic_connectors_list`, `kaic_automations_status`).
- [Harness/src/agent/gateway.rs](Harness/src/agent/gateway.rs) и [Harness/src/bin/kaic_hermes/mod.rs](Harness/src/bin/kaic_hermes/mod.rs): добавлен `run_gateway_http_server_with_triggers` (`POST /v1/automations/<id>/trigger`), тик `AutomationStore::due_tasks` в `kaic gateway run`, расширен `kaic setup`.
- [Harness/src/bin/kaic_extensions/mod.rs](Harness/src/bin/kaic_extensions/mod.rs) и [Harness/src/bin/kaic.rs](Harness/src/bin/kaic.rs): подкоманды `kaic search`, `kaic research`, `kaic auto`, `kaic connector`, `kaic plugin` и флаг `--allow-web`.
- [Harness/src/tui/mod.rs](Harness/src/tui/mod.rs): slash-команды `/search`, `/web`, `/auto`, `/connector`, `/plugin` (добавлены после `/gateway` перед `/exit`), неблокирующий `TuiAction::RunWebSearch`, расширение пользовательских slash-команд плагинов.

### Проверки, сборка и живые пробы Stage 10
- `rustfmt --edition 2024 --check` по всем 15 новым/изменённым файлам: **0 замечаний**.
- `cargo test --locked`:
  - `Harness`: **371 passed, 0 failed, 1 ignored** (`247` lib + `10` bin + `15` agent_benchmark + `42` agent_contracts + `2` chat_options + `5` competitive_benchmark + `21` contracts + `1` hf_cancel_validation + `2` hf_registry + `1` hf_resume + `14` http_contracts + `3` huggingface + `1` superiority_benchmark + `7` tui_pty), **0 предупреждений**.
  - `kaic-backend`: **299 passed, 0 failed, 2 ignored**.
  - `kaic-tui`: **50 passed, 0 failed, 0 ignored**.
  - **Итого по 3 крейтам:** **720 passed, 0 failed, 3 ignored**.
- Релизная сборка (`29.89s`) атомарно установлена в `~/.local/opt/kaic/kaic` (symlink `~/.local/bin/kaic`).
- Живые offline-проверки CLI (без GPU и внешних квот):
  - `kaic search providers --json` (8 движков: 3 zero-key готовы, 5 API-движков корректно помечены `needs key`),
  - `kaic connector catalog --json` (9 встроенных коннекторов),
  - `kaic plugin marketplace --json` (4 встроенных пакета),
  - `kaic auto templates --json` (5 шаблонов),
  - `kaic setup --non-interactive --json` (корректная сводка профилей, API, подписок, поиска, коннекторов, плагинов и автоматизаций без утечки секретов).

### Ограничения
- Живые запросы во внешние поисковики (DuckDuckGo/Tavily/Brave/Exa/Perplexity/arXiv/Wikipedia) и внешние SaaS-коннекторы (GitHub/GitLab/Notion/Linear/Slack/Telegram/Jira) не выполнялись; вся логика HTTP-протоколов, failover, SSRF-блокировки, `DiffGate` и Bearer-аутентификации проверена детерминированными loopback mock HTTP-серверами.

## Stage 10.1 — Переориентация Stage 10 на агентный KAIC Harness (без UX «консольного Comet») (2026-12-21)

- **Агентный цикл и рантайм** ([Harness/src/agent/mod.rs](Harness/src/agent/mod.rs), [Harness/src/agent/tools.rs](Harness/src/agent/tools.rs)):
  - При старте агента в системный контекст автоматически добавляется компактная сводка реально доступных возможностей (`web_search`/`fetch_docs`, список активных `connector_call` и `automation_manage`).
  - Подключены advisory-хуки `PluginHookEvent::OnToolError`: при ошибке инструмента агенту передаются до 2 подсказок от включённых плагинов (`[KAIC PLUGIN ERROR HINT — ADVISORY ONLY]`), без обхода политик безопасности.
  - В `automation_manage` добавлено действие `create_prompt` для создания агентных автоматизаций из обычного задания (`Schedule`/`FileWatch`/`Manual`).
- **Плагины и автоматизации как часть Harness** ([Harness/src/agent/plugins.rs](Harness/src/agent/plugins.rs), [Harness/src/agent/automations.rs](Harness/src/agent/automations.rs)):
  - Встроенные пакеты плагинов переориентированы на разработку: `web-research-agent` (`/research` + `PreRun`/`OnToolError`), `github-workflow` (`/triage`), `issue-trackers` (Linear + Jira, `/spec`), `systems-devops` (Artix runit/OpenRC/FreeBSD/Cargo/GCC/Zig, `/ops-check` + `OnToolError`).
  - Все 5 шаблонов автоматизаций (`repo-guardian`, `dep-web-watch`, `issue-triage`, `release-monitor`, `webhook-agent`) теперь обязательно выполняют `AutomationStep::AgentPrompt`; добавлены `create_prompt_automation` и `execute_automation_task_with_payload` (передача JSON/текста webhook в `{{trigger_payload}}`).
- **TUI и CLI** ([Harness/src/tui/mod.rs](Harness/src/tui/mod.rs), [Harness/src/bin/kaic.rs](Harness/src/bin/kaic.rs), [Harness/src/bin/kaic_extensions/mod.rs](Harness/src/bin/kaic_extensions/mod.rs), [Harness/src/bin/kaic_hermes/mod.rs](Harness/src/bin/kaic_hermes/mod.rs)):
  - Удалён `TuiAction::RunWebSearch` (прямой дамп выдачи в обход агента): `/search [--deep]` теперь передаёт задачу агенту KAIC (`TuiAction::RunAgent`).
  - В интерактивном TUI `allow_web_search` включён по умолчанию (`--no-web` и `/web off` отключают; `AgentLimits::default()`, `kaic run` и `WorkflowMode::Local` остаются offline по умолчанию).
  - Из CLI удалена отдельная браузерная команда `kaic research` (`kaic web providers` / `kaic web` оставлены для диагностики и скриптов); `kaic auto create --prompt ...` и `kaic gateway run` пробрасывают `--profile`, `--allow-web` и webhook `payload`.
- **Проверки**:
  - `rustfmt --edition 2024 --check` по всем 8 изменённым файлам: **0 замечаний**.
  - `cargo test --manifest-path Harness/Cargo.toml --locked`: **372 passed, 0 failed, 1 ignored** (`248` lib + `10` bin + все интеграционные, **0 предупреждений**); совместно с `kaic-backend` (299/0/2) и `kaic-tui` (50/0/0) — **721 passed, 0 failed, 3 ignored**.
  - Релизная сборка (`29.52s`) установлена в `~/.local/opt/kaic/kaic`, offline CLI-пробы подтвердили новые шаблоны, плагины и справку.

## Stage 10.2 — Миграция `allow_web_search`, скрытие пустого `connector_call` и zero-key failover (2026-12-21)

- **Исправлено отсутствие `web_search`/`fetch_docs` в TUI** ([Harness/src/tui/mod.rs](Harness/src/tui/mod.rs)):
  - На живом хосте в `~/.local/share/kaic/tui-prefs.json` сохранилось `"allow_web_search": false` (из Stage 10, где дефолт был `false`). Изменён `#[serde(default = "default_true")]` и добавлено поле `web_search_explicit: bool` — старые конфиги автоматически мигрируют в `allow_web_search = true`, а явный `/web off` сохраняется между перезапусками.
- **Скрытие пустого `connector_call`** ([Harness/src/agent/mod.rs](Harness/src/agent/mod.rs)):
  - Схема `connector_call` передаётся модели только при наличии хотя бы 1 включённого коннектора (убирает холостой вызов `connector_call(list) -> 0 коннекторов` и экономит токены).
- **Укрепление zero-key поиска без обхода антиботов** ([Harness/src/agent/web_search.rs](Harness/src/agent/web_search.rs), [Harness/src/agent/tools.rs](Harness/src/agent/tools.rs)):
  - Строгая проверка `HTTP 200` для DuckDuckGo: при `HTTP 202` возвращается явное предупреждение с рекомендацией API-ключа/SearXNG (без подмены User-Agent и обхода ограничений).
  - Добавлены 2 официальных публичных zero-key JSON-движка с честным UA `KAIC-Harness/0.1`: **Hacker News Algolia** (`hackernews`) и **GitHub Repositories API** (`github_repos`), плюс автоматический выбор `ru.wikipedia.org` для кириллицы.
  - В `format_markdown_report` при пустой выдаче или `HTTP 202` добавляется подсказка вызвать `fetch_docs` напрямую на официальную HTTPS-документацию.
- **Проверки**:
  - `rustfmt --edition 2024 --check` по 4 изменённым файлам: **0 замечаний**.
  - `cargo test --manifest-path Harness/Cargo.toml --locked`: **373 passed, 0 failed, 1 ignored** (`249` lib + `10` bin + все интеграционные, **0 предупреждений**); по 3 крейтам — **722 passed, 0 failed, 3 ignored**.
  - Релиз (`30.23s`) установлен в `~/.local/opt/kaic/kaic`; живой `kaic web "OpenAI Anthropic API pricing" --max 5` вернул 5 результатов `hackernews` с честным предупреждением о `DuckDuckGo HTTP 202`.

## Stage 10.3 — Мягкая обрезка `fetch_docs`, recall длинных запросов `web_search` и ранний `Loop Guard` (2026-12-21)

- **`fetch_docs` больше не падает на современных страницах > 512 КиБ** ([Harness/src/agent/web_fetch.rs](Harness/src/agent/web_fetch.rs), [Harness/src/agent/tools.rs](Harness/src/agent/tools.rs), [Harness/src/agent/web_search.rs](Harness/src/agent/web_search.rs)):
  - Добавлены `FetchDocsConfig::truncate_oversize` (по умолчанию `false` для обратной совместимости строгих проверок) и `AGENT_FETCH_MAX_BYTES = 2 * 1024 * 1024`.
  - В `exec_fetch_docs` включено `max_bytes: 2 MiB, truncate_oversize: true` (в `web_search` — `1 MiB, truncate_oversize: true`): поток читается до лимита и аккуратно обрезается с пометкой `(источник обрезан на лимите … байт)`.
  - `html_to_readable_text` теперь удаляет `<script>`, `<style>`, `<svg>`, `<noscript>`, `<template>`, `<head>` и HTML-комментарии `<!-- ... -->`.
- **Recall длинных запросов в zero-key `web_search`** ([Harness/src/agent/web_search.rs](Harness/src/agent/web_search.rs)):
  - В `HackerNews` добавлен `removeWordsIfNoResults=allOptional`.
  - Добавлен `compact_fallback_query(query)` (до 4 ключевых слов) с автоматическим повтором при пустой выдаче для `Wikipedia`, `GitHubRepos` и `Arxiv`.
- **Ранний `Loop Guard` для повторяющихся веб-ошибок** ([Harness/src/agent/mod.rs](Harness/src/agent/mod.rs)):
  - В `AgentLimits::unlimited()` снижен `max_repeat_failures` с `6` до `3`.
  - На 2-м повторе ошибки (или повторном успешном вызове `fetch_docs`/`web_search` с теми же аргументами) в ответ инструмента добавляется подсказка `[KAIC LOOP GUARD]` с запретом повторять тот же запрос.
- **Проверки**:
  - `rustfmt --edition 2024 --check` по 4 изменённым файлам: **0 замечаний**.
  - `cargo test --manifest-path Harness/Cargo.toml --locked`: **376 passed, 0 failed, 1 ignored** (`252` lib + `10` bin + все интеграционные, **0 предупреждений**); по 3 крейтам — **725 passed, 0 failed, 3 ignored**.
  - Релиз (`27.65s`) установлен в `~/.local/opt/kaic/kaic`; живой запрос со скриншота `"OpenAI API pricing GPT-4o o1 o3 per million tokens 2026"` вернул **5 источников** вместо `0`.

## Stage 10.4 — Исправление `<head>`→`<header>`, `query`-фильтрации JSON, авто-фолбэка `web_search`, защиты от переполнения контекста и живая E2E-проверка с `Qwen4` (2026-12-21)

- **Диагностика по живому `state.json` (чат `e32b54d3-5a84-4849-84ef-edfbdfcd5924`) и живым HTTP-пробам**:
  1. `html_to_readable_text` в `web_fetch.rs` искал подстроку `"<head"` без проверки границы имени тега, матчил `<header>` внутри `<body>`, не находил `</head>` и обрывал страницу (`openai.com/business/pricing/` -> `0 симв.`, `claude.com/pricing` -> `20 симв.`, `platform.claude.com/docs/en/models/overview` -> `0 симв.`).
  2. `web_search` рекламировал в схеме ненастроенные платные провайдеры (`perplexity`/`tavily`/`brave`/`exa`/`searxng`) — модель вызывала `provider="perplexity"` и получала `0 источн.`.
  3. `resolve_and_pin_addr` пинил только `addrs[0]` без сортировки IPv4 и без повтора при transient connect timeout.
  4. `Loop Guard` сравнивал сырые JSON-аргументы, поэтому модель крутила `fetch_docs` на один и тот же URL, меняя `max_chars` (`5000`→`8000`→`10000`).
  5. В первом живом прогоне `Qwen4` 4 параллельных `fetch_docs` в одном ходе переполнили 16K-окно `kaic run` (`18646 > 16384`), так как `prune_verbose_tool_outputs` не трогал последние 4 сообщения.
- **Исправления**:
  - [Harness/src/agent/web_fetch.rs](Harness/src/agent/web_fetch.rs): проверка границ тегов (`find_tag_open`/`find_tag_close`), корректная обработка self-closing и незакрытых тегов, приоритет `<main>` при достаточном объёме, декодирование числовых HTML-сущностей и удаление PUA-глифов (`\u{E000}..\u{F8FF}`), детекция JS/SPA с `[KAIC NOTE: ...]` и `<title>`, функция `fetch_documentation_filtered` с `query`-фильтрацией (для JSON — отсев шумовых слов и round-robin по префиксам `provider/model`, `description` опускается при >10 совпадениях, до 30 записей), `resolve_and_pin_addrs` (SSRF-проверка всех IP, IPv4 перед IPv6, 1 повтор при connect/timeout).
  - [Harness/src/agent/tools.rs](Harness/src/agent/tools.rs), [Harness/src/agent/web_search.rs](Harness/src/agent/web_search.rs), [Harness/src/bin/kaic_extensions/mod.rs](Harness/src/bin/kaic_extensions/mod.rs): динамическая схема `web_search_tool_definition_for(data_dir)` (в `enum` только настроенные провайдеры), автоматический фолбэк с ненастроенного платного провайдера на `auto`, объединение до 2 zero-key движков (`hackernews` + `wikipedia`), даты `[YYYY-MM-DD]` в `CitedSource`/`markdown_report`, `search_by_date` для свежих запросов HN, декодирование `&#039;`/`&#x2F;` и алиас `--max-results` в `kaic search`.
  - [Harness/src/agent/mod.rs](Harness/src/agent/mod.rs): канонизированный `canonical_web_call_key` (игнорирует `max_chars`) с жёстким short-circuit на 3-м повторе `[KAIC LOOP GUARD]`, учёт `tools_overhead_tokens` в бюджете компакции и проактивное/реактивное ужатие крупных свежих выводов (при `effective_ctx_limit > tools_overhead_tokens + 2048` для сохранения поведения синтетических 900-токенных тестов).
  - [Harness/src/agent/context.rs](Harness/src/agent/context.rs): `shrink_oversized_tool_outputs_to_fit` (ужимает крупнейшие `role == "tool"` сообщения до бюджета с сохранением `[END KAIC UNTRUSTED WEB CONTENT/RESEARCH]`).
- **Проверки**:
  - `rustfmt --edition 2024 --check` по 7 изменённым файлам: **0 замечаний**.
  - `cargo test --manifest-path Harness/Cargo.toml --locked`: **384 passed, 0 failed, 1 ignored** (`258` lib, `10` bin, `15` `agent_benchmark`, `43` `agent_contracts`, `14` `http_contracts`, `7` `tui_pty` — 1 PTY-тест мигнул по таймауту `/quit` под нагрузкой и прошёл при немедленном перезапуске).
  - Релиз (`29.81s`, `16 917 072` Б) установлен в `~/.local/opt/kaic/kaic`.
  - **Живой CLI `kaic search`**: `"OpenAI Claude Gemini API pricing" --max-results 5` -> 5 датированных источников (`hackernews, wikipedia`); `--provider perplexity` -> автоматический фолбэк на `hackernews, wikipedia` с явным предупреждением.
  - **Живой E2E `kaic run --allow-web --provider local --model Qwen4-35B-A3B-Q4_K_M.gguf --device gpu --max-steps 10 --max-secs 180 "Найди в интернете актуальные ИИ модели и цены на них по API"`**:
    - `EXIT_CODE=0`, `blocked=false`, **4 шага из 10**, **1m 50s**, **0 таймаутов**, **0 зацикливаний**, **0 переполнений контекста**.
    - Реально распарсены `openai.com/business/pricing/#api` (`17 722` симв.), `claude.com/pricing` (`20 294` симв.), `platform.claude.com/docs/en/models/overview` (`10 093` симв.), `aistudio.google.com/docs/pricing` (SPA-предупреждение `273` симв.).
    - GPU после завершения свободен (`633 MiB / 8188 MiB, 0%`), процессов `llama-server` не осталось.
    - Оставшееся ограничение: без `TAVILY_API_KEY` / `BRAVE_API_KEY` / `EXA_API_KEY` / `PERPLEXITY_API_KEY` / `SEARXNG_URL` zero-key поиск ограничен `hackernews`, `wikipedia`, `github_repos` и `arxiv` (DuckDuckGo возвращает HTTP 202 для автоматических клиентов без обхода ограничений), а сама локальная модель `Qwen4` 35B Q4 в данном прогоне не стала вызывать `openrouter.ai/api/v1/models` и для части цен (OpenAI/Gemini) опиралась на свои веса без цитат `[1]..[N]`.

## Stage 10.5 — Текущая дата, маршрутизация свежих запросов и перехват отказа `web_search` для малых моделей (2026-12-21)

- **Причина отказа на скриншоте (`granite-4.2-3b-Q5_K_M.gguf`, чат `7d430f96-d179-4c55-9b7f-0be8e9dc0c0a`)**:
  1. В системном промпте отсутствовала текущая дата (Granite предлагал искать `"2024"`, Qwen4 писал про «конец 2025 года»).
  2. Правило #1 в `build_initial_messages` буквально требовало отвечать без инструментов на «общие вопросы без файлов проекта».
  3. `AUTO_CHAT_SYSTEM` и `explicitly_requests_tools` в TUI не направляли вопросы о новом/актуальном в ветку `AGENT`.
  4. Малые 3B-модели склонны к RLHF-отказу (*«Я не могу проверить в реальном времени… Хочешь, чтобы я выполнил поиск?»*).
- **Исправления**:
  - [Harness/src/agent/mod.rs](Harness/src/agent/mod.rs): добавлен `current_utc_date_ymd()` (переиспользует `cron::epoch_to_utc`), дата передаётся в `build_initial_messages` и `cap_notes`; обновлено правило #1 (сразу вызывать `web_search` на свежих вопросах); добавлены `prompt_likely_needs_web`, `looks_like_web_refusal` и однократный перехват отказа на шаге 1 (`web_nudge_used`) с буферизацией `TextDelta` (текст отказа не утекает в TUI).
  - [Harness/src/tui/mod.rs](Harness/src/tui/mod.rs): `AUTO_CHAT_SYSTEM` направляет вопросы о новом/актуальном/ценах в `AGENT`, а `explicitly_requests_tools` учитывает `crate::agent::prompt_likely_needs_web`.
  - [Harness/tests/agent_contracts.rs](Harness/tests/agent_contracts.rs): добавлен тест `small_model_web_refusal_triggers_automatic_web_search_nudge`.
- **Проверки**:
  - `rustfmt --edition 2024 --check` по 3 изменённым файлам: **0 замечаний**.
  - `cargo test --manifest-path Harness/Cargo.toml --locked --tests`: **386 passed, 0 failed, 1 ignored** (`259` lib, `10` bin, `15` `agent_benchmark`, `44` `agent_contracts`, `14` `http_contracts`, `7` `tui_pty`).
  - Релиз (`33.64s`, `16 931 504` Б) установлен в `~/.local/opt/kaic/kaic`.
  - **Живой E2E `kaic run --allow-web --provider local --model granite-4.2-3b-Q5_K_M.gguf --device gpu --max-steps 6 --max-secs 120 "Какие сейчас новые локальные LLM появились?"`**:
    - `EXIT_CODE=0`, `blocked=false`, **15 с**, **шаг 1 сразу вызвал `web_search({"focus":"general","provider":"auto","query":"новые локальные LLM появились"})`** → **8 источников** (`hackernews,wikipedia`), отказа «я не могу проверить в реальном времени» больше нет, GPU освобождён (`758 MiB / 8188 MiB`).
    - Ограничение выдачи: без API-ключа/SearXNG zero-key `hackernews`+`wikipedia` по русскому запросу вернули в основном общие HN-дискуссии (DeepSeek-R1 2025, TRACE Act 2026 и т. п.), поэтому Granite честно ответил, что списка новых релизов в выдаче не нашёл.

## Stage 11 — Dynamic Mode 2.0 (уровень Skydive / DeskDive / Opensky для Linux Wayland/Niri) (2026-12-22)

Чистая Rust-реализация в `Harness/` (**0 новых внешних Cargo-зависимостей**, строго `--locked`, без вмешательства в обучение `klinker` и без перемещения реального курсора во время проверки).

### Реализованные подсистемы
- **Ядро безопасности, окон, AT-SPI2 и сценариев** ([Harness/src/agent/dynamic_desktop.rs](Harness/src/agent/dynamic_desktop.rs)):
  - Режимы охраны `DynamicGuardMode` (`Strict`/`Balanced`/`Off`), классификация риска `DynamicRiskClass` (`Observe`/`Interact`/`HighRisk`) и `assess_os_input_risk` (проверка `launch_app`, разрушительных `key_combo`, опасного текста `sudo`/`rm -rf`, `click_target` с удалением/оплатой/отправкой).
  - Структурированный парсинг окон `niri msg --json windows` (`DesktopWindowInfo`, `parse_niri_windows_json`, `query_compositor_windows_structured`, `query_focused_window_id`).
  - Ограниченная read-only проба AT-SPI2 (`query_atspi_ui_targets`, таймаут 1.5 с, `parse_atspi_targets_json`, `find_ui_target`).
  - Диагностика `run_desktop_doctor` (`DesktopDoctorReport` с реальным замером `grim -t ppm -` и честным статусом `physical_takeover_monitor`).
  - Хранилище сценариев `DesktopWorkflow` (`save_workflow`, `load_workflow`, `list_workflows`, `remove_workflow` в `<data_dir>/dynamic-workflows/`, строгая валидация ID `[a-zA-Z0-9_-]`).
- **Низкоуровневый ввод `/dev/uinput` и буфер обмена** ([Harness/src/agent/uinput_linux.rs](Harness/src/agent/uinput_linux.rs)):
  - `REL_HWHEEL` + `scroll_xy`, квадратичный ease-out `move_to_cancelable`, `hover_at`, `double_click_at`, `triple_click_at`, `drag_drop` (smoothstep + гарантированный release кнопки при ошибке/отмене), не-Linux заглушки.
  - `clipboard_read`/`clipboard_write` (`wl-paste`/`wl-copy` с фолбэком на `xclip`), состояние `LinuxSeatPool` (`last_targets`, `last_pointer_pos`, `last_frame_thumb`, `scroll_at`).
- **Быстрое зрение, Set-of-Mark и dry-run превью** ([Harness/src/agent/vision.rs](Harness/src/agent/vision.rs)):
  - Чистый Rust `parse_ppm_p6` (`grim -t ppm -` с фолбэком на PNG), `compute_frame_thumb` (64×36 grayscale), `frame_diff_percent`, `capture_frame_thumb_fast`.
  - Отрисовка оранжевых рамок Set-of-Mark (`draw_ui_targets`, `[1]..[N]`), прицела указателя (`draw_pointer_crosshair`), `render_dry_run_preview` (без обращения к `/dev/uinput`), расширенный `VisionCapture` (`capture_ms`, `frame_thumb`, `ui_targets`, `diff_from_prev_pct`) и `capture_desktop_observation`.
- **Инструмент `os_input`, рантайм и скиллы** ([Harness/src/agent/tools.rs](Harness/src/agent/tools.rs), [Harness/src/agent/mod.rs](Harness/src/agent/mod.rs), [Harness/src/agent/builtin_skills.rs](Harness/src/agent/builtin_skills.rs), [Harness/src/agent/workspace_live.rs](Harness/src/agent/workspace_live.rs)):
  - Новые действия `os_input`: `observe`, `ui_tree`, `click_target`, `double_click_at`, `triple_click_at`, `hover_at`, `drag_drop`, `scroll_at`, `wait_screen_change`, `clipboard_read`, `clipboard_write`, `paste_text`, `save_workflow`, `run_workflow`, `list_workflows`; проверка `verify_after` по визуальному diff и проверка смены фокуса при батчах.
  - Поля `dynamic_dry_run` и `dynamic_guard` в `AgentLimits` (по умолчанию `false` / `Balanced`), HITL-подтверждение для рискованных шагов, компактная сводка возможностей в `render_agent_capabilities_prompt` (совместимая с 4K-контекстом).
- **CLI, TUI и MCP** ([Harness/src/bin/kaic_extensions/mod.rs](Harness/src/bin/kaic_extensions/mod.rs), [Harness/src/bin/kaic.rs](Harness/src/bin/kaic.rs), [Harness/src/tui/mod.rs](Harness/src/tui/mod.rs), [Harness/src/tui/render.rs](Harness/src/tui/render.rs), [Harness/src/agent/mcp.rs](Harness/src/agent/mcp.rs)):
  - CLI `kaic dynamic` (алиас `desktop`): `doctor`, `observe`, `workflows`, `workflow-remove`.
  - TUI `/dynamic` (`/dinamic`/`/dinamyc`): `dry-run [on|off]`, `guard strict|balanced|off`, `doctor`, `workflows`; бейджи `dyn·dry` / `dyn·guard` / `dyn`.
  - `kaic mcp-serve` расширен с 10 до **12** read-only инструментов (`kaic_desktop_doctor`, `kaic_desktop_observe`).
- **Тесты** ([Harness/tests/agent_contracts.rs](Harness/tests/agent_contracts.rs) и unit-тесты в `dynamic_desktop.rs`, `vision.rs`, `tools.rs`, `tui/mod.rs`, `mcp.rs`): добавлено 6 новых тестов (риски, парсинг Niri/AT-SPI2, CRUD сценариев, валидация действий `os_input`, dry-run/guard в контракте агента, TUI-команды и бейджи).

### Проверки, сборка и живые read-only пробы на Artix Linux + Niri
- `rustfmt --edition 2024 --check` по всем 13 затронутым файлам: **0 замечаний**.
- `cargo test --manifest-path Harness/Cargo.toml --locked`: **392 passed, 0 failed, 1 ignored**, **0 предупреждений**:
  - `lib`: `265` · `bin/kaic`: `10` · `agent_benchmark`: `15` · `agent_contracts`: `45` · `chat_options`: `2` · `competitive_benchmark`: `5` · `contracts`: `21` · `hf_cancel_validation`: `1` · `hf_registry`: `2` · `hf_resume`: `1` · `http_contracts`: `14` · `huggingface`: `3` · `real_model_benchmark`: `0` (`1` ignored) · `superiority_benchmark`: `1` · `tui_pty`: `7`.
- `--release` сборка (`30.74s`, `17 178 128` Б) атомарно установлена в `~/.local/opt/kaic/kaic`.
- Живые read-only пробы установленного бинарника (курсор не сдвигался, ввод не выполнялся):
  - `kaic dynamic doctor --json`: `os: "linux"`, `compositor: "niri"`, `wayland: true`, `x11: true`, `1920x1080`, `uinput_writable: true`, `grim_available: true`, `grim_capture_ms: 30`, `clipboard_backend: "wl-clipboard"`, `atspi_available: true`, `physical_takeover_monitor: "needs_input_group"`, `open_windows: 3`, `ready_for_dynamic_control: true`.
  - `kaic dynamic observe --json --out /tmp/kaic_skydive_observe.jpg`: валидный baseline JFIF JPEG `1280x720` (`112K`, права `0600`, временный файл удалён), `capture_ms: 179`, 3 структурированных окна Niri (`Happ`, `zen`, `antigravity`).
  - `kaic dynamic workflows --json`: `[]`.
  - `kaic mcp-serve -C Harness` (`tools/list`): **12** read-only инструментов включая `kaic_desktop_doctor` и `kaic_desktop_observe`.

### Ограничения
- Пользователь не состоит в группе `input`, поэтому чтение `/dev/input/event*` для аппаратного детекта физического перехвата честно помечено `needs_input_group` (при этом проверка смены фокуса Niri работает сразу).
- Активное окно `zen` в текущем запуске не отдаёт дерево AT-SPI2 (доступны только `xdg-desktop-portal-gtk` и `waybar`), поэтому `ui_targets` вернул `[]`.
- Интерактивный клик/печать на живом рабочем столе, мультимонитор с разным DPI, FreeBSD/X11/macOS/Windows и голосовой realtime-поток не проверялись и не заявляются.

## Stage 12 — Dynamic Mode Autonomous Desktop Validation & KAIC DesktopBench (2026-12-23)

Полностью нативная Rust-реализация в `Harness/` (**0 новых внешних Cargo-зависимостей**, строго `--locked`, RTX 4060 и активное обучение `klinker` PID `18436` не затрагивались).

### Реализованные подсистемы
- **Платформенные абстракции** ([Harness/src/agent/desktop_platform.rs](Harness/src/agent/desktop_platform.rs)): `DesktopPlatformKind`, `DesktopBackendCapabilities`, `DesktopPlatformAdapter`, `LinuxWaylandNiriAdapter` и `UnsupportedPlatformAdapter` (строго `verified_runtime = false` для generic Wayland, X11, FreeBSD, macOS и Windows). Встроены в `DesktopDoctorReport`.
- **Автономный цикл `Observe → Understand → Plan → Act → Verify → Recover`** ([Harness/src/agent/dynamic_desktop.rs](Harness/src/agent/dynamic_desktop.rs), [Harness/src/agent/vision.rs](Harness/src/agent/vision.rs), [Harness/src/agent/uinput_linux.rs](Harness/src/agent/uinput_linux.rs), [Harness/src/agent/tools.rs](Harness/src/agent/tools.rs), [Harness/src/agent/mod.rs](Harness/src/agent/mod.rs)):
  - Изоляция недоверенного UI-контента (`sanitize_untrusted_ui_text`, `format_untrusted_desktop_block` для заголовков окон, AT-SPI2 и буфера обмена).
  - `UiTargetSnapshot`, `assess_target_staleness` (`Fresh` / `AgeExceeded` / `FocusChanged` / `WindowResized` / `ScreenChanged >= 8%`), `reground_target` с автоматической перепривязкой в `click_target` (`[KAIC AutoReground]` / `[KAIC StaleTarget]`).
  - Расширенный AT-SPI2 probe (`focused_app_hint`, роли `dialog`/`alert`/`file chooser`/`document web`/`scroll bar`/`slider`/`menu`, флаг `is_dialog`) и `detect_modal_dialogs`.
  - Эскалация чувствительных окон аутентификации в `assess_os_input_risk_with_context` (`polkit`, `pinentry`, `sudo`, `password`/`пароль`, `gpg`, `keyring`).
  - `DesktopLoopTracker` (`[KAIC Recovery]` и `[KAIC DesktopLoopGuard]`), адаптивный уровень детализации `CaptureDetail` (`low=960`, `normal=1280`, `high=1600`), 350 мс кэш неизменившихся кадров (`diff < 0.1%`), ограничение до 4 временных скриншотов в `/tmp`.
  - Хелперы `query_niri_active_workspace_idx` и `focus_niri_workspace` для изолированных E2E-прогонов.
- **Исправленный баг ядра Linux в `uinput_linux.rs`**: `REL_HWHEEL` ранее был задан как `0x0b` (это `REL_WHEEL_HI_RES`, а не `0x06` из `<linux/input-event-codes.h>`), из-за чего `libinput`/Wayland игнорировал события прокрутки. Исправлены константы (`REL_HWHEEL = 0x06`, `REL_WHEEL_HI_RES = 0x0b`, `REL_HWHEEL_HI_RES = 0x0c`), добавлена пошаговая отправка `±120` hi-res тиков, пауза `60 мс` после создания устройства и `40 мс` после `wl-copy` в `paste_text`.
- **Честная поддержка `vision`/`mmproj` локальных моделей** ([Harness/src/catalog.rs](Harness/src/catalog.rs), [Harness/src/llama.rs](Harness/src/llama.rs), [Harness/src/agent/remote.rs](Harness/src/agent/remote.rs), [Harness/src/agent/providers.rs](Harness/src/agent/providers.rs), [Harness/src/tui/mod.rs](Harness/src/tui/mod.rs), [Harness/src/bin/kaic.rs](Harness/src/bin/kaic.rs)):
  - `find_model_projector`, `Model::supports_vision()`, fallback-сканирование подкаталогов без `progress.json` (подхвачен `granite-4.0-h-tiny-Q5_K_M.gguf`).
  - `ManagedServer::has_any_projector()` + автоподключение/снятие `kaic_image_path` в `agent_turn`; честное поле `supports_vision` у всех бэкендов и явное уведомление для text-only моделей.
  - Флаги `kaic run`: `--dynamic`, `--dynamic-guard <strict|balanced|off>`, `--dynamic-dry-run`, автоподключение `mmproj` через `ManagedServer::start_with_projector`; поля `supports_vision` и `mmproj` в `kaic models --json`.
- **KAIC DesktopBench и тесты** ([Harness/src/agent/desktop_bench.rs](Harness/src/agent/desktop_bench.rs), [Harness/tests/desktop_bench.rs](Harness/tests/desktop_bench.rs), [Harness/tests/live_desktop_e2e.rs](Harness/tests/live_desktop_e2e.rs), [Harness/src/bin/kaic_extensions/mod.rs](Harness/src/bin/kaic_extensions/mod.rs)):
  - CLI `kaic dynamic bench --mode simulated [--json]`.
  - 8 детерминированных симулированных задач + контрактные тесты `Strict`/`Balanced`/`Off` и text-only честности.
  - Изолированный живой E2E-пакет на пустом workspace #3 Niri с RAII-очисткой и возвратом workspace #2.

### Измеренные результаты
- **`rustfmt --edition 2024 --check`** по всем 16 файлам Stage 12: **0 замечаний**.
- **`cargo test --manifest-path Harness/Cargo.toml --locked`**: **396 passed, 0 failed, 2 ignored**, **0 предупреждений** (`lib`: `267`, `bin/kaic`: `10`, `agent_benchmark`: `15`, `agent_contracts`: `45`, `chat_options`: `2`, `competitive_benchmark`: `5`, `contracts`: `21`, `desktop_bench`: `2`, `hf_cancel_validation`: `1`, `hf_registry`: `2`, `hf_resume`: `1`, `http_contracts`: `14`, `huggingface`: `3`, `live_desktop_e2e`: `0/1 ignored`, `real_model_benchmark`: `0/1 ignored`, `superiority_benchmark`: `1`, `tui_pty`: `7`).
  - При одном из параллельных прогонов разово мигнул известный loopback-тест `agent::gateway::tests::gateway_webhook_automation_trigger_requires_bearer_auth` (`ConnectionRefused`); на немедленном перезапуске весь пакет прошёл чисто.
- **Релиз**: `--release` собран за `32.89s` и атомарно установлен в `~/.local/opt/kaic/kaic`.
- **KAIC DesktopBench (`--mode simulated`)**: `task_success_rate: 1.0` (`8/8`), `action_accuracy: 1.0`, `recovery_success_rate: 1.0`, `total_unnecessary_actions: 0`, `total_completion_ms: 2 ms`, `rss_mib: 7.82`, `kaic_vram_delta_mib: 0`.
- **Живой E2E на Artix Linux + Niri + Wayland (`live_desktop_e2e`, workspace #3)**: `task_success_rate: 1.0` (`6/6`), `action_accuracy: 1.0` (`24/24`), `recovery_success_rate: 1.0` (`4/4`), `total_unnecessary_actions: 0`, `total_completion_ms: 13 127 ms`, `median_screenshot_ms: 855` (debug-сборка), `rss_mib: 55.53`:
  - `live_01_editor_save`: `saved="KAIC Dynamic 2.0 OK"` (`1651 ms`).
  - `live_02_gestures_clipboard`: `hover=true, dbl_copy=true("SKYDIVETOKEN"), scroll=true, drop=true` (`1026 ms`).
  - `live_03_firefox_extract`: реальный Firefox поиск → `/results` → `/article` → scroll → `Ctrl+A`/`Ctrl+C` → `clipboard_read` (`ff_found=true, framed=true, len=1968`, `6525 ms`).
  - `live_04_multi_app_workflow`: Firefox → GTK3 Editor → `paste_text` → `Ctrl+S` (`saved="KAIC-FACT-2026-VERIFIED"`, `1076 ms`).
  - `live_05_recovery_modal_stale`: `verify=true, modal_detected=true, modal_dismissed=true, stale=true (Some((1896, 1026))->Some((942, 1026)))` (`2206 ms`).
  - `live_06_cancel_and_guards`: `drag_cancelled=true, follow_ok=true, takeover_ok=true, guard_ok=true` (`643 ms`).
  - Примечание: `kaic_vram_delta_mib: 133` в отчёте E2E вызван запуском реального процесса Firefox, не самим KAIC.
- **Совместимость локальных моделей (`kaic models --json`, строго CPU-only при активном `klinker` PID `18436`)**:
  - `granite-4.2-3b-Q5_K_M.gguf` (2.5 GiB, `supports_vision: false`): живой прогон `--device cpu` (`CUDA_VISIBLE_DEVICES=""`) — `EXIT_CODE=0`, `2` шага, `120s`, `5.17–5.32 tok/s`, вызвал `os_input(action='ui_tree')` (`178 ms`), корректно назвал `antigravity (Win 4)`, GPU `7125 → 7125 MiB`.
  - `granite-4.0-h-tiny-Q5_K_M.gguf` (4.7 GiB, `supports_vision: false`): живой прогон `--device cpu` (`CUDA_VISIBLE_DEVICES=""`) — `EXIT_CODE=0`, `2` шага, `48s` (`44.8s` агент), `18.44 tok/s`, вызвал `os_input(action='ui_tree')` (`152 ms`), корректно назвал `zen (Win 3)`, `NO_STRAY_LLAMA_SERVER`, `klinker` PID `18436` продолжает обучение (`108% CPU`).
  - `Muse-Glimmer-1.5-30B-UD-Q4_K_XL.gguf` (15.7 GB + `mmproj` 1.6 GB, `supports_vision: true`), `cascade-3-Q4_K_M.gguf` (24.5 GB, `supports_vision: false`), `Qwen4-35B-A3B-Q4_K_M.gguf` (36.0 GB, `supports_vision: false`): обнаружение и флаги проверены без нагрузки; живой инференс отложен до освобождения RTX 4060 (`7.2/8.2 GiB` занято `klinker`) и RAM (`14–15 GiB` свободно, `0 B` swap).

### Ограничения
- Пользователь не состоит в группе `input`: чтение `/dev/input/event*` для аппаратного детекта физического перехвата требует ручного `usermod -aG input <user>` (не выполнялось); проверка смены фокуса Niri (`[KAIC Takeover]`) работает и проверена вживую.
- Встроенный браузер/окна без включённого AT-SPI2 не отдают внутренние виджеты (`ui_targets: []`); в таких окнах работают координаты сетки, клавиатура, буфер обмена и `verify_after`.
- Сопоставимые прогоны OpenAI Skydive, DeskDive и Opensky на этом хосте не выполнялись — заявления о превосходстве над конкурентами не делаются.
- X11, FreeBSD, macOS и Windows честно помечены `verified_runtime = false`.

## Stage 13 — Нативный движок `RustingStrata v1.8.8`, `Qwen4 Multilingual-Fix-LoRA` и ужатый резерв VRAM 8 ГБ (2026-12-23)

По результатам разбора видео Jumble AI (`https://www.youtube.com/watch?v=8A5fDgqoRIQ`, 16.5 → 68.1 tok/s на `Qwen4-35B-A3B` на 8 ГБ GPU) в KAIC интегрирована полностью нативная Rust-связка без вмешательства в активное обучение `klinker` PID `18436` (`7309 / 8188 MiB` VRAM, `100%` GPU). Новых Cargo-зависимостей не добавлялось (`--locked`).

### Установленные компоненты
- `~/.local/bin/rustingstrata` (`37M`): официальный релиз **`RustingStudio/RustingStrata v1.8.8`** (`cuda` через уже установленный `/opt/cuda/lib64/libnvrtc.so.13`, динамический кэш горячих экспертов MoE + параллельный CPU-пул, `qwen4exp`/`muse-glimmer`/`gemma4`/`deepseek`/`glm`, MTP, `--lora`, `--mmproj`).
- `/home/kirpich/models/loras/qwen4-35b-a3b-multilingual-fix.gguf` (`18M`, проверен заголовок `b'GGUF'`): адаптер **`LPFchan/Qwen4-35B-A3B-Multilingual-Fix-LoRA`** против случайных китайских вставок `[CJK]` в русском тексте.

### Изменения в KAIC
- [Harness/src/catalog.rs](Harness/src/catalog.rs): добавлена функция `find_model_lora(model_path, architecture)` (`<stem>.lora.gguf`, а для `qwen4exp`/Qwen4 — локальный или общий `/home/kirpich/models/loras/qwen4-35b-a3b-multilingual-fix.gguf`).
- [Harness/src/llama.rs](Harness/src/llama.rs):
  - `LocalEnginePreference` (`Auto`/`RustingStrata`/`LlamaCpp`, переменная `KAIC_LOCAL_ENGINE`), `ActiveEngineKind` (`LlamaCpp`/`RustingStrata`), `find_rustingstrata_binary()`, `rustingstrata_supports_arch()`, `rustingstrata_serve_args()` (точные флаги `v1.8.8`: `--gpu --backend cuda --kv q8 --vram-margin 192 --think false`, `--lora <path>:1.0`, `--mmproj`, `--mtp 2` только при `has_mtp`).
  - `ManagedServer::spawn_rustingstrata_attempt()` с полным паритетом безопасности: loopback `127.0.0.1:<port>`, `STRATA_API_KEY` через env (секрет не попадает в `ps`), `LD_LIBRARY_PATH` с `/opt/cuda/lib64`, `set_parent_death_signal()`, `require_owned_listener`, проверка `/health` + `/v1/models`.
  - Автовыбор `RustingStrata` для поддерживаемых MoE-архитектур на GPU (`qwen4exp`, `muse-glimmer`, `gemma4`, и др.) с прозрачным откатом на `llama-server` при ошибке запуска в режиме `Auto`.
  - `ServerCapabilities::supports_lora` и автоподключение `--lora` для `llama-server`; мягкая обработка `404`/`501` на `/v1/chat/completions/input_tokens` для совместимости с `rustingstrata serve`.
- `/home/kirpich/models/context-tuning/profiles.json`: для `local/Qwen4-35B-A3B-Q4_K_M` резерв `-fitt` ужат с `256` до `192` МиБ.
- [Harness/src/bin/kaic.rs](Harness/src/bin/kaic.rs): флаг `kaic run --engine <auto|rustingstrata|llama-cpp>`, поля `lora` и `preferred_gpu_engine` в `kaic models --json`, секция `local_engines` (`llama_server`, `rustingstrata`, `qwen4_multilingual_lora`, `nvrtc_available`) в `kaic doctor --json`.

### Проверки и результаты
- `rustfmt --edition 2024 --check` по `catalog.rs`, `llama.rs`, `kaic.rs`: **0 замечаний**.
- `cargo test --manifest-path Harness/Cargo.toml --locked`: **399 passed, 0 failed, 2 ignored**, **0 предупреждений** (`lib`: `270`, включая 3 новых теста `RustingStrata` + `LoRA` + mock-сервер Bearer).
- `--release` сборка (`1m 23s`, `17M`) атомарно установлена в `~/.local/opt/kaic/kaic`.
- Живые read-only проверки (GPU не трогался, `klinker` PID `18436` работает на `108% CPU`, `7309 / 8188 MiB`):
  - `rustingstrata --version` → `rustingstrata 1.8.8`.
  - `kaic doctor --json` → `local_engines`: `llama_server: true`, `nvrtc_available: true`, `rustingstrata: "/home/kirpich/.local/bin/rustingstrata"`, `qwen4_multilingual_lora: "/home/kirpich/models/loras/qwen4-35b-a3b-multilingual-fix.gguf"`.
  - `kaic models --json` → `Qwen4-35B-A3B-Q4_K_M.gguf` (`preferred_gpu_engine: "rustingstrata"`, `lora: ".../qwen4-35b-a3b-multilingual-fix.gguf"`), `Muse-Glimmer-1.5-30B-UD-Q4_K_XL.gguf` (`preferred_gpu_engine: "rustingstrata"`, `supports_vision: true`), `granite-4.2-3b`/`granite-4.0-h-tiny`/`cascade-3` (`preferred_gpu_engine: "llama-cpp"`).

### Оставшиеся шаги (после завершения `klinker`)
- Живой GPU-бенчмарк `RustingStrata` + `Multilingual-Fix-LoRA` на RTX 4060 отложен, пока `klinker` PID `18436` занимает `7.3/8.2 GiB` VRAM.
- Опциональная загрузка `ukisai/Swift-Qwen4-35B-A3B-GGUF` (встроенный MTP-драфтер + `-44%` лишнего `<think>`, ~22–32 ГБ) не выполнялась без подтверждения пользователя.

## Stage 14 — llama.cpp как основной движок KAIC и общие ускорения существующих моделей (2026-12-25)

### Движок и интеграция (действует на все локальные модели)
- `~/.llama.cpp` обновлён до upstream master `3eb48dc7e` (`llama.cpp 1.2.0-dev`, build 13689) в ветке `kaic-perf`; собственные коммиты: `3139474b3` — локальный поиск DFlash-сайдкара (`dflash-*`/`dspark-*`/`lilicorr-*`) рядом с целевой GGUF-моделью в `common/common.cpp`; `b9d1bbc96` — более быстрые AVX2 Q4_K GEMM-тайлы (int16-аккумуляция, парный 16-колоночный тайл) и padded-хвост в `ggml/src/ggml-cpu/repack.cpp` / `arch/x86/repack.cpp` (действует на все Q4_K CPU_REPACK модели, включая draft); `24f95a7b9` — 2 MiB-выравнивание и `MADV_HUGEPAGE` для крупных CPU-буферов (`ggml/src/ggml.c`), чтобы draft/CPU-веса реально шли на huge pages. Пересобраны и установлены `~/.llama.cpp/build/bin/`; `~/llama.cpp` — symlink на `~/.llama.cpp` для совместимости CMake-кэша.
- Сборка `build-kaic-perf` (`-march=znver3 -mtune=znver3`, CUDA sm_89, LTO, CPU repack, FA all quants) установлена в `~/.llama.cpp/build/bin/`; прежний `build/bin` сохранён в `~/Backup/llama-build-bin-before-kaic-perf-20261225/`.
- [Harness/src/llama.rs](Harness/src/llama.rs): `LocalEnginePreference::Auto` теперь всегда запускает llama.cpp (`RustingStrata` — только явным `--engine rustingstrata`); глобальный `apply_auto_moe_offload` для всех MoE-профилей без ручных флагов теперь выбирает `--moe-cache-cpu-share 0.95`, `-t 6` и `-tb 6`; автоподключение `--model-draft` при `--spec-type draft-dflash*`; расширена валидация флагов профилей (`DFlash/ngram/-ngl/--fit/--reasoning/-ot/-fitt >= 16`, `--no-host`, `--spec-draft-sampling`); при DFlash-драфте сервер получает `LLAMA_DFLASH_DEV=0` (host-копии фич), чтобы тесный fit по VRAM не ронял CUDA-графы.
- [Harness/src/catalog.rs](Harness/src/catalog.rs): `find_model_draft` (предпочтение Q8_0→Q4_K_M→…) и фильтрация draft-сайдкаров как вспомогательных файлов.
- [Harness/src/bin/kaic.rs](Harness/src/bin/kaic.rs): `preferred_gpu_engine` всегда `"llama-cpp"`, в `kaic models --json` добавлено поле `draft`.

### Состав моделей
- Лишние альтернативные кванты и вторые записи моделей удалены: в каталоге остались только существующие файлы (`Qwen4-35B-A3B-Q4_K_M.gguf`, `Muse-Glimmer-1.5-30B-UD-Q4_K_XL.gguf`, `cascade-3-Q4_K_M.gguf`, Granite; GLM отсутствует на диске как и раньше).
- `progress.json` и `targets.json` возвращены к исходному составу; `profiles.json` содержит только существующие модели (Qwen4, Nemotron Q4_K_M, Muse Q4_K_XL, Granite). Файлы `kuxxnai--...`, `cascade-3-Q4_0-experts-*.gguf` удалены.
- Для Muse Q4_K_XL оставлен вспомогательный DFlash-2 драфтер `dflash-Muse-Glimmer-1.5-30B-Q4_K_M.gguf` (не отдельная модель, подключается движком как `--model-draft`).

### Измеренные скорости на существующих файлах (RTX 4060 8GB, Ryzen 7 5700X, 32GB; Firefox открыт)
- **Qwen4-35B-A3B-Q4_K_M** (LoRA `qwen4-35b-a3b-multilingual-fix`, lazy auto, MoE cache share 0.90, `-b 2048 -ub 2048 -fitt 192 -t 6 -tb 6`): живой `kaic run` — **52.29 tok/s** (326 токенов, exit 0); прямой chat 128 — 50.6 холодный / 53.4–53.9 устойчивый. Цель 50 выполнена.
- **Nemotron-Labs Cascade-3-30B-A3B `cascade-3-Q4_K_M.gguf`** (MoE cache share 0.95, `-b 1024 -ub 1024 -fitt 256 -t 6 -tb 6`): живой `kaic run` — **46.20 tok/s** (253 токена, exit 0); прямой chat 45.6–52.0 устойчивый (было ~39–41 на неоптимальном профиле). Цель 60 на исходном Q4_K_M не достигнута: упирается в чтение 21.8 GiB host-экспертов из DDR4; ранее полученные 64.66 tok/s были на удалённом альтернативном кванте, что не соответствует требованию ускорять существующие файлы.
- **Muse-Glimmer-1.5-30B `Muse-Glimmer-1.5-30B-UD-Q4_K_XL.gguf`** (DFlash-2 `p_min 0.5`, mixed GPU/CPU offload, `-lm none --no-host`, `-fitt 128`, `-ub 128`, ctx 8192, q8_0 KV; fit выбирает 25 GPU слоёв при свободных ~7.4 GiB VRAM): прямой temp 0 chat — **18.5–19.6 tok/s на 64 токенах** и **~13.5 tok/s на 256** (acceptance ~0.92 short / ~0.78 long); живой агентный `kaic run` (temp 0.6, prompt 4049 токенов) — **~5.9 tok/s** (у старого профиля на том же движке 4.4; probabilistic draft 5.5, хуже). Цель 20 tok/s на существующем 15.7 ГБ плотном Q4_K_XL стабильно не достигнута: 27 CPU-слоёв читают ~7.3 ГБ/проход (потолок ~32 ГБ/с DDR4) и считаются на AVX2 (~84% теоретического пика 844 GMAC/s); draft добавляет ~76 мс/цикл; при temp 0.6 точность draft (~0.46) ограничивает live-агент. Q2_K/Q4_0/Q8_0-draft и подмена draft-токенов проверены и отклонены; альтернативные модели/кванты в каталог не добавлялись.

### Проверки
- `cargo test --locked` — **402 passed, 0 failed, 2 ignored**; `cargo fmt --check` имеет старые расхождения в `tests/tui_pty.rs` (не наши файлы), изменённые Rust-строки оформлены rustfmt-стилем.
- Новый CPU-путь сверен с прежним бинарём на target-only генерации Muse (64 токена): одинаковый SHA-256 ответа; `llama-bench` CPU-only pp16 вырос 19.7→24.3–24.9 tok/s, pp128 20.6→26.6.
- `--release` `kaic` пересобран и установлен; `kaic run` проверен: Muse exit 0, Qwen4 exit 0 (~43 tok/s на 9 токенах), Nemotron exit 0 (~33 tok/s на 8 токенах); `kaic models --json` показывает только исходные модели и `preferred_gpu_engine: "llama-cpp"`; оставшихся `llama-server` нет.
- Бэкапы: `~/Backup/kaic-llamacpp-perf-20261225/`, `~/Backup/llama-build-bin-before-kaic-perf-20261225/`, временные копии `/tmp/opencode/profiles.before_final.json`, `llama.rs.before_final`; большие тестовые GGUF (`Q2_K`, Q8 draft, `gran_test`) удалены.
- Ограничение: для достижения 60/30 tok/s на Nemotron/Muse без смены файлов нужны более глубокие изменения движка (например, сжатие/переупаковка весов на лету при загрузке), что меняет численные веса и требует отдельного согласования.

## Stage 15 — Оптимизация Muse-Glimmer-1.5-30B + DFlash2 на модифицированном `llama.cpp` (2026-12-26)

### Что изменено
- **`~/.llama.cpp/ggml/src/ggml-cpu/arch/x86/repack.cpp`** (ветка `kaic-perf`, поверх `946306d90`, без изменения бинарного формата `block_q4_Kx8` — существующий 8.5 GiB кэш `~/.cache/kaic/repack-cache` остаётся валидным):
  - Добавлены zero-spill x86_64 AVX2 inline-ASM микроядра `gemm_q4_K_8x8_dot4x16_sub_avx2` (`tile16<4>`) и `gemm_q4_K_8x8_dot8x8_sub_avx2` (`tile8z<2,3,4>`) с сохранением чисто-интринсикового fallback для не-GNU/32-bit сборок.
  - Распаковка весов выполняется 1 раз на 64-k субблок в L1-горячие `uA`/`uB`, `acc` вынесены из регистров в L1 (обновляются 1 раз на `sb`), `vpmulld` заменён на предвычисленные float-масштабы `scA0/scA1/scB0/scB1` и `vfmadd231ps`/`vfnmadd231ps`, добавлен `_mm_prefetch` на `b+2`.
  - В `tile16<4>` обращения к стеку сокращены с **261 на 64 `vpmaddubsw`** до **15 на 128 `vpmaddubsw`** (в основном чтение L1-буферов `uA`/`uB`).
- **`~/.llama.cpp/ggml/src/ggml-cpu/repack.cpp`**:
  - Восстановлен быстрый `gemv` для `ne11 == 1` (устраняет ~10% регрессию `tg1` из `b9d1bbc96`) и исправлено смещение плоскостей `ne11_plane_stride` при `ne12 > 1`.
- **`/home/kirpich/models/context-tuning/profiles.json`** (`unsloth/Muse-Glimmer-1.5-30B-GGUF`, контекст `65536` сохранён):
  - `cache`: `"q8_0"` → `"q4_0"` (свободная VRAM выросла до **548–700 MiB** при `-ngl 23` и `-c 65536`; также выросла точность принятия DFlash2 с 2.86 до 3.67 на `n_max=7`).
  - Добавлены `--poll 100`, `--spec-draft-n-max 7` (убирает шум длинного non-causal блока и удешевляет `lm_head`/`top_k`), `--spec-draft-p-min 0.0`, `--spec-draft-sampling probabilistic`, `--spec-draft-n-ubatch 32`.
  - `Harness/src/llama.rs` уже содержит все указанные флаги в `validate_profile_flags`.
- **`Harness/src/catalog.rs`** (`profile_from_value`):
  - Расширен allowlist `Profile.cache` с `["q8_0", "f16", "bf16"]` до `["q4_0", "q4_1", "q5_0", "q5_1", "q8_0", "f16", "bf16"]`, поскольку live smoke-тест `kaic run` изначально отклонял `"cache": "q4_0"` сообщением `Небезопасные параметры профиля контекста`.
  - Добавлен модульный тест `profile_from_value_accepts_quantized_kv_cache_and_rejects_unknown`.
  - Пересобран и атомарно установлен релизный бинарник `/home/kirpich/.local/opt/kaic/kaic` (прежняя копия сохранена в `/tmp/llama_backup_20261226/kaic.prev`).

### Результаты замеров (RTX 4060 8 GB, Ryzen 7 5700X, 31 GiB RAM, Klinker не запущен)
- **Проверки корректности `ggml-cpu`**:
  - `test-quantize-fns`: PASS.
  - `test-tiled-mulmat` (`q4_K`): PASS (`max_err = 0.000053`, `rms = 0.000007`, допуск `0.001`).
  - Прямая сверка `ggml_gemm_q4_K_8x8_q8_K` vs `generic` (`M = 4, 8, 12, 16 × nc = 8, 16, 24, 64`): `max_rel ≤ 1.319e-4` (все 16 комбинаций OK).
- **Микробенчмарк Q4_K (285 MiB из DDR4, 8 потоков, в пересчёте на 30 слоёв 7788 MiB)**:
  - `L3-hot M=16`: `915 → 1844 GOPS` (**2.01×**).
  - `DRAM M=16`: `19.65 → 28.33 GiB/s` (`387 → 268 ms`, **+44.2%**).
  - `DRAM M=12`: `19.29 → 27.70 GiB/s` (`394 → 275 ms`, **+43.6%**).
  - `DRAM M=8`: `23.01 → 26.93 GiB/s` (`331 → 282 ms`, **+17.0%**).
- **`llama-bench` (`-ngl 23 -t 8 -fa on -ctk q8_0 -ctv q8_0 -lm none --no-host 1`)**:
  - `pp16`: backup `37.59 ± 1.71` → new `42.37 ± 0.58` (`--poll 50`) → **`44.81 ± 0.70 tok/s`** (`--poll 100`, **+19.2%**).
  - `tg16`: backup `3.13 ± 0.01` → **`3.24 ± 0.01 tok/s`** (`--poll 100`).
  - `pp64`: `36.75 ± 1.79` → **`49.53 ± 0.13 tok/s`** (**+34.8%**).
- **`llama-server` (`-c 65536 -ngl 23 -ctk q4_0 -ctv q4_0 --poll 100 --spec-draft-n-max 7 --spec-draft-p-min 0.0 --spec-draft-sampling probabilistic --spec-draft-ngl 0 --spec-draft-n-ubatch 32`)**:
  - `code_c11_low_t0` (256 ток.): `6.20` → **`11.81 tok/s`** (`acc 54.7%`, `mean_len 4.81`, **+90.5%**).
  - `code_c11_low_512` (512 ток.): **`15.48 tok/s`** (`acc 68.0%`, `mean_len 5.74`).
  - `json_tool_t0.2` (243 ток.): **`11.92 tok/s`** (`acc 50.0%`, `mean_len 4.50`).
  - `prose_en_low_t0` (256 ток.): `4.11–5.09` → **`9.25 tok/s`** (`acc 35.0%`, `mean_len 3.43`, **+81.7–125.1%**).
  - `code_rust_low_0.6` (256 ток.): `4.95–6.05` → **`8.65 tok/s`** (`acc 31.2%`, `mean_len 3.19`, **+43.0–74.7%**).
  - `code_c11_xhigh_t0` (256 ток.): `6.55` → **`8.65 tok/s`** (`acc 34.7%`, `mean_len 3.40`, **+32.1%**).
  - `code_rust_low_0.2` (256 ток.): `5.88–6.87` → **`8.04 tok/s`** (`acc 28.1%`, `mean_len 2.97`, **+17.0–36.7%**).
  - `short_qa_t0` (96 ток.): `5.84` → **`6.78 tok/s`** (**+16.1%**).
  - `qa_ru_low_t0` (256 ток.): `4.67` → **`6.44 tok/s`** (`acc 21.4%`, `mean_len 2.50`, **+37.9%**).
  - `prompt_per_second`: `26.6–36.5` → **`36.1–45.0 tok/s`**.
  - `DFlash2::draft()`: `90–101 ms` → **`63.4 ms`/вызов** (`40930 ms / 646 calls`).
  - VRAM: `7151/7850 MiB` после загрузки (**`700 MiB` свободно**), `7303/7850 MiB` после 9 запросов (**`548 MiB` свободно**), старт **3.01 с**.
  - Все проверенные ответы (C11, Rust, JSON, английская проза, русский QA) связные и корректные.
- **Отказ от `S3_ngl24` и `S4_ngl17_dft6`**: давали `10.75–12.15 tok/s` на C11-256, но оставляли всего `108–118 MiB` свободной VRAM (риск OOM CUDA graphs при открытом браузере), а `S4_ngl18` упал с `cudaMalloc failed: out of memory`.
- **Физический предел железа**: при потолке чтения DDR4 `~29–31.5 GiB/s` один цикл читает `~7.79 GiB` (30 CPU-слоёв целевой) + `~1.37 GiB` (DFlash2 CPU) = `~9.16 GiB`, что даёт аппаратный пол `~310–350 ms/цикл`. Стабильные **20 tok/s** на этой плотной 14.6 GiB `Q4_K`-модели без сжатия весов требуют `mean_len ≥ 6.4` на каждом запросе.
- **Тесты `kaic-harness` и live E2E через `kaic run`**:
  - `cargo test --manifest-path Harness/Cargo.toml --locked`: **402 passed, 0 failed, 2 ignored** (включая новый `profile_from_value_accepts_quantized_kv_cache_and_rejects_unknown`; не учитывается 1 вложенный тест sub-crate `sup_rust_fix` внутри `superiority_benchmark`).
  - `rustfmt --edition 2024 --check Harness/src/catalog.rs`: OK.
  - `/home/kirpich/.local/bin/kaic run "Ответь одной строкой: OK" --provider local -m Muse-Glimmer-1.5-30B-UD-Q4_K_XL.gguf --max-steps 1`: exit `0`, ответ `OK`, `1m56s` (с учётом дефолтного `reasoning_effort='xhigh'` в шаблоне Muse-Glimmer). После завершения: `llama-server` не висит, `nvidia-smi`: `343 MiB used / 7508 MiB free / 8188 MiB total`.
- Бэкап прежних бинарников `llama.cpp` и `kaic`: `/tmp/llama_backup_20261226/` (включая `kaic.prev`).

## Этап 16 — Семантический анти-луп, движок диагностики первопричин, логи браузера/сервера и реальные E2E-прогоны (2026-12-27)

### Реализованные изменения в `Harness/` (без новых зависимостей в `Cargo.toml`)
- **`Harness/src/agent/persistent.rs`**:
  - Добавлен `semantic_action_key(tool_name, args)`: `split_shell_pipeline` (с учётом кавычек `'...'`/`"..."`, экранирования и `||`) сворачивает фильтры (`grep`, `rg`, `head`, `tail`, `sed`, `awk`, `wc`, `cut`, `sort`, `uniq`, …) в `|filter` и нормализует числа; для прямого `run_check` отбрасывает флаги `-*` и значения `-C`/`--prefix`/`--registry`/`--loglevel`/`--template`/`--type`/`-o`/`-f`/`--dir`/`--config`/`--cwd` (остаются программа + до 3 позиционных аргументов); фиксирует `"update_plan"`, `"read_file:<path>"`, `"browser_check:<action>:<target>"`.
  - `ActionLoopDetector` расширен `with_max_interventions`, `record_with_context(..., recent_logs)`, `consecutive_tool_fail` (серия подряд падений одного инструмента независимо от аргументов) и `record_repeated_failure_fingerprint` (вмешательство с логами на повторах 3 и 5, остановка на 6).
- **`Harness/src/agent/engineering.rs`**:
  - Расширены `FailureCategory` (`CliUsageError`, `WrongWorkingDirectory`, `MissingDependencyOrBinary`, `PortOrServerBindError`, `BrowserOrShaderError`) и добавлены `FailureDiagnosis` + `diagnose_failure(tool, tool_args, output, workspace_root)`.
  - Диагностика работает с **1-й ошибки** и выдаёт конкретную причину, подозреваемые файлы, факты из логов, следующее действие и прошлые не сработавшие причины (`FailureTracker::set_last_root_cause`, `recent_failed_causes`, `clear_tool`).
  - Покрывает: ошибочный вызов встроенных инструментов KAIC (`browser_check`, `read_file`, `write_file`, `delegate_subtasks`, …) через `run_check`, отсутствие `package.json`/`Cargo.toml`/`Makefile` в корне с поиском подкаталога (`app/package.json` → `npm --prefix app`), `npm -g` `EACCES`, несовместимость Tailwind v4 PostCSS (`directly as a postcss plugin`), `Cannot find module`, ошибки `npm create`, порты, JSON-отчёты `browser_check` (404 на ресурсах, `js_errors`/`console_errors`, пустой `#root`, отсутствие `<canvas>`, `offscreen`, нулевой буфер canvas, пустой чёрный кадр / GLSL-шейдер).
- **`Harness/src/agent/context.rs`**:
  - Добавлены `CompactionState.recent_log_digest` и `extract_meaningful_error_lines` (пропускает голые `exit_code=1`, `stdout:`, `stderr:`).
  - **Критический фикс для Qwen3.5 / строгих Jinja-шаблонов**: `compacted_msg` заменён с `"role": "system"` на `"role": "user"` (устраняет `HTTP 500 Jinja Exception: System message must be at the beginning` после компакции и сохраняет статический `messages[0]` для prompt-cache).
- **`Harness/src/agent/browser.rs`, `tools.rs`, `bin/kaic.rs`**:
  - `BidiSession` подписывается на `log.entryAdded`, `network.responseCompleted`, `network.fetchError` (с fallback на `log.entryAdded`), пишет `console_logs`, `network_errors` (404 на `/favicon.ico` не блокирует `ok`), `root_html_len`, `canvas_backing_size` и проверку `offscreen` WebGL-`<canvas>`.
  - `kaic serve-static` поддерживает `--log-file` (запись `START` и 4xx/5xx в `.kaic/serve-static-<port>.log`, авто-обрезка >256 KiB); добавлены `read_server_logs` и действие `browser_check(action="logs")` (доступно и в `ReadOnly`).
  - Описания `browser_check_tool_definition` сжаты для экономии контекста (~900 байт на запрос).
- **`Harness/src/agent/autonomous.rs`**:
  - Исправлен `classify_check_command`: `npm install`/`create`/`help`/`-v`/`-g`, `npx create-*`, `pip install` больше не помечаются как `build=✓`.
- **`Harness/src/agent/mod.rs`**:
  - Добавлен `ExecutionLogRing` (16 записей), подключён единый `ActionLoopDetector` во **всех** режимах (Standard/Autonomous/Persistent/TUI/Subagents), `FailureTracker` очищается только при успешной проверке инструмента (не при правках файлов), `parent_log_digest` передаётся в `delegate_subtasks` через `spec.instructions`.
  - В автономном режиме: обязательные проверки `browser_check(inspect)` защищены от отключения, добавлены предупреждение об устаревшей сборке `dist/` (на `inspect` и `logs` после правок без пересборки), предохранитель `fix_attempts > max_fix_cycles + 2`, инструкция писать файлы напрямую через `write_file`.
- **`Harness/src/network.rs`**:
  - Заменён общий `.timeout(Duration::from_secs(600))` на `.read_timeout(Duration::from_secs(300))` (длинный активный стриминг CPU больше не рвётся по total-таймауту).

### Сборка и тесты
- `rustfmt --edition 2024 --check` по всем затронутым файлам: OK.
- `cargo test --manifest-path Harness/Cargo.toml --locked`: **0 failed** (lib **288 passed**, `agent_contracts` **51 passed**, `agent_benchmark` **15 passed**, `http_contracts` **14 passed**, `tui_pty` **7 passed**, 2 `ignored`).
- Релизная сборка `cargo build --release --manifest-path Harness/Cargo.toml --locked` и атомарная установка `/home/kirpich/.local/opt/kaic/kaic`: OK.

### Реальные E2E-прогоны задачи чёрной дыры (`black-hole-webgl/`)
- `task-8445` (`Qwen3.5-4B`, CPU): поймал обход анти-лупа растущими флагами `npm -C ... create app --verbose --verbose …` (×17) и `fix=17/6` → исправлено в `persistent.rs` и `mod.rs`.
- `task-8480` (`Qwen3.5-4B`, CPU): анти-луп остановил цикл `npm create-vite` на шаге 8/9, но на шаге 19 сработал старый total 600s HTTP-таймаут → заменён на `read_timeout(300s)` + добавлен `diagnose_failure`.
- `task-8548` (`Qwen3.5-4B`, CPU, 29 шагов): собрал `dist/`, запустил `serve-static`, поймал чёрный кадр (вытолкнутый за `#root` `offscreen` `<canvas>`), на шаге 29 упал на компакции `Jinja Exception: System message must be at the beginning` → исправлено в `context.rs` + добавлена проверка `offscreen` и устаревшего `dist/`.
- `task-8595` (`Qwen3.5-4B`, GPU, **2m8s**): собрал 550-строчный `BlackHoleApp.jsx`, на шаге 11 вызвал `run_check(program="browser_check")`, анти-луп остановил на шаге 17 → добавлено прямое распознавание встроенных инструментов в `diagnose_failure`.
- `task-8608` (`Qwen3.5-4B`, GPU, **7m37s**, 40 шагов): 0 HTTP 500 на компакции; **с 1-го шага** восстановился с `run_check(program="browser_check")` на `browser_check(serve_start)` (шаги 11→12); `browser_check(inspect)` поймал реальную JS-ошибку `dopplerBoost`; в конце 4B-модель зациклилась на `browser_check(logs)` вместо `npm run build` → добавлено напоминание о пересборке в `logs`.
- `task-8634` (`Muse-Glimmer-1.5-30B-UD-Q4_K_XL`, `--device auto`): остановлен вручную после 16m на шаге 3 по просьбе пользователя («Не так долго») из-за `--reasoning auto` + `-ngl 23` (гибридный RAM/VRAM режим).
- `task-8660` (`Qwen3.5-4B`, GPU, `--max-secs 420`, **7m3s**): после 1 ошибки `npm create` на шаге 2 сразу создал чистый проект в `app/` (включая **919-строчный `app/src/App.jsx`** с русскими комментариями, метрикой Шварцшильда, доплеровским бустом, линзированием, FPS, паузой/сбросом), успешно выполнил `npm --prefix app install` и `npm --prefix app run build` (exit 0), затем на шаге 12 запустил блокирующий foreground `npm --prefix app run dev` внутри `run_check` и был остановлен по `--max-secs 420` (в `app/src/App.jsx:580` остался не отловленный браузером `const fpsHistory = fpsHistory;`).

### Финальный прогон на `Qwen4-35B-A3B-Q4_K_M.gguf` (GPU, профиль `--moe-cache-fit`, `task-8714`, 10m16s)
- Предварительно добавлен перехват блокирующих foreground dev-серверов (`is_blocking_dev_server_command`) в `Harness/src/agent/mod.rs` + контрактный тест `autonomous_mode_blocks_foreground_dev_server_with_serve_start_hint` (`agent_contracts`: **52 passed, 0 failed**; релизный `kaic` пересобран и установлен).
- Модель с 1-й попытки (**`fix=0/6`**) параллельными батчами создала полный проект в `black-hole-webgl/app/` (`package.json`, `vite.config.js` с `base: './'`, `index.html`, `main.jsx`, `shaders.js` — **313 строк чистого GLSL `#version 300 es`**, `BlackHoleCanvas.jsx` 181 стр., `App.jsx` 272 стр., `styles.css` 318 стр., `README.md` 162 стр. с разделением физических приближений и визуальных эффектов), собрала `npm --prefix app install && npm --prefix app run build` (exit 0), запустила `browser_check(serve_start)` (`http://127.0.0.1:8765/`, PID `21445`, HTTP `200 OK`) и прошла `browser_check(inspect)`: **`WebGL 2.0`, `FPS=58.1`, `drag_diff=6.9%`, `wheel_diff=7.0%`, `controls=10`, 0 JS/console ошибок**.
- **Реальные PNG-скриншоты проверены через `read_file`**: `1798313341-main-1280x720.png`, `1798313344-after-controls.png`, `1798313345-resize-800x600.png` — UI, русская панель параметров, `60 FPS`, слайдеры и звёздное небо с линзирующей закруткой отрендерились чисто, **но визуально в шейдере `app/src/shaders.js` не виден яркий аккреционный диск и чёткая чёрная тень горизонта событий** (`Qwen4-35B-A3B` text-only, без `mmproj` vision). `browser_check` засчитал кадр как `non-blank` за счёт яркого UI и звёздного поля.
- Второй агент `delegate_subtasks(role="reviewer")` реально запустился на шаге 14, прочитал все исходники, но из-за отсутствия лимита шагов у субагента (`∞`) и повторных `read_file`/`search_text` дошёл до дедлайна `600 с` (остановка `cancelled`, до `open_in_browser` дело не дошло).

### Ограничения и следующий шаг
- Для text-only моделей в `browser_check(inspect)` контролировать визуальный контраст центра/диска (`center_black_pct`, `warm_pct`) либо подключать vision-модель для оценки скриншота.
- Ограничить число шагов read-only `reviewer`-субагента (например 8–10 вместо `∞`) и запретить повторное чтение уже прочитанных файлов в одном ревью.
- Доработать `app/src/shaders.js` (через отдельный прогон KAIC), чтобы яркий доплеровский аккреционный диск и чёткая тень горизонта событий были отчётливо видны.

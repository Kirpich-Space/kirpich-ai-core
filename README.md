<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="Desige/kaic-wordmark-on-dark.svg">
    <img alt="KAIC — Kirpich AI Core" src="Desige/kaic-wordmark-on-light.svg" width="340">
  </picture>
</p>

<h3 align="center">100% Native Rust AI Agent Environment — Terminal UI and CLI (NDJSON).</h3>

<p align="center">
  <a href="LICENSE"><img alt="License GPL-3.0" src="https://img.shields.io/badge/license-GPL--3.0-blue?labelColor=141416"></a>
  <img alt="Pure Rust" src="https://img.shields.io/badge/core-Pure%20Rust-D2602C?labelColor=141416">
  <img alt="No Web Stack" src="https://img.shields.io/badge/web%20stack-eliminated-1C1C20?labelColor=0B0B0C">
  <img alt="Linux tested" src="https://img.shields.io/badge/Linux-tested-5DB57A?labelColor=141416">
  <img alt="FreeBSD unverified" src="https://img.shields.io/badge/FreeBSD-unverified-6E6E76?labelColor=141416">
  <img alt="Local-first" src="https://img.shields.io/badge/inference-local--first-5FC2B0?labelColor=141416">
</p>

**KAIC (Kirpich AI Core)** is a local-first AI agent runtime and coding workbench written cleanly in **Rust** (with targeted `x86_64` inline Assembly acceleration and portable Rust fallbacks). Zero Electron, zero Node.js, zero Chromium, zero telemetry.

Instead of emitting static one-shot plans, KAIC iterates inside your workspace — inspecting files, applying unified patches (`apply_patch`), executing real project builds and tests, repairing malformed local-model tool calls, compacting context when budgets fill, and coordinating bounded subtasks — while keeping **files, execution policies, approvals, and external transmission under your control**.

<p align="center">
  <img alt="KAIC Native Rust Architecture" src="Desige/kaic-architecture.svg" width="960">
</p>

Run `kaic` for the terminal harness and `kaic run --ndjson` for automation. The [terminal guide](Harness/README.md) covers model APIs, localization, memory, Telegram schedules and video rendering.

**Target OS scope: Linux and FreeBSD.** Verified on **Linux x86_64** (POSIX terminal, kernel `openat(O_NOFOLLOW)`, `prctl`, `/proc/net/tcp`). **FreeBSD** adapters (`procctl`, `sockstat`, POSIX `termios`) are implemented in [`Harness/src/platform.rs`](Harness/src/platform.rs) but **not yet runtime-tested** on a live FreeBSD host.

---

## Native Terminal UI (`kaic`)

Built natively on POSIX `termios` + `libc::poll` + `SIGWINCH` with zero external TUI dependencies (`TrueColor`, `ANSI-16`, and `NO_COLOR`/`--no-color` plain mode):

- **Minimalist workspace layout**: compact KAIC banner, model and context indicator, and policy controls, scrollable transcript, multiline composer (`Ctrl+J` / `Shift+Enter` / `Alt+Enter` + bracketed paste).
- **Real-time workflow UX**: live streaming text deltas, native syntax highlighting in code blocks (`rust`, `python`, `c`/`cpp`, `sh`, `json`, `asm`), collapsible tool execution cards (`Ctrl+O` / `Ctrl+T` / `/toggle`), inline colorized unified diffs, and subtask status.
- **Reliability & safety**: slash-command autocomplete (`Tab` / `Up` / `Down`), persistent command history (`tui-history.json`) and terminal sessions (`state.json`), modal HITL approval bar (`[y]` approve once / `[n]` deny / `[Esc]` cancel; bare `Enter` never approves), ANSI escape stripping on untrusted outputs, and instant `Esc` cancellation.

---

## Model Providers

Terminal KAIC runs its own agent loop, tools, file policies and approvals. Choose a local GGUF, loopback Ollama, an OpenAI-compatible endpoint, or Anthropic Messages. The provider handles inference. Included API presets cover OpenAI, Anthropic, Google Gemini, OpenRouter and other compatible services.

API keys come from the environment or the TUI data directory's private `.env`. Provider keys are sent only to the matching scheme, host, and port. To authenticate to a custom endpoint, set `KAIC_OPENAI_API_ENDPOINT` with `KAIC_OPENAI_API_KEY`, or `KAIC_ANTHROPIC_API_ENDPOINT` with `KAIC_ANTHROPIC_API_KEY`.

To send context to a remote provider, use `--allow-external` or enter `/consent on` in the TUI. Selecting a provider or saving its key does not grant this permission.

---

## Quick Start (Linux x86_64)

```bash
# Build and run CPU test suites across all active Rust crates
cargo build --manifest-path Harness/Cargo.toml --locked
cargo test --manifest-path Harness/Cargo.toml --locked
cargo test --manifest-path kaic-project/kaic-backend/Cargo.toml --locked
cargo test --manifest-path kaic-project/kaic-tui/Cargo.toml --locked

# Launch Native Terminal UI (also automatic when DISPLAY and WAYLAND_DISPLAY are unset)
./Harness/target/debug/kaic --workspace /abs/path/to/project

# Run headless NDJSON agent turn
./Harness/target/debug/kaic run \
  --workspace /abs/path/to/project \
  --provider ollama \
  --model qwen2.5-coder:14b \
  --policy workspace-write \
  --exec-policy confirm-user-code \
  --task "Fix failing unit test via apply_patch and verify with run_check" \
  --ndjson
```

---

## Security & Control Guarantees

1. **Separated File Policy & Code Execution Policy**: file operations use step-by-step kernel `openat(O_DIRECTORY | O_NOFOLLOW)` + `renameat`; `run_check` supports real builds (`cargo`, `make`, `pytest`, `npm`) under independent `ExecPolicy` and is honestly marked `NoneUserPrivileges` (not disguised as an OS sandbox).
2. **Dynamic Interaction Disabled By Default**: multi-agent `SeatManager` (`<= 4` seats), `AtomicSeatGate` (`x86_64` `lock cmpxchg`/`xchg` + portable fallback), and live editing default to **OFF** (`[DYN:OFF]`). See [`kaic-project/docs/dynamic-interaction-architecture.md`](kaic-project/docs/dynamic-interaction-architecture.md) for current internals and planned OS/TTY (`Wayland`, `X11`, `uinput`, `FreeBSD`, `tmux -CC`) adapters.
3. **Single-Use SHA-256 Approvals & Version-Bound Subtasks**: approvals bind `(request_id, SHA-256(task_id || tool || args))`; subtask verification invalidates automatically (`invalidated_after_edit`) on any subsequent file edit.

---

## License

Licensed under **GNU General Public License v3.0 (`GPL-3.0-only`)**. See [`LICENSE`](LICENSE) and [`Harness/THIRD_PARTY_NOTICES`](Harness/THIRD_PARTY_NOTICES).

**Author**: Kirpich Space Company — native Rust engineering tools alongside [EmbedIDE](https://github.com/Kirpich-Space/EmbedIDE).

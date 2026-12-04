# KAIC Harness

The native Rust terminal interface and headless agent runner. Build with Cargo from the repository root:

```bash
cargo build --manifest-path Harness/Cargo.toml --locked
cargo test --manifest-path Harness/Cargo.toml --locked
./Harness/target/debug/kaic --workspace /path/to/project
./Harness/target/debug/kaic run --workspace /path/to/project --ndjson "Summarize the README"
```

Use `kaic models` and `kaic providers` to see the available models and providers. The terminal UI uses `/provider` and `Ctrl+P` to choose a model. Remote providers require explicit context-sharing consent.

## Documentation

- [Agent policies and platform support](AGENT_BOUNDARIES.ru.md)
- [Dynamic interaction](../kaic-project/docs/dynamic-interaction-architecture.md)
- [License](../LICENSE)

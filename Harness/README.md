# KAIC Harness

The native Rust terminal interface and headless agent runner. Build with Cargo from the repository root:

```bash
cargo build --manifest-path Harness/Cargo.toml --locked
cargo test --manifest-path Harness/Cargo.toml --locked
./Harness/target/debug/kaic --workspace /path/to/project
./Harness/target/debug/kaic run --workspace /path/to/project --ndjson "Summarize the README"
```

Use `kaic models` and `kaic providers` to see the available models and providers. The terminal UI uses `/provider` and `Ctrl+P` to choose a model. Remote providers require explicit context-sharing consent.

Open `kaic subscriptions` or `/subscriptions` to manage OpenCode Go, ChatGPT and Antigravity. See the [connection and quota guide](SUBSCRIPTIONS.ru.md) for private key entry, dynamic selection, spending controls and local disconnect.

For subscriptions, sign in through the installed Codex, Claude Code or Antigravity CLI, then select it with `/auth codex`, `/auth claude` or `/auth agy`. Choose among the subscription models in the corresponding `Ctrl+P` tab. KAIC uses the installed CLI for each model turn in a separate temporary directory. KAIC executes requested tools in the workspace under its own policies.

```bash
kaic run --provider codex --allow-external "Summarize the project README"
```

In scripts, use `codex`, `claude_cli` or `agy` for subscriptions. For Antigravity choose a Gemini ID from `kaic subscriptions models agy` with `--model <id>`. Set API credentials through the environment or `/key` when you select an API provider.

### Interface languages

Terminal KAIC defaults to English. Set `KAIC_LANG=ru` for the Russian interface. To add or override translations, point `KAIC_LOCALE_FILE` at a UTF-8 JSON object keyed by the English label. Missing entries use the selected built-in language.

```json
{
  "Prompt": "Consulta",
  "Models": "Modelos",
  "Providers": "Proveedores",
  "Sessions": "Sesiones",
  "Session settings": "Ajustes de sesión",
  "Commands": "Comandos",
  "Enter a task or question · / commands": "Escribe una tarea o pregunta · / comandos"
}
```

Run `KAIC_LANG=es KAIC_LOCALE_FILE=/path/to/es.json kaic` to apply the catalog. The model follows the language of the user's message independently of interface labels.

### Terminal Swarm

Enter `/swarm` before your next task to use four agents. Use `/swarm N` to select 2–4 seats or `/swarm off` to disarm it. The team plans, delegates, combines and reviews the result for every team size. `/agents` shows the individual assignments and findings. `Esc` cancels the turn without reverting saved changes.

The seats use one selected backend sequentially and share a time, step and tool budget. Helpers are read-only and cannot run commands. Only the lead can write files or run commands, subject to approval. Model review is not test evidence; an unclear verdict does not mark the draft as accepted.

### Automatic memory

KAIC saves plain introductions such as “My name is …” in `memory/profile.json` inside its data directory. The model can also choose to save durable preferences and working habits from ordinary conversation. KAIC checks the quote against the latest user message. Local models receive relevant project notes and a few profile notes, including the saved introduction.

The full conversation stays in `state.json` when KAIC shortens the model prompt, including when you use `/compact`. KAIC retrieves relevant excerpts from the older part of the same session and keeps recent turns within the context budget. Resume the session to use the saved history after a restart.

Use `/memory global list` and `/memory list` to review notes. `/memory global forget <key>` and `/memory forget <key>` remove them. `KAIC_MEMORY=off` disables automatic capture. Saved memory is automatically included in local-model context only.

### Telegram jobs

Provide `KAIC_TELEGRAM_BOT_TOKEN` and `KAIC_TELEGRAM_CHAT_ID` in the service environment. The second value is the owner's private chat ID. Open the bot conversation and press **Start**. Jobs use the service host's local time and persist each day's execution before delivery. Edit the JSON file and restart the service to apply changes.

```json
[
  {
    "id": "morning",
    "daily_at": "08:00",
    "ends_on": 20261231,
    "action": {"type": "reminder", "text": "Review today's publishing plan."}
  },
  {
    "id": "digest",
    "daily_at": "19:00",
    "action": {
      "type": "channel_digest",
      "source": -1001234567890,
      "prompt": "Write a concise news digest in English."
    }
  }
]
```

```bash
kaic telegram jobs-check jobs.json
kaic telegram serve --jobs jobs.json --model "$LOCAL_GGUF" --market-at 08:00
```

- `reminder` sends fixed text. `report` generates a message from a `prompt`.
- `channel_digest` uses new posts received by the bot from the configured channel. By default the result goes to the private chat. Set `publish_to` to a numeric channel ID for publication.
- `channel_post` generates a post from a `prompt` and sends it to the numeric `destination`.
- Publication requires `--allow-channel-posts` and the bot's channel administrator permission to post. Publication uses the channel's Telegram attribution. The Bot API delivers new updates visible to the bot.
- The optional `starts_on` and `ends_on` are integer dates in `YYYYMMDD` form. Keep the service running for scheduled delivery. [Telegram Bot API](https://core.telegram.org/bots/api)

### Video editing

Install FFmpeg with `libx264`, AAC, and `ffprobe`. Run commands from the workspace. Native agents can inspect media with `video_probe`, write a JSON timeline and render it with `video_render` when asked to edit video.

```bash
kaic video cinema film.mp4 intro.mp4 main.webm
kaic video cinema --music score.wav film-with-music.mp4 intro.mp4 main.webm
```

Cinema mode assembles full clips in the order given at 1920×804 and 24 fps. It applies the film grade, keeps narrow shots fully visible, uses straight cuts between shots, and fades in and out at the ends. For exact cut points and transitions, use a timeline:

```json
{
  "width": 1920,
  "height": 804,
  "fps": 24,
  "look": "film",
  "framing": "fill",
  "edge_fade_seconds": 0.35,
  "normalize_audio": true,
  "music": {"file": "score.wav", "gain_db": -18, "duck": true},
  "clips": [
    {"file": "intro.mp4", "start": 2.0, "end": 7.5,
     "transition": {"kind": "dissolve", "seconds": 0.5}},
    {"file": "main.webm", "start": 0.0, "end": 12.0, "framing": "fit"}
  ]
}
```

```bash
kaic video inspect intro.mp4
kaic video scenes intro.mp4
kaic video render edit.json output.mp4
```

`kaic video scenes` and the agent's `video_scenes` tool suggest timestamps for visual cuts in the first ten minutes of a clip. Review the suggested cuts before including them in a timeline.

Each shot can override `look` (`natural`, `film`, `warm`, `cool`, or `monochrome`) and `framing` (`fit` for the whole picture or `fill` for a centered crop). A `transition` overlaps the outgoing shot with the next one using `dissolve` or `fade_to_black` and crossfades their audio. An omitted transition gives a straight cut. Legacy `fade_seconds` still fades each clip individually.

Set `gain_db` on a clip to adjust its source audio. Music is optional and plays once. Use `start` to skip into the music file and `duck` to lower the music whenever the source audio rises. `normalize_audio` targets −16 LUFS for the finished track. The renderer verifies video frame count, dimensions, audio and duration before creating a new MP4. [FFmpeg filters](https://ffmpeg.org/ffmpeg-filters.html)

## Documentation

- [Agent policies and platform support](AGENT_BOUNDARIES.ru.md)
- [Dynamic interaction](../kaic-project/docs/dynamic-interaction-architecture.md)
- [License](../LICENSE)

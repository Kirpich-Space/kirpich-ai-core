//! Встроенные в бинарник KAIC навыки (`[kaic-builtin]`) и системные промпты
//! для агентного харнеса и динамического режима управления ОС (Artix/Linux).

pub struct BuiltinSkill {
    pub id: &'static str,
    pub description: &'static str,
    pub content: &'static str,
}

pub const BUILTIN_SKILLS: &[BuiltinSkill] = &[
    BuiltinSkill {
        id: "kaic-dynamic-mode",
        description: "Динамический режим KAIC 2.0 (уровень Skydive): наблюдение (observe + AT-SPI2 Set-of-Mark), точное управление мышью/клавиатурой /dev/uinput, drag_drop, clipboard, dry_run и сценарии.",
        content: r#"# KAIC Dynamic Mode 2.0 (уровень Skydive)

Ты работаешь внутри нативного агентного харнеса KAIC (Pure Rust) на Linux (Artix Linux / runit / Wayland Niri / X11).

## Возможности KAIC Dynamic Mode 2.0 (`os_input`)
- `observe` — быстрый PPM-захват (~25 мс), структурированный список окон Niri, AT-SPI2 бейджи `[1]..[N]` (Set-of-Mark), визуальный diff и перекрестие курсора.
- `ui_tree` — лёгкий снимок интерактивных контролов окна через AT-SPI2.
- `click_target(target_id|query)` — точный клик по центру элемента без угадывания пикселей.
- `move_to`, `click_at`, `double_click_at`, `triple_click_at`, `hover_at`, `drag_drop(x,y,to_x,to_y)`, `scroll_at(x,y,delta,dx)`.
- `type_text` — реальная посимвольная печать (`/dev/uinput`, ЙЦУКЕН и QWERTY с автопереключением раскладки).
- `clipboard_read`, `clipboard_write`, `paste_text` — быстрая вставка длинного текста через `wl-clipboard`/`xclip` + Ctrl+V.
- `wait_screen_change(wait_ms, threshold_pct)` — ожидание визуального отклика без слепого `sleep`.
- `verify_after: true` — автопроверка изменения экрана после действия (visual diff).
- `dry_run: true` — превью запланированных точек без физического ввода.
- `save_workflow` / `list_workflows` / `run_workflow` — переиспользуемые настольные сценарии с проверкой `expect_window`.
- Опасные действия (`Alt+F4`, `sudo rm -rf`, клики по `Delete`/`Pay`/`Send`) автоматически помечаются как `HighRisk` и требуют подтверждения в режиме `dynamic_guard = balanced|strict`.

## Главный принцип
В динамическом режиме **ЗАПРЕЩЕНО** подменять GUI-ввод генерацией `.docx`/`.html`/Python-скриптов или запуском GUI через `run_check`!
Начинай с `os_input(action="observe")`, действуй через `click_target` / `batch`, проверяй результат через `verify_after: true` или `wait_screen_change`.

Если динамический режим ВЫКЛЮЧЕН — честно сообщи: «Динамический режим сейчас выключен. Включи `/dynamic` (появится `· dyn`), и я выполню задачу мышкой и клавиатурой через `os_input`.»"#,
    },
    BuiltinSkill {
        id: "kaic-onlyoffice-live",
        description: "Интерактивное открытие OnlyOffice и живая печать документов/рефератов с клавиатуры через `os_input`.",
        content: r#"# KAIC OnlyOffice Live Typing

## Как правильно писать текст/реферат в OnlyOffice в динамическом режиме
1. **НЕ** генерируй `.docx` или `.html` скриптами Python/pandoc, если пользователь просит открыть OnlyOffice и напечатать документ в динамическом режиме!
2. Используй ОДИН вызов `os_input(action="batch", steps=[...])`:
   - `{"action": "launch_app", "program": "onlyoffice-desktopeditors", "args": ["--new:word"], "wait_title": "ONLYOFFICE"}` — если окно OnlyOffice уже открыто, фокус переключится мгновенно; если нет — запустится откреплённо и дождётся появления окна.
   - `{"action": "sleep", "ms": 2200}` — даёт редактору прогрузить холст листа.
   - `{"action": "move_rel", "dx": 150, "dy": 100}` и `{"action": "click", "button": "left"}` — кликает по листу документа.
   - `{"action": "type_text", "text": "..."}` — реально печатает русский/английский текст с виртуальной клавиатуры (символ за символом через `/dev/uinput`).
3. Для форматирования в OnlyOffice можно использовать `key_combo`:
   - Жирный: `["ctrl", "b"]`
   - По центру: `["ctrl", "e"]`
   - По левому краю: `["ctrl", "l"]`
   - Сохранить: `["ctrl", "s"]`
   - Новый абзац: `\n` внутри `type_text` или `key_combo: ["enter"]`."#,
    },
    BuiltinSkill {
        id: "kaic-linux-artix-niri",
        description: "Работа в среде Artix Linux (runit, без systemd) + Wayland Niri + /dev/uinput.",
        content: r#"# Artix Linux (runit) + Wayland Niri

- Инит-система: **runit** (не `systemd` — `systemctl`/`systemd-run` отсутствуют).
- Композитор: **Wayland (`niri`)**. Управление окнами встроено в `os_input`:
  - `os_input(action="list_windows")` — список всех окон и их `Window ID`;
  - `os_input(action="focus_window", window_id="<ID>")` — мгновенный фокус окна;
  - `os_input(action="launch_app", ...)` — откреплённый запуск через `setsid()` без зависания `run_check`.
- Системный ввод: нативный `/dev/uinput` (`evdev`), работает напрямую в ядре Linux под Wayland и X11 без `xdotool`/`ydotool`."#,
    },
    BuiltinSkill {
        id: "kaic-multiagent-seats",
        description: "Мультиагентные места (`seat-1..4`), клонирование курсоров/клавиатур и делегирование подзадач.",
        content: r#"# KAIC Multi-Agent Seats & Subtasks

- KAIC поддерживает до 4 независимых мест (`seat-1..4`), каждое со своим виртуальным курсором и клавиатурой (`os_input(action="clone_seat", seat_id="seat-2")`).
- Для разбиения кодовой задачи на параллельные зоны ответственности используй `delegate_subtasks` с непересекающимися `owned_paths`.
- После завершения подзадач оркестратор обязан самостоятельно прочитать изменённые файлы через `read_file` и проверить сборку/тесты через `run_check`."#,
    },
    BuiltinSkill {
        id: "kaic-gui-automation",
        description: "Универсальная автоматизация любых GUI-приложений Linux (браузер, редактор, терминал) через `os_input`.",
        content: r#"# KAIC GUI Automation (Linux Desktop)

1. Никогда не запускай GUI-приложения через `run_check` — он ждёт завершения процесса. Всегда используй `os_input(action="launch_app", program="...", wait_title="...")`.
2. Если нужно переключиться на уже открытое окно — вызови `os_input(action="list_windows")` и `os_input(action="focus_window", window_id="...")`.
3. Объединяй переходы, клики, шорткаты и ввод текста в `os_input(action="batch", steps=[...])`, чтобы работать быстро и не тратить лишние шаги модели.
4. Помни: `Esc` мгновенно прерывает любой `batch` и уничтожает виртуальные устройства `/dev/uinput`."#,
    },
    BuiltinSkill {
        id: "kaic-harness-core",
        description: "Архитектура и правила KAIC Harness: честные проверки, работа без ограничений и нулевые галлюцинации.",
        content: r#"# KAIC Harness Core

- KAIC — собственный нативный агентный харнес на Pure Rust (независимый от Codex/Claude CLI как оболочек).
- Всегда опирайся на реальные выводы инструментов (`read_file`, `write_file`, `edit_file`, `apply_patch`, `run_check`, `os_input`).
- Не выдумывай пути, версии и результаты тестов — сначала проверяй на диске.
- При простом вопросе/приветствии отвечай сразу текстом без лишних вызовов инструментов."#,
    },
    BuiltinSkill {
        id: "kaic-autonomous-web",
        description: "Автономный цикл разработки и браузерной проверки веб/WebGL-приложений (PLAN → CODE → BUILD → TEST → OBSERVE → REVIEW → FIX → VERIFY → DELIVER).",
        content: r#"# KAIC Autonomous Web & WebGL Cycle

Работай строго по циклу: **PLAN → CODE → BUILD → TEST → OBSERVE → REVIEW → FIX → VERIFY → DELIVER**.

1. **PLAN**: вызови `update_plan` со списком конкретных этапов.
2. **CODE**: создай проект в отдельной папке внутри workspace через `write_file`/`edit_file`. Чётко разделяй физические приближения и визуальные эффекты.
3. **BUILD / TEST**: запусти сборку и тесты через `run_check`. Если возникла ошибка — НЕ возвращай задачу пользователю: прочитай проблемный файл, исправь причину и повтори сборку.
4. **OBSERVE**: запусти локальный сервер `browser_check(action="serve_start", dir="<dist>")` и выполни `browser_check(action="inspect", url="http://127.0.0.1:<port>/")`. Внимательно проверь консоль, JS-ошибки, WebGL, FPS, drag/wheel/слайдеры, resize и пиксели/скриншот (если модель с vision).
5. **FIX**: при любом дефекте (ошибка консоли, чёрный кадр, сломанный resize, слабое управление, артефакты) — исправь код, пересобери и повторно выполни `browser_check(action="inspect", ...)`.
6. **REVIEW**: организуй независимую проверку вторым агентом через `delegate_subtasks` с `role: "reviewer"`, `policy: "read_only"`. При замечаниях исправь и перепроверь.
7. **VERIFY**: убедись, что сборка, браузерная проверка и ревью пройдены **после последних правок**.
8. **DELIVER**: открой готовую симуляцию пользователю `browser_check(action="open_in_browser", url="...")` и НЕ останавливай сервер (чтобы пользователь мог сразу взаимодействовать). В итоговом ответе укажи URL, путь проекта, фактические измерения FPS/консоли/пикселей/resize и ограничения."#,
    },
    BuiltinSkill {
        id: "kaic-code-engineering",
        description: "Инженерный цикл разработки на C, Rust, Python и Shell внутри KAIC Harness.",
        content: r#"# KAIC Code Engineering

- Для C: создавай `main.c` + `Makefile` (с `-std=c11 -Wall -Wextra -Wpedantic`), собирай и запускай через `run_check("make", ["-C", "<dir>", "run"])`.
- Для Rust: проверяй `cargo test --locked` и `rustfmt --check`.
- Для Python: проверяй синтаксис через `python3 -m py_compile <file>` и запуск скрипта через `run_check`.
- Для точечных правок предпочитай `edit_file` или `apply_patch` вместо полной перезаписи большого файла."#,
    },
];

pub fn find_builtin_skill(id: &str) -> Option<&'static BuiltinSkill> {
    let needle = id.trim();
    BUILTIN_SKILLS.iter().find(|s| s.id == needle)
}

/// Краткий каталог встроенных скиллов и статус динамического режима для системного промпта агента.
pub fn render_agent_capabilities_prompt(dynamic_interaction_enabled: bool) -> String {
    let mut out = String::from(
        "\n\n=== ВСТРОЕННЫЕ ВОЗМОЖНОСТИ И СКИЛЛЫ KAIC HARNESS ===\n\
Доступные встроенные скиллы (читаются через `read_skill` по id):\n",
    );
    for s in BUILTIN_SKILLS {
        out.push_str(&format!("- `{}` — {}\n", s.id, s.description));
    }
    if dynamic_interaction_enabled {
        out.push_str(
            "\nСТАТУС ДИНАМИЧЕСКОГО РЕЖИМА KAIC 2.0: ВКЛЮЧЁН (`os_input`: `observe` + AT-SPI2 [1]..[N] + `click_target`/`click_at`/`drag_drop`/`paste_text`/`wait_screen_change`/`verify_after`/`dry_run` через `/dev/uinput` + `grim`).\n\
1. ВСЕ GUI-действия выполняй ТОЛЬКО через `os_input` (не подменяй скриптами или `run_check`).\n\
2. Начинай с `os_input(action=\"observe\")`, кликай через `click_target(target_id)` или `click_at(x, y)`, проверяй результат через `verify_after: true`.\n",
        );
    } else {
        out.push_str(
            "\nСТАТУС ДИНАМИЧЕСКОГО РЕЖИМА KAIC: ВЫКЛЮЧЕН (`os_input` отключён). При запросе на GUI-управление предложи включить `/dynamic`.\n",
        );
    }
    out
}

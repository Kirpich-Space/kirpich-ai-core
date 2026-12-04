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
        description: "Динамический режим KAIC: реальное управление мышкой и клавиатурой Linux/Artix через /dev/uinput (`os_input`).",
        content: r#"# KAIC Dynamic Mode (Реальное управление мышкой и клавиатурой)

Ты работаешь внутри нативного агентного харнеса KAIC (Pure Rust) на Linux (Artix Linux / runit / Wayland Niri / X11).

## Главный принцип динамического режима
Смысл динамического режима — **РЕАЛЬНОЕ интерактивное управление мышью и клавиатурой через `/dev/uinput`**, как живой пользователь:
- Используй инструмент `os_input` (он подключён, когда динамический режим включён и в рамке виден индикатор `· dyn`).
- **ЗАПРЕЩЕНО** подменять реальный ввод программной генерацией `.docx`/`.html`/Python-скриптов или запуском GUI через `run_check`!
- `type_text` реально нажимает физические сканкоды клавиатуры (`/dev/uinput`, ЙЦУКЕН и QWERTY) с автоматическим переключением раскладки в Niri (`niri msg action switch-layout`).
- `move_rel` и `click` реально двигают курсор мыши и кликают кнопками (`left`/`right`/`middle`).
- `clone_seat` создаёт независимый клон курсора и клавиатуры ядра (`KAIC Seat [seat-1..4]`).

## Рекомендуемый быстрый паттерн (`action="batch"`)
Объединяй последовательность действий в один вызов `os_input(action="batch", steps=[...])`:
```json
{
  "action": "batch",
  "steps": [
    {"action": "clone_seat", "seat_id": "seat-1"},
    {"action": "launch_app", "program": "onlyoffice-desktopeditors", "args": ["--new:word"], "wait_title": "ONLYOFFICE"},
    {"action": "sleep", "ms": 2200},
    {"action": "move_rel", "dx": 160, "dy": 110},
    {"action": "click", "button": "left"},
    {"action": "type_text", "text": "Заголовок\n\nОсновной текст документа..."}
  ]
}
```
Если динамический режим сейчас ВЫКЛЮЧЕН (`os_input` отсутствует в списке инструментов), а пользователь просит выполнить задачу в динамическом режиме — честно сообщи: «Динамический режим сейчас выключен. Включи `/dynamic` (в рамке Запрос появится `· dyn`), и я выполню задачу мышкой и клавиатурой через `os_input`.»"#,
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
            "\nСТАТУС ДИНАМИЧЕСКОГО РЕЖИМА KAIC: ВКЛЮЧЁН (`os_input` АКТИВЕН — зрение `screenshot` + точная мышь `move_to`/`click_at` + живая клавиатура `type_text` через `/dev/uinput` и `grim` на Artix/Linux Wayland/X11).\n\
ОБЯЗАТЕЛЬНЫЕ ПРАВИЛА ДИНАМИЧЕСКОГО РЕЖИМА:\n\
1. В динамическом режиме ВСЕ действия с GUI-приложениями, окнами и документами делай ТОЛЬКО через `os_input` (зрение + мышь + клавиатура), КАТЕГОРИЧЕСКИ ЗАПРЕЩЕНО делать программные обходы через `.docx`/`.html`/Python-скрипты или запускать GUI через `run_check`!\n\
2. Сначала СМОТРИ НА ЭКРАН через `os_input(action=\"screenshot\")` (скриншот экрана автоматически прикрепляется к твоему следующему шагу, ты видишь окна, кнопки, поля и их точные пиксельные координаты `(x, y)`).\n\
3. Наводи курсор и кликай точно по увиденным координатам через `move_to(x, y)` / `click_at(x, y, button=\"left\")`, а текст печатай живой клавиатурой через `type_text` (сканкоды ЙЦУКЕН/QWERTY с автопереключением раскладки).\n\
4. Для OnlyOffice: сначала `os_input(action=\"batch\", steps=[{\"action\": \"launch_app\", \"program\": \"onlyoffice-desktopeditors\", \"args\": [\"--new:word\"], \"wait_title\": \"ONLYOFFICE\"}, {\"action\": \"sleep\", \"ms\": 2000}, {\"action\": \"screenshot\"}])` — увидишь лист документа, затем `os_input(action=\"batch\", steps=[{\"action\": \"click_at\", \"x\": ..., \"y\": ...}, {\"action\": \"type_text\", \"text\": \"...\"}, {\"action\": \"screenshot\"}])`!\n",
        );
    } else {
        out.push_str(
            "\nСТАТУС ДИНАМИЧЕСКОГО РЕЖИМА KAIC: ВЫКЛЮЧЕН (`os_input` сейчас отключён).\n\
ВАЖНО: Ты ЗНАЕШЬ, что в KAIC есть встроенный Динамический режим (реальное управление мышью и клавиатурой через `/dev/uinput` и инструмент `os_input`). Если пользователь просит выполнить задачу именно в динамическом режиме (мышкой/клавиатурой в OnlyOffice или другом GUI), НЕ подменяй это генерацией `.docx`/`.html`/bash-скриптов — сразу коротко ответь пользователю: «Динамический режим сейчас выключен — включи `/dynamic` (справа в рамке Запрос появится `· dyn`), и я выполню задачу мышкой и клавиатурой через `os_input`.»\n",
        );
    }
    out
}

# Подписки KAIC

Откройте `kaic subscriptions` в терминале или введите `/subscriptions` в TUI. Перед подключением Go проверьте в [OpenCode Console](https://opencode.ai/console) раздел Go subscription. Если **Use balance** включён или вы не уверены в его состоянии, выберите режим просмотра. KAIC не меняет эту настройку и не покупает кредиты.

| Идентификатор | Как выполняется задача | Где проверяется доступ |
|---|---|---|
| `go`, `opencode-go` | Прямой OpenAI-совместимый HTTP API Go | [Go usage](https://opencode.ai/docs/console/go/) и [каталог моделей](https://opencode.ai/docs/console/api/models/) с персональным ключом |
| `codex` | Делегирование установленному Codex CLI | [Codex App Server](https://developers.openai.com/codex/app-server/) через stdio. Проверяются account/read, account/rateLimits/read и model/list |
| `agy` | Делегирование установленному Antigravity CLI | [Google OAuth](https://antigravity.google/docs/install/?tab=cli), agy models и [agy usage](https://antigravity.google/docs/cli/commands/usage/) |

## Подключение и проверка

```bash
kaic subscriptions connect go
kaic subscriptions connect codex
kaic subscriptions connect agy
kaic subscriptions status
kaic subscriptions models go
kaic subscriptions usage codex
kaic subscriptions disconnect agy
```

В TUI замените `kaic subscriptions` на `/subscriptions`. Вводите ключ Go только после появления скрытого поля. Для автоматизации можно подать одну строку через stdin с флагом `--key-stdin`. Никогда не передавайте ключ аргументом. В TUI и при чтении stdin только явный флаг `--balance-off` подтверждает проверку выключенного Use balance. Интерактивный CLI также предлагает ответить на этот вопрос после ввода ключа. API usage не раскрывает настройку. При её изменении отключите Go в KAIC и подключите заново без подтверждения.

При первом входе в Codex или agy пройдите авторизацию лично в терминале через `kaic subscriptions connect` с именем провайдера. OAuth и обновлением сессии управляет официальный CLI. KAIC не переносит его токены в свой OAuth-клиент. Локальное отключение убирает ключ Go или запрещает делегирование выбранному CLI в KAIC, сохраняя вход в других приложениях. Файлы `subscription-*.json` хранятся в каталоге данных KAIC с правами 0600. Ключ Go в этом файле не шифруется. Защищайте каталог и резервные копии.

## Запуск

```bash
kaic subscriptions run --allow-external codex/gpt-6-luna "Каков результат 17_u32 + 25?"
kaic subscriptions run --allow-external go,codex,agy "Объясни, что делает cargo check"
kaic run --provider go --model <MODEL_ID> --allow-external "Проверь README"
```

В последней команде замените `<MODEL_ID>` идентификатором из персонального каталога Go. Для TUI с разрешённым `/consent on` используйте `/subscriptions run go,codex,agy текст задачи`. Для обычного агентного хода с инструментами есть `/provider` и Ctrl+P. Изолированная команда `subscriptions run` передаёт только текст задания. CLI-агенты работают в пустом временном каталоге в режиме чтения. У Go в этом режиме один запрос без инструментов. Обычный агент KAIC сохраняет собственную политику инструментов.

## Динамический выбор и расходы

Список через запятую разрешает только перечисленные подключения для данной задачи. Отдельная запись `id/model` закрепляет модель. Этот режим не включает управление мышью или клавиатурой. KAIC использует оценку сложности существующего маршрутизатора и минимальный остаток по окнам лимитов. Названия семейств дают эвристическую поправку к рангу в пользу быстрых или более мощных моделей. Неизвестная квота или отсутствие выбранной модели исключают кандидата. Сброс по часам сам по себе не восстанавливает доступ.

- У Go три общих окна. Израсходованный лимит исключает все модели подписки. Для генерации используется только `https://opencode.ai/inference/go/openai/v1/chat/completions`. Персональный ключ не направляется в Zen. Без ключа `models go` показывает публичный каталог.
- Для Codex требуется подтверждённая личная подписочная квота ChatGPT без доступного платного баланса. Авторизация OpenAI API key не подходит.
- Для agy используются только модели Gemini с подтверждёнными недельной и пятичасовой квотами. На процесс передаётся `useG1Credits=false`. [Google может не сообщать название тарифа](https://antigravity.google/docs/plans/?tab=cli). KAIC не переключается на Gemini API или Vertex.
- После HTTP 429 от Go до начала потока допустим следующий разрешённый кандидат. После старта CLI, частичного ответа, вызова инструмента, отмены или неоднозначного сбоя задача автоматически не повторяется. Esc отменяет запрос TUI, Ctrl+C отменяет команду run.

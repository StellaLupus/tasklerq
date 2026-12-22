# Design

## Context

Мотивация и границы объёма — в `proposal.md`. В живой инсталляции Home Assistant
(`2026.11.3`, минимум компонента `2026.10.0`) настроены два конвейера Assist:
основной («Русский ассистент», `prefer_local_intents: true`) и агентный («Админ»,
`prefer_local_intents: false`). Сущности `todo.zadachi`, `todo.pokupki` и
встроенный `todo.shopping_list` открыты для `conversation`.

В HA `2026.10+`:
- `homeassistant.helpers.llm` использует схемы `probatio`, требует у каждого
  `llm.Tool` поле `integration = DOMAIN` и возврат `llm.ToolResult`;
- `MergedAPI` (`assist` + `tasklerq`) автоматически оборачивает инструменты в
  `NamespacedTool` с префиксом `tasklerq__`;
- `ChatLog` (`homeassistant/components/conversation/chat_log.py:468,558`)
  запускает все `tool_calls` одного ответа модели **параллельно** через
  `hass.async_create_task`.

## Goals / Non-Goals

**Goals:**
- Дать LLM-агенту Home Assistant нативный API `Tasklerq` без ручных YAML-скриптов
  и без потери разбора дат, списков и повторений на стороне Tasklerq, сохранив
  работу базового голосового сценария без агента.
- Гарантировать идемпотентность (без `422 Mismatch` и без лишнего расхода
  rate-limit) при параллельном и последовательном повторе вызова инструмента
  внутри одного хода `conversation.process`.
- Сделать деградацию внешнего capture прозрачной на слух и в ответе агента за
  счёт указания целевого списка в `speech`.
- Проверить тракт интеграции повторяемыми текстовыми запросами
  `conversation.process` без участия микрофона и STT.

**Non-Goals:**
- Проброс `llm_context.device_id` или `llm_context.context.user_id` в HTTP API
  Tasklerq (отдельный эпик идентификаций и алиасов).
- Программное отключение экспонирования `todo.shopping_list` из кода компонента
  `tasklerq-ha` (это настройка HA пользователя, фиксируется документацией).

## Decisions

### 1. Нативный `llm.API` в `tasklerq-ha`

**Решение:** в `custom_components/tasklerq/llm.py` реализуется наследник
`llm.API` (`id = "tasklerq"`, `name = "Tasklerq"`). Регистрация выполняется в
`async_setup_entry` один раз на `HomeAssistant` (колбэк отмены хранится в
`hass.data` по `HassKey`), а снятие — в `async_unload_entry`, когда не осталось
других загруженных записей `tasklerq`. Импорт `llm.py`, как и `services.py`,
выполняется после проверки `MIN_HOME_ASSISTANT_VERSION`.

Инструменты:
- `TasklerqAddTool` (`name = "tasklerq_add"`, `integration = "tasklerq"`,
  `annotations = ToolAnnotations(read_only=False, destructive=False,
  idempotent=True, open_world=False)`): схема `probatio.Schema({probatio.Required(
  "text", description=...): cv.string})` и `custom_serializer =
  llm.selector_serializer` на `APIInstance`. Принимает только `text` (после
  `strip()` непустая строка; пустая даёт `HomeAssistantError`). HTTP-клиент
  `api.py` для `source="ha_voice"` уже использует `VOICE_REQUEST_TIMEOUT = 10s`
  (выше серверного бюджета `CAPTURE_VOICE_TIMEOUT_MS = 8000` мс, чтобы клиент
  дождался серверного fallback-ответа, а не оборвал сокет раньше).
- `TasklerqUndoTool` (`name = "tasklerq_undo"`, `integration = "tasklerq"`,
  `annotations = ToolAnnotations(read_only=False, destructive=True,
  idempotent=False, open_world=False)`): пустая схема `probatio.Schema({})`.
  Серверное поле `result.removed` возвращается в `ToolResult` под ключом `count`
  (`{"count": result.removed, "speech": result.speech, "capture_id":
  result.capture_id}`), идентично сервису `tasklerq.undo_last_capture` в
  `services.py:415`; при `removed == 0` возвращается обычный `ToolResult` с
  `count = 0` и `speech`, а не ошибка.

Оба инструмента используют общий с `services.py` выбор единственного
загруженного подключения и маппинг `TasklerqApiError` → `HomeAssistantError`
(`401` запускает `reauth`, `422`/`429`/`503`/таймаут/сеть и наличие нескольких
подключений возвращают понятный русский `HomeAssistantError`), а после успеха
вызывают `await coordinator.async_refresh()`.

### 2. Согласованный `Idempotency-Key`, singleflight и повтор `409`

**Решение:**
1. **Точное совпадение с серверным `request_hash`:** сервер (`capture/mod.rs:295,
   353`) нормализует вход только как `request.text.trim()` (с сохранением
   регистра и внутренних пробелов). Поэтому `TasklerqAddTool` берёт
   `cleaned = text.strip()` и передаёт **эту же строку** и в тело `POST
   /api/v1/capture`, и в расчёт ключа:
   ```python
   if llm_context.context and llm_context.context.id:
       digest = hashlib.sha256(f"{llm_context.context.id}\0{cleaned}".encode()).hexdigest()[:32]
       idempotency_key = f"ha-llm:{digest}"
   else:
       idempotency_key = str(uuid.uuid4())
   ```
   Одинаковый ключ гарантирует одинаковое тело запроса, поэтому `422 Mismatch`
   внутри одного `context.id` невозможен, а регистр имён собственных в тексте не
   искажается.
2. **Singleflight внутри `APIInstance`:** `ChatLog` создаёт `APIInstance` на ход
   диалога и запускает `tool_calls` параллельно (`async_create_task`). Экземпляр
   хранит словарь выполняющихся задач `in_flight: dict[str, asyncio.Task]` по
   `idempotency_key`: параллельный дубль ожидает уже запущенную корутину через
   `asyncio.shield(task)` (чтобы отмена одного ожидающего вызова не отменяла
   общий HTTP-запрос), а очистка `in_flight.pop(key, None)` выполняется в
   `finally` внутри самой задачи-лидера. На сервер уходит ровно один запрос,
   расходуется один слот лимита `10/мин` (`capture/mod.rs:311`), оба вызова
   получают копию одного `ToolResult` без паузы поллинга и без
   `ToolResult(error=True)` (который провоцировал бы модель на повтор с
   переформулировкой текста и новым ключом).
3. **Ограниченный повтор на внешний `409 InProgress`:** если `POST /api/v1/capture`
   всё же вернул `TasklerqConflictError` (`409`, например после сетевого обрыва
   первой попытки), инструмент повторяет вызов до 2 раз с паузой из
   `Retry-After` (ограниченной `1..=2` с и общим остатком бюджета 8 с,
   отсчитываемым от старта `async_call`, включая время первого HTTP-запроса);
   если резерв не освободился — поднимает русскую `HomeAssistantError`.

### 3. Переиспользование `source = "ha_voice"`

**Решение:** `tasklerq_add` передаёт `source="ha_voice"`. Это включает
8-секундный голосовой бюджет разбора на сервере, `ActorType::Voice` и единое
10-минутное окно отмены как через `tasklerq_undo`, так и через голосовую фразу
«отмени последнее добавление».

### 4. Формулировка `api_prompt` и сосуществование с `Assist`

**Решение:** `APIInstance.api_prompt` формулируется без жёсткой привязки к
префиксу `MergedAPI` (`tasklerq__`):
- просьбы добавить, записать, запланировать или напомнить о задаче, деле,
  покупке или событии отправлять в `tasklerq_add`, передавая исходную фразу
  дословно, без пересчёта относительных дат в календарные числа;
- не использовать инструменты добавления в списки `todo` (`todo.*` и
  `calendar.tasklerq` — только для чтения и отметки выполнения);
- для отмены только что добавленного вызывать `tasklerq_undo`;
- в ответе пользователю опираться на поле `speech`.

### 5. Название целевого списка в `speech` при fallback (сервер)

**Решение:** в `src/http/api/capture/mod.rs` `fallback_response` вызывается дважды
(в `responder` для кеша идемпотентности и при финальном возврате ответа). Имя
фактического списка назначения `list_name: Option<String>` вычисляется из
`input.context.lists` по `list_id` созданного элемента: при наличии элемента и
имени списка `fallback_response` строит `Записал как есть в «{list_name}»:
{item.title}` с усечением через `fit_speech` (200 символов), а при пустом списке
элементов или отсутствующем имени списка — `Записал как есть.`. Для запроса с
`list_id` списка событий («Календарь») без `hint` позиция уходит в список задач
по умолчанию («Задачи»), а при `hint = shopping` — в список покупок по умолчанию
(`capture/mod.rs:803-808`), и `speech` явно называет фактический список.

## Risks / Trade-offs

- **[Двойная задержка LLM: агент HA + слот разбора Tasklerq]** → На конвейере с
  `prefer_local_intents: true` шаблонные фразы обходят агента; при проходе через
  агента серверный разбор ограничен 8 с, клиентский таймаут — 10 с.
- **[Открытый встроенный `todo.shopping_list` перехватывает покупки]** →
  Фиксируется шагом настройки и troubleshooting в `docs/home-assistant.md` и в
  шаге Assist в `docs/deployment.md`.
- **[`openspec sync` до живого smoke]** → Синхронизация дельта-спек перед тегом
  `tasklerq-ha` `0.3.0` гарантирует актуальный `docs/upstream/spec.md` в релизе;
  если живой smoke `3.3` выявит правки контракта или `api_prompt`, потребуется
  повторная синхронизация и патч-релиз `0.3.1`.
- **[Внешний репозиторий `StellaLupus/tasklerq-ha`]** → Перед реализацией шагов
  раздела 2 нужно сверить API HA `2026.10+` (`llm.API`, `probatio`, `ToolResult`)
  и фактические сигнатуры `services.py`/`api.py`/`__init__.py` в локальном клоне
  `tasklerq-ha`.

## Migration Plan

1. Выкатить обновлённый сервер Tasklerq (совместим с `tasklerq-ha` `0.2.0`).
2. Синхронизировать дельту спеки, обновить `docs/upstream/` в `tasklerq-ha`,
   выпустить `tasklerq-ha` `0.3.0`, обновить через HACS и перезапустить HA.
3. В HA снять экспонирование `todo.shopping_list` для Assist и включить API
   `Tasklerq` у агентов диалога.
4. Выполнить текстовый smoke через `conversation.process` с откатом через `undo`
   и записать отчёт в новый подраздел `docs/home-assistant.md` §10.2.
5. Откат: снять галочку API `Tasklerq` у агента или откатить `tasklerq-ha` на
   `0.2.0`.

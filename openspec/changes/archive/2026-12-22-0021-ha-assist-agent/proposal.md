# Proposal

## Why

В Home Assistant Assist инсталляции работают LLM-агенты диалога (основной pipeline с `prefer_local_intents: true` и агентный pipeline без локальных интентов), но компонент `tasklerq-ha` не предоставляет им инструментов `llm.API`. В результате свободные фразы, не совпавшие с шаблонами `custom_sentences`, либо уходят во встроенный `HassListAddItem` открытых списков `todo.*` (теряя сроки, повторения и исполнителей, а при открытом `todo.shopping_list` — попадая мимо Tasklerq), либо требуют ручных YAML-скриптов без идемпотентности внутри хода диалога; кроме того, при деградации LLM ответ `speech` («Записал как есть: …») не называет целевой список (в том числе при перенаправлении из списка событий в «Задачи»), а отчёт проверки Assist после перехода на слоты LLM (`docs/home-assistant.md` §10.2) ещё не создан.

## What Changes

**Компонент `tasklerq-ha` (релиз `0.3.0`)**
- Регистрация `homeassistant.helpers.llm.API` с `id = "tasklerq"` и именем `Tasklerq` на время жизни загруженных записей интеграции (`async_setup_entry` / `async_unload_entry`).
- Два инструмента записи (чтение остаётся за открытыми сущностями `todo.*` и `calendar.tasklerq`):
  - `tasklerq_add(text)` — передаёт `cleaned = text.strip()` в `POST /api/v1/capture` с `source="ha_voice"`, `mode="auto"`, обновляет координатор и возвращает `ToolResult` с полями ответа capture (`status`, `speech`, `items`, `draft_id`, `capture_id`, `fallback`). `Idempotency-Key` строится из `(llm_context.context.id, text.strip())` в полном соответствии с серверным `request_hash` (или `uuid4()`, если контекст отсутствует). Параллельные дубли вызова в рамках одного `APIInstance` объединяются в памяти (singleflight: один HTTP-запрос и один слот лимита), а внешний `409 Conflict` (`InProgress`) повторяется до двух раз по `Retry-After` в пределах голосового бюджета.
  - `tasklerq_undo()` — вызывает `POST /api/v1/captures/undo-last`, обновляет координатор и возвращает `ToolResult` с `count` (из серверного `removed`), `speech` и `capture_id` (включая `count = 0` без ошибки, когда отменять нечего).
- Системная инструкция `api_prompt` для агента: передавать фразу пользователя дословно без переформулирования и самостоятельного расчёта дат, использовать инструменты Tasklerq вместо добавления в `todo`-списки и опираться на `speech` при ответе пользователю.

**Сервер Tasklerq**
- В `POST /api/v1/capture` при создании fallback-позиции (`fallback=true`) поле `speech` называет фактический список назначения: `Записал как есть в «<список>»: <название>` (с усечением до лимита длины `speech`), чтобы пользователь и голосовой ассистент слышали, куда попала запись (включая перенаправление из списка событий в список задач по умолчанию).

**Документация, спецификации и приёмка через `conversation.process`**
- Обновление `docs/home-assistant.md` (единый pipeline Assist с `prefer_local_intents: true` и опциональным LLM API `Tasklerq` вместо устаревшей рекомендации отдельного pipeline, отключение экспонирования встроенного `todo.shopping_list`, создание раздела §10.2), шага настройки Assist в `docs/deployment.md` и примеров fallback `speech` в `docs/llm-capture.md`.
- Повторяемая проверка интеграции текстовыми вызовами `conversation.process` (без проверки STT/голоса) на обоих конвейерах Assist (с приоритетом локальных интентов и чисто агентном) с откатом тестовых записей через `undo`.

## Non-goals

- Инструменты чтения задач и повестки в `llm.API` (`open_items`, `agenda`): чтение остаётся через стандартные сущности `todo.*` и `calendar.tasklerq`, а персональная выборка отложена до идентификации говорящего.
- Определение говорящего (`device_id` / `context.user_id` → участник household) и разбор семейных алиасов («мне», «жене», «маме») — отдельный будущий change.
- Создание и подтверждение черновиков (`mode=draft`) через LLM-агента Assist.
- Новое значение `capture_source` / `item_source` или отдельная метка агента в метриках сервера: используется существующий `ha_voice`.
- Проверка распознавания речи (STT) и синтеза речи (TTS) с физических сателлитов.

## Capabilities

### New Capabilities

<!-- Новых capability не вводится. -->

### Modified Capabilities

- `home-assistant-bridge`: добавляется требование `Инструменты LLM-агента Assist` (`llm.API` `Tasklerq`, `tasklerq_add` и `tasklerq_undo`, согласованный ключ идемпотентности, singleflight и повтор `409`, маппинг `removed → count`, ошибки и `api_prompt`); в `Голосовой сценарий Assist` обновляются префикс fallback `speech` и сценарий работы с LLM-агентом при сохранении базового режима без агента и без `llm_hass_api`.
- `llm-capture`: в требовании `Деградация внешнего capture` уточняется формат `speech` с указанием списка назначения (`Записал как есть в «<список>»: …`), включая случай явного `list_id` списка событий.

## Impact

- Репозиторий `tasklerq` (сервер, спеки, документация):
  - `src/http/api/capture/mod.rs`, `tests/integration/capture_fallback.rs`;
  - `docs/home-assistant.md`, `docs/llm-capture.md`, `docs/ha-api.md`, `docs/deployment.md`.
- Внешний репозиторий `StellaLupus/tasklerq-ha` (релиз `0.3.0`, минимум HA `2026.10.0` не меняется):
  - `custom_components/tasklerq/llm.py`, `custom_components/tasklerq/__init__.py`, `custom_components/tasklerq/services.py`, `custom_components/tasklerq/api.py` (прокидка `Retry-After` на `409` при необходимости), `custom_components/tasklerq/manifest.json`;
  - `tests/test_llm.py`, обновление копий документации и синхронизированной спеки в `docs/upstream/`.
- Схема БД и HTTP-схема полей запросов/ответов не меняются; порядок выкладки — сначала сервер Tasklerq, затем обновление `tasklerq-ha` до `0.3.0` в HACS и включение API `Tasklerq` в настройках агента диалога.

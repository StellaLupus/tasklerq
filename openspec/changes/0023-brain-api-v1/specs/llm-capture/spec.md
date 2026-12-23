# Spec Delta — llm-capture

## ADDED Requirements

### Requirement: Фильтр автора и тело undo-last

`POST /api/v1/captures/undo-last` MAY принимать опциональное JSON-тело с
`author_user_id` (лимит тела 16 КБ): при его указании MUST проверяться активный
участник household (иначе `422`) и отменяться последний голосовой capture этого
автора; при пустом теле (с `Content-Type` или без него) MUST отменяться
последний голосовой capture household. Непустое тело без `application/json`
(`415`) или с невалидным JSON (`422`) MUST отклоняться в JSON-конверте.

#### Scenario: Отмена последнего голосового capture конкретного автора

- **WHEN** участник A добавил задачу голосом с `author_user_id=A`, затем
  участник B добавил задачу с `author_user_id=B`, и `services/brain` вызывает
  `POST /api/v1/captures/undo-last` с `{"author_user_id": A}`
- **THEN** мягко удаляется capture участника A с `item_events.actor_user_id = A`,
  а capture участника B остаётся нетронутым
- **AND** повторный вызов без тела отменяет capture участника B

#### Scenario: Невалидный author_user_id в undo-last

- **WHEN** клиент вызывает `POST /api/v1/captures/undo-last` с `author_user_id`
  чужого или удалённого участника
- **THEN** система возвращает `422` в JSON-конверте и не отменяет ни одного
  capture

#### Scenario: Непустое тело undo-last без Content-Type или с битым JSON

- **WHEN** клиент отправляет `POST /api/v1/captures/undo-last` с телом
  `{"author_user_id": "<id>"}` без заголовка `Content-Type: application/json`
  либо с неизвестным полем / невалидным JSON
- **THEN** система возвращает `415` (при отсутствии `application/json`) или `422`
  (при невалидном JSON) в JSON-конверте `{"error": ...}`
- **AND** не отменяет чужой capture молча

#### Scenario: Пустое тело undo-last с Content-Type application/json

- **WHEN** клиент отправляет `POST /api/v1/captures/undo-last` с пустым телом и
  заголовком `Content-Type: application/json` (или без заголовка)
- **THEN** система трактует запрос как вызов без фильтра и отменяет последний
  голосовой capture household

## MODIFIED Requirements

### Requirement: Внешний приём текста без Telegram

Система SHALL принимать текст через `POST /api/v1/capture` с Bearer-токеном
(`capture:write`). Запрос MUST содержать `text`, `source` (`ha_voice`,
`ha_automation`, `api`, `shortcut`) и `mode` (`auto`/`draft`); `hint`
(`tasks`/`shopping`/`checklist`), `list_id` и `author_user_id` MAY быть указаны.
При `author_user_id` система MUST проверить активного участника household
(иначе `422`) и передать его в разбор. Telegram-пользователь, чат и бот MUST
NOT требоваться.

#### Scenario: Голосовая команда

- **WHEN** Home Assistant передаёт «завтра купить молоко и хлеб» с
  `source=ha_voice` и `mode=auto`
- **THEN** система принимает текст без Telegram-пользователя и запускает разбор
- **AND** возвращает `capture_id` и статус

#### Scenario: Голосовая команда с указанием автора

- **WHEN** `services/brain` передаёт «добавь мне задачу оплатить свет завтра» с
  `source=ha_voice`, `mode=auto` и `author_user_id` активного участника
- **THEN** система передаёт автора в контекст разбора `capture-v4`, резолвит
  «мне» на этого участника и записывает `created_by_user_id` и
  `capture_drafts.user_id` равными `author_user_id`
- **AND** сохраняет `actor_type=voice` и не отправляет участнику уведомление о
  самоназначении

#### Scenario: Невалидный или чужой автор

- **WHEN** клиент передаёт `author_user_id`, не принадлежащий активному
  участнику текущего household (удалённый, несуществующий или из другого
  household)
- **THEN** система возвращает `422`, не вызывает LLM и освобождает резерв
  `Idempotency-Key`

#### Scenario: Бот недоступен

- **WHEN** Telegram webhook и воркер остановлены, а HA вызывает capture
- **THEN** система принимает запрос и создаёт элементы
- **AND** не пытается отправить сообщение в Telegram

#### Scenario: Запрос без токена

- **WHEN** клиент вызывает `POST /api/v1/capture` без Bearer-токена
- **THEN** система возвращает `401`
- **AND** не вызывает LLM

### Requirement: Ответ внешнего capture

Ответ MUST содержать `capture_id`, `status`, `fallback`, `speech`, `items`,
`draft_id`, `expires_at` и `clarifications`; `speech` MUST быть обычным текстом
на русском не длиннее 200 символов. Каждый элемент `items` MUST включать
`assignee_user_id` (`null`, если не задан), а replay прежних записей без него
MUST отдавать `null`. При назначении другому участнику уведомление MAY
отправляться по настройке.

#### Scenario: Краткий голосовой ответ

- **WHEN** создано пять элементов
- **THEN** `speech` содержит общее количество, а не полный перечень
- **AND** длина `speech` не превышает 200 символов

#### Scenario: Исполнитель в ответе capture

- **WHEN** внешний capture в режиме `auto` или `draft` возвращает задачу с
  назначенным исполнителем (включая элемент черновика с ошибкой другого поля)
- **THEN** соответствующий элемент `items` в ответе содержит
  `assignee_user_id` этого участника

#### Scenario: Replay сохранённого ответа прежнего формата

- **WHEN** клиент повторяет запрос с `Idempotency-Key`, для которого в
  `capture_requests.response` сохранён ответ без поля `assignee_user_id`
- **THEN** система возвращает сохранённый ответ с `assignee_user_id = null` без
  ошибки десериализации

### Requirement: Конфликт ключа и ключ на стороне Home Assistant

Тот же `Idempotency-Key` с другим телом запроса (включая другой
`author_user_id`) MUST отклоняться с `422`. Без `author_user_id` хеш запроса
MUST совпадать с клиентами без этого поля. Проверка `author_user_id` MUST идти
после резерва ключа, сохраняя replay после удаления участника. HA-компонент
MUST генерировать ключ на каждый вызов сервиса и переиспользовать его при
сетевом retry.

#### Scenario: Тот же ключ, другой текст

- **WHEN** запрос приходит с уже использованным ключом, но с другим `text`
- **THEN** система возвращает `422`
- **AND** не создаёт элементов

#### Scenario: Тот же ключ, другой автор

- **WHEN** запрос приходит с уже использованным ключом и тем же текстом, но с
  другим `author_user_id` (или с `author_user_id` там, где его не было)
- **THEN** система возвращает `422`
- **AND** не создаёт элементов

#### Scenario: Replay после удаления участника

- **WHEN** запрос с `Idempotency-Key` и `author_user_id` успешно завершён,
  участника позже удаляют, и клиент повторяет тот же запрос с тем же ключом
- **THEN** система возвращает сохранённый ответ первого применения, а не `422`

### Requirement: Режим draft для внешнего capture

Система SHALL в `draft` сохранять черновик с TTL 15 минут и возвращать
`draft_id` (= `capture_id`), элементы и `expires_at`, не создавая элементы.
Подтверждение MUST идти через `POST /api/v1/captures/{id}/confirm`, отмена —
через `POST /api/v1/captures/{id}/cancel`. `confirm` MUST наследовать активного
`draft.user_id` в `actor.user_id` (если участник удалён — `None`).
Подтверждение MUST быть идемпотентным; просроченный черновик MUST отклоняться.

#### Scenario: Черновик не создаёт элементы

- **WHEN** клиент вызывает capture с `mode=draft`
- **THEN** система возвращает `status=draft` и `draft_id`
- **AND** элементы не создаются

#### Scenario: Подтверждение черновика

- **WHEN** клиент подтверждает валидный черновик
- **THEN** система создаёт элементы в одной транзакции
- **AND** возвращает `status=applied`

#### Scenario: Подтверждение черновика с автором

- **WHEN** клиент подтверждает валидный черновик, созданный с `author_user_id`
  активного участника
- **THEN** система создаёт элементы в одной транзакции с
  `created_by_user_id = author_user_id`
- **AND** возвращает `status=applied`

#### Scenario: Подтверждение после удаления автора

- **WHEN** автор черновика удалён между созданием черновика и вызовом `confirm`
- **THEN** система не отклоняет подтверждение, а применяет черновик с
  `actor.user_id = None`

#### Scenario: Истёкший черновик

- **WHEN** клиент подтверждает черновик старше 15 минут
- **THEN** система возвращает `410`
- **AND** не создаёт элементы

### Requirement: Отмена внешнего capture

Система SHALL связывать созданные элементы с `capture_id` и позволять отменить
capture за 10 минут через `POST /api/v1/captures/{id}/undo`,
`POST /api/v1/captures/undo-last` или HA-сервис `tasklerq.undo_last_capture`.
Отмена MUST мягко удалять все элементы capture, если они не изменены (иначе
`409`), и наследовать активного `draft.user_id` в `actor.user_id` (удалённый →
`None`). Повторная отмена MUST быть идемпотентной.

#### Scenario: Отмена capture

- **WHEN** пользователь отменяет голосовой capture в течение 10 минут
- **THEN** все созданные им элементы мягко удаляются
- **AND** ответ содержит количество удалённых элементов

#### Scenario: Отмена capture с удалённым автором

- **WHEN** участник, указанный в `draft.user_id`, удалён до вызова `undo` или
  `undo-last` (без фильтра `author_user_id`)
- **THEN** система выполняет отмену с `actor.user_id = None` без ошибки `422`

#### Scenario: Элемент изменён

- **WHEN** один из элементов capture изменён после создания
- **THEN** система возвращает `409`
- **AND** не удаляет элементы частично

#### Scenario: Повторная отмена

- **WHEN** клиент повторно отменяет тот же capture
- **THEN** система возвращает успешный результат
- **AND** не удаляет другие элементы

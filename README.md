# Tasklerq

**Семейные задачи и покупки — в Telegram, Home Assistant и календаре.**

Tasklerq — self-hosted сервис на Rust, который объединяет задачи, списки
покупок и домашние автоматизации. Добавляйте дела обычной фразой в Telegram
или голосом через Home Assistant, подтверждайте разобранный черновик и смотрите
общий календарь всей семьёй — в том числе через нативные сущности Home
Assistant. Бот при этом не обязателен: задачи можно создавать автоматизацией
или прямым HTTP-запросом.

> **Статус:** выпущен `v0.3.2` — консоль оператора, постоянная кнопка «Меню»,
> уборка уведомлений, общие задачи, сводка-чеклист, нативный LLM API для HA
> Assist (`tasklerq-ha` `0.3.0`) и расширения REST API v1 для голосового
> оркестратора `brain` (`author_user_id`/`actor_user_id`, `mine_for`,
> `assignee_user_id`; см. [`CHANGELOG.md`](CHANGELOG.md)).
> План MVP и его выполнение — в архиве
> [`openspec/changes/archive/2026-11-03-0001-foundation/tasks.md`](openspec/changes/archive/2026-11-03-0001-foundation/tasks.md).

## Возможности

- **Telegram RichMessage UI.** Кнопки внутри сообщения, редактирование экранов,
  навигация без спама, карточки задач и списков. Бот удаляет обработанные
  текстовые сообщения; `/start` или `/menu` возвращают меню вниз чата.
- **Задачи.** Срок (дата или дата и время), приоритет, теги, подзадачи,
  исполнитель, поиск, повторения.
- **Покупки.** Количество и единицы, отметка «куплено», очистка выполненных,
  несколько списков и чек-листов.
- **Календарь и события.** Задачи со сроком (вседневные и со временем,
  повторяющиеся вхождения) и события с началом, концом и повторением; экран
  «Повестка» собирает события и задачи по дням.
- **Home Assistant.** Тонкий custom component: `todo`-сущность на каждый
  неархивированный список и read-only `calendar` для задач со сроком.
- **LLM-capture.** Свободный текст → структурированный черновик через прямой
  вызов OpenAI-совместимого API: основной и резервный слоты (например, Claude
  Haiku 5.5 через OpenRouter). LLM только разбирает; в Telegram данные
  применяются после подтверждения. Нужные переменные — `LLM_PRIMARY_*` и
  `LLM_FALLBACK_*`, полный список — в
  [`docs/deployment.md`, раздел 6](docs/deployment.md#6-переменные-окружения).
- **Capture без бота.** Голос через HA Assist (включая нативный LLM API
  `Tasklerq` в `tasklerq-ha` `0.3.0+`), автоматизации и HTTP API:
  `POST /api/v1/capture`, сервис `tasklerq.capture`, режим `auto` с
  идемпотентностью, fallback и отменой. Telegram не требуется.
- **Семья.** Один household на инсталляцию по умолчанию (`TENANCY_MODE=single`;
  `multi` допускает несколько), роли owner/member, приглашения по deep link,
  общие списки, назначение задач. Задача без исполнителя — общая: её видят все,
  и напоминание о ней приходит всем участникам.
- **Напоминания.** Сроки, утренняя сводка, назначения, тихие часы, snooze.
  Строки сводки — кнопки выполнения; состав «все в семье» или «только мои»,
  сводка обновляется сама и запрашивается кнопкой «☀️ Сводка». Уведомления
  убираются кнопкой «🗑 Убрать» и не копятся в чате.
- **Консоль оператора.** Закрытый веб-listener для настройки инсталляции:
  мастер первого запуска, слоты LLM и Telegram без перезапуска, household и
  участники, API-токены, очереди, выгрузка в JSON. Секреты хранятся в базе
  зашифрованными (`docs/deployment.md` §7).
- **Надёжность.** Webhook-очередь в PostgreSQL, идемпотентность, outbox,
  мягкое удаление, backup/restore.

## Архитектура

```mermaid
flowchart LR
    U[Пользователь] -->|сообщение| TG[Telegram Bot API]
    U -->|голос| VA[HA Assist / автоматизация]
    TG -->|webhook HTTPS| RP[Reverse proxy]
    RP --> APP[Tasklerq<br/>Rust + axum]
    VA -->|tasklerq.capture| APP
    SC[HTTP API / внешний клиент] -->|POST /api/v1/capture| APP
    APP -->|очередь| DB[(PostgreSQL)]
    APP -->|RichMessage| TG
    APP -->|REST + Bearer| HA[Home Assistant<br/>custom component]
    HA -->|todo / calendar| HAU[HA UI / автоматизации]
    APP -->|chat/completions| LLM[Слоты LLM<br/>OpenAI-совместимый API]
    LLM -->|structured output| GEM[OpenRouter / локальный llama.cpp]
    APP -->|snapshot / write| HA
```

Подробнее: [`docs/architecture.md`](docs/architecture.md).

## Технологии

| Слой | Выбор |
| --- | --- |
| Язык сервиса | Rust (edition 2024) |
| HTTP | axum + tower + tokio |
| БД | PostgreSQL 18 (`postgres:18-alpine`), sqlx |
| Telegram | webhook + собственный RichMessage-адаптер, типы `teloxide-core` |
| LLM | OpenAI-совместимый API: основной и резервный слоты (`LLM_PRIMARY_*`, `LLM_FALLBACK_*`); например, Claude Haiku 5.5 через OpenRouter |
| HA-интеграция | Python custom component, `DataUpdateCoordinator` |
| Развёртывание | Docker Compose на Synology NAS, PostgreSQL 18 в сети `shared-db`, Synology Reverse Proxy |
| Наблюдаемость | `tracing` JSON, health/readiness, метрики |

## Структура репозитория

```text
tasklerq/
├── Cargo.toml
├── src/
│   ├── main.rs          # CLI: serve, migrate, seed, admin, healthcheck, capture-eval
│   ├── lib.rs
│   ├── app.rs           # сборка приложения и фоновых задач
│   ├── config/
│   ├── http/            # router, server, middleware, error, health, metrics
│   │   └── api/         # household, lists, items, capture, search, calendar, snapshot
│   ├── auth/
│   ├── telegram/        # webhook, worker, queue, outbox, callbacks, rich, bot/
│   ├── domain/
│   ├── capture/
│   ├── llm/             # OpenAI-совместимый клиент и цепочка слотов
│   ├── storage/         # db, migrations, seed, repositories/
│   ├── jobs/            # scheduler, delivery, digest, batch, retention
│   ├── admin/
│   ├── metrics.rs
│   ├── rate_limit.rs
│   ├── redaction.rs
│   └── security_audit.rs
├── migrations/
├── tests/
├── docs/
├── openspec/
├── docker-compose.yml
├── Dockerfile
└── README.md
```

Компонент Home Assistant живёт в отдельном репозитории
[`StellaLupus/tasklerq-ha`](https://github.com/StellaLupus/tasklerq-ha): HACS
берёт версии из его тегов и релизов, а Python-тулчейн и CI не смешиваются с
Rust-сервером. Контракт API для клиента — [`docs/ha-api.md`](docs/ha-api.md).

## Документация

| Документ | О чём |
| --- | --- |
| [`docs/architecture.md`](docs/architecture.md) | Компоненты, потоки данных, API, очереди, развёртывание. |
| [`docs/domain-model.md`](docs/domain-model.md) | Таблицы, инварианты, состояния, повторения, timezone. |
| [`docs/telegram-ux.md`](docs/telegram-ux.md) | Экраны, RichMessage, callback-токены, тексты. |
| [`docs/llm-capture.md`](docs/llm-capture.md) | Промпт, схема, валидация, подтверждение, деградация. |
| [`docs/home-assistant.md`](docs/home-assistant.md) | Установка компонента, сущности, LLM, ограничения. |
| [`docs/deployment.md`](docs/deployment.md) | Docker, PostgreSQL, TLS, webhook, backup, runbooks. |
| [`docs/roadmap.md`](docs/roadmap.md) | Этапы, backlog, метрики, риски. |
| [`CHANGELOG.md`](CHANGELOG.md) | Release notes и известные ограничения. |

Спецификации поведения: [`openspec/specs/`](openspec/specs/).
Контекст проекта: [`openspec/project.md`](openspec/project.md).

## Быстрый старт

```bash
# 1. Скопировать пример конфигурации
cp .env.example .env
$EDITOR .env

# 2. Поднять PostgreSQL для разработки
docker compose up -d postgres

# 3. Применить миграции
make migrate

# 4. Раскомментировать в .env TELEGRAM_BOT_TOKEN и TELEGRAM_BOT_USERNAME (блок
#    Telegram — альтернатива консоли), вписать токен и имя тестового бота
#    @tasklerq_example_bot и запустить сервис локально.
#    polling действует только вместе с токеном; без токена бот подключается
#    на странице «Telegram» в консоли администратора.
TELEGRAM_MODE=polling make dev

# 5. Открыть @tasklerq_example_bot в Telegram и отправить /start
#    Владельца назначают BOOTSTRAP_OWNER_TELEGRAM_ID или ссылка-claim из
#    консоли; первый написавший становится владельцем, только если учётной
#    записи администратора ещё нет

# 6. Создать токен для внешнего capture
tasklerq admin token create --name "Dev capture" --scopes capture:write

# 7. Проверить capture без бота
curl -X POST http://127.0.0.1:8080/api/v1/capture \
  -H "Authorization: Bearer $TASKLERQ_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"text":"купить молоко","source":"api","mode":"auto","hint":"shopping"}'
```

Headless-режим без Telegram: не задавайте `TELEGRAM_BOT_TOKEN` и не настраивайте
бота в консоли — HTTP API, HA-компонент и внешний capture продолжают работать.
`TELEGRAM_MODE=disabled` без токена игнорируется с предупреждением в логе.

Production-развёртывание — через webhook и HTTPS; готовый образ
[`stellalupus/tasklerq`](https://hub.docker.com/r/stellalupus/tasklerq)
публикуется в Docker Hub, см. [`docs/deployment.md`](docs/deployment.md).

## Вне рамок MVP

- Мобильное приложение и веб-интерфейс для участников household (консоль
  оператора входит в v0.3).
- CalDAV/ICS и синхронизация с телефонным календарём.
- Голосовые сообщения в Telegram и собственное распознавание речи; голосовой
  capture через HA Assist входит в MVP.
- Групповые чаты.
- Несколько household на пользователя и частные списки.
- Магазины, цены, штрихкоды, рецепты.
- Сложные повторения с исключениями.
- HA add-on/ingress, OAuth, публичный API.

## Безопасность

- Секрет Telegram webhook проверяется за постоянное время.
- API-токены хранятся только в виде хеша, с областями действия и отзывом.
- Внешний capture требует `capture:write`, ограничен по телу, длине текста и
  частоте; повтор с `Idempotency-Key` не создаёт дубликаты.
- Каждый ресурс ограничен household; чужие ресурсы возвращают `404`.
- Пользовательский текст экранируется; SQL — только параметризованный.
- LLM не имеет доступа к инструментам и базе; результат валидируется и
  подтверждается.
- Текст для разбора уходит только на настроенные слоты LLM и их провайдерам;
  разбор можно ограничить локальной сетью (один основной локальный слот без
  резервного) или выключить `LLM_CAPTURE_ENABLED=false` — тогда текст никуда
  не отправляется.
- Текст сообщений не попадает в логи; секреты хранятся в env/secret files или
  в базе зашифрованными ключом `TASKLERQ_SECRET_KEY`.

## Лицензия

Лицензия будет выбрана до первого публичного релиза. До этого проект
распространяется как частный self-hosted сервис.

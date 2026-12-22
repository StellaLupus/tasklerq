# Home Assistant и Tasklerq

## 1. Зачем нужен custom component

Home Assistant не умеет создавать сущности `todo` и `calendar` через MQTT
discovery. Шаблонные сенсоры и `rest`-интеграция дают данные, но не нативные
сервисы `todo.*` и `calendar.*`. Поэтому Tasklerq поставляет тонкий Python-
компонент `tasklerq`, который:

- создаёт `todo`-сущность на каждый список, кроме списков событий (kind
  `events`);
- создаёт одну read-only `calendar`-сущность для задач со сроком и событий;
- синхронизирует изменения через REST API Tasklerq;
- отдаёт дополнительные поля (приоритет, теги, исполнитель, повторение) в
  атрибуте `tasklerq_items`.

Компонент не хранит данные и не является source of truth. Все изменения
происходят в PostgreSQL Tasklerq.

## 2. Совместимость

| Требование | Значение |
| --- | --- |
| Home Assistant | 2026.10.4 (проверено); минимум 2026.10.0 |
| Тип установки | HA Container (Docker), `network_mode: host` |
| Python | Версия, поддерживаемая вашей версией HA |
| HACS | Установлен |
| Tasklerq | 0.2.0+ |
| Интеграция `tasklerq-ha` | 0.2.0+ — списки событий без `todo`-сущности; 0.3.0+ — LLM API `Tasklerq` для агента Assist |
| Сеть | HA → Tasklerq: `http://127.0.0.1:18080`; Tasklerq → слоты LLM по адресам из `LLM_*_URL` |

Минимум `2026.10.0` задан в `hacs.json` ключом `homeassistant` и
проверяется при установке компонента в репозитории
[`tasklerq-ha`](https://github.com/StellaLupus/tasklerq-ha); проверено на
2026.10.4.

Компонент **не требует** Supervisor, add-on или ingress. Это важно для HA
Container.

Сервер с change `0009-events` (списки событий, список «Календарь» у каждого
household) требует интеграцию **0.2.0** или новее. Начиная с 0.2.0 компонент не
создаёт `todo`-сущность для списков с kind `events`, а события этих списков
видны в `calendar.tasklerq`.

Поведение со старой версией интеграции (0.1.0 и предыдущие):

- для списка «Календарь» создаётся `todo`-сущность (например
  `todo.kalendar`);
- отметка выполнения в ней возвращает ошибку: события не выполняются, сервер
  отвечает `422`;
- события списка при этом видны в календаре.

Лечится обновлением интеграции до 0.2.0: после обновления `todo`-сущность
списка событий удаляется сама.

Начиная с 0.3.0 интеграция дополнительно регистрирует LLM API `Tasklerq` для
агента Assist (инструменты `tasklerq_add` и `tasklerq_undo`); минимальная
версия Home Assistant (`2026.10.0`) при этом не меняется.

## 3. Установка

### Вариант A. HACS (рекомендуется)

1. HACS → **Integrations** → меню → **Custom repositories**.
2. Добавьте репозиторий `https://github.com/StellaLupus/tasklerq-ha`,
   категория **Integration**.
3. Установите **Tasklerq**.
4. Перезапустите Home Assistant.
5. **Настройки → Устройства и службы → Добавить интеграцию → Tasklerq**.

HACS уже установлен в этой инсталляции HA. Если он недоступен, используйте
ручной вариант.

### Вариант B. Вручную

1. Скопируйте каталог `custom_components/tasklerq` из репозитория
   [`tasklerq-ha`](https://github.com/StellaLupus/tasklerq-ha) (или из его
   релиза) в
   `/volume2/docker/homeassistant/custom_components/tasklerq` на NAS
   (внутри контейнера HA это `/config/custom_components/tasklerq`).
2. Проверьте структуру:

```text
/config/custom_components/tasklerq/
├── __init__.py
├── manifest.json
├── config_flow.py
├── api.py
├── coordinator.py
├── todo.py
├── calendar.py
├── diagnostics.py
└── translations/ru.json
```

3. Перезапустите Home Assistant.
4. Добавьте интеграцию через UI.

### Обновление

Сначала обновляется сервер Tasklerq, затем интеграция `tasklerq-ha`: сервер с
`0009-events` отдаёт списки `kind=events`, и только интеграция 0.2.0 не создаёт
для них `todo`-сущность.

- HACS: обновить и перезапустить HA.
- Вручную: заменить каталог и перезапустить HA.
- После обновления проверьте **Настройки → Устройства и службы → Tasklerq →
  Диагностика**.

### Headless-режим без Telegram

Компонент работает с сервисом без Telegram: `TELEGRAM_BOT_TOKEN` не задан, бот
не настроен в консоли. В этом режиме доступны `todo`,
`calendar`, внешний capture и отмена последнего голосового capture
(`POST /api/v1/captures/undo-last`); Telegram-бот и исходящие
Telegram-уведомления отключены. Серверная часть сценария из
[`ha-api.md`](ha-api.md#9-минимальный-сценарий-клиента) проверяется
интеграционным тестом [`tests/headless_ha.rs`](../tests/headless_ha.rs).

## 4. Настройка

В config flow:

| Поле | Пример | Комментарий |
| --- | --- | --- |
| URL Tasklerq | `http://127.0.0.1:18080` | HA работает в `network_mode: host`; без слэша в конце. |
| API-токен | `tlq_...` | Основной способ — выпуск в боте: **Настройки → 🔌 Интеграции → ➕ Выпустить токен для HA**. CLI — для headless-режима и автоматизации. |
| Интервал polling | `60` | 30–300 секунд. |
| Горизонт календаря | `30` | 7–90 дней. |

Параметры сервера, которые влияют на доступ к пространству, задаются в `.env`
(это не поля config flow):

| Переменная | Значение |
| --- | --- |
| `TENANCY_MODE` | `single` (по умолчанию) — один household на инсталляцию; `multi` — несколько. |
| `BOOTSTRAP_OWNER_TELEGRAM_ID` | Telegram ID первого владельца. При включённом Telegram рекомендуется задать. Без учётной записи администратора первым владельцем станет первый написавший боту; с учёткой владельца назначают ссылкой-claim из консоли или этой переменной. |

Полное описание переменных — в
[`deployment.md`](deployment.md#6-переменные-окружения).

URL зависит от сети:

| Сценарий | URL |
| --- | --- |
| HA в `network_mode: host`, Tasklerq на loopback (текущая среда) | `http://127.0.0.1:18080` |
| HA и Tasklerq в одной bridge-сети | `http://tasklerq:8080` |
| HA в bridge, Tasklerq на хосте | `http://host.docker.internal:18080` (нужен `extra_hosts`) |
| Tasklerq за Synology Reverse Proxy | `https://tasklerq.example.com` |

Host-порт `18080` выбран потому, что `8080` на NAS занят Zigbee2MQTT.
Внутренний порт контейнера Tasklerq остаётся `8080`.

### Выпуск токена

Основной способ — в боте:

1. **Настройки → 🔌 Интеграции**.
2. Нажмите **➕ Выпустить токен для HA**. Бот создаст токен с именем
   «Home Assistant» и областями `ha:read`, `ha:write`, `capture:write`, без
   срока действия.
3. Токен придёт отдельным сообщением под спойлером. Скопируйте его в HA и
   нажмите **Я сохранил** — сообщение удалится сразу.
4. Если кнопку не нажимали, сообщение удалится само через час после доставки.

Токен после удаления сообщения продолжает действовать и виден в
**Настройки → 🔌 Интеграции** по префиксу. Если не успели скопировать, отзовите
его и выпустите новый.

`capture:write` нужен сервису `tasklerq.capture` и голосовому сценарию. Для
read-only дашборда достаточно `ha:read`.

В «Интеграциях» показаны только активные токены household: имя, префикс,
области и время последнего использования. Отозванные и истёкшие не
показываются. Кнопка **🔌 Интеграции** есть только у владельца.

Для headless-режима (без `TELEGRAM_BOT_TOKEN` и бота в консоли) и
автоматизации токен выпускается через CLI:

```bash
tasklerq admin token create \
  --name "Home Assistant" \
  --scopes ha:read,ha:write,capture:write
# в режиме multi добавьте: --household <id>
```

В режиме `multi` `--household` обязателен; в `single` его можно опустить, если
household единственный. Значение показывается один раз — сохраните его. Токены,
выпущенные через CLI, не привязаны к автору.

**Если владелец покинет пространство.** Токен, выпущенный в боте, отзывается,
когда выпустивший его владелец выходит или удалён из пространства: в обоих
случаях участник отвязывается и его токены отзываются. После передачи владения
и выхода прежнего владельца HA потеряет доступ: выпустите новый токен в
«Интеграциях». Токены CLI (`admin token create`) без автора этим правилом не
затронуты.

### Reauth

Если Tasklerq вернул `401`, HA покажет **Переаутентифицироваться**. Новый токен
выпустите в «Интеграциях» (или CLI), введите его в HA, затем отзовите старый:

1. **Настройки → 🔌 Интеграции → ➕ Выпустить токен для HA**.
2. В HA: **Переаутентифицироваться** и введите новый токен.
3. Вернитесь в **Настройки → 🔌 Интеграции**, нажмите
   **🚫 Отозвать «Home Assistant tlq_…»** и подтвердите **Отозвать**.

Или через CLI:

```bash
tasklerq admin token create \
  --name "Home Assistant" \
  --scopes ha:read,ha:write,capture:write
# в режиме multi добавьте: --household <id>

# затем найдите старый токен и отзовите его:
tasklerq admin token list
tasklerq admin token revoke <id> --yes
```

### Options

После настройки можно изменить:

- интервал polling (30–300 с);
- горизонт календаря (7–90 дней).

Изменения применяются без перезапуска HA.

## 5. Сущности

### 5.1 `todo` по спискам

Для каждого неархивированного списка, кроме списков событий (kind `events`),
создаётся сущность:

```text
todo.zadachi
todo.pokupki
todo.dacha
```

`unique_id`: `tasklerq:<household_uuid>:<list_uuid>`.

Для списков событий `todo` не создаётся начиная с версии интеграции 0.2.0;
такой список и его события видны только в `calendar.tasklerq`. На интеграции
0.1.0 `todo` списка «Календарь» создаётся, но отметка выполнения в нём
возвращает ошибку (см. §2).

Поддерживаются:

- создание позиции;
- редактирование названия, описания, срока;
- завершение и возврат;
- удаление (мягкое; отдельного восстановления в Tasklerq нет — удаление можно
  отменить через undo в течение 10 минут).

Маппинг:

| Home Assistant | Tasklerq |
| --- | --- |
| `summary` | `title` |
| `description` | `notes` |
| `due` (date) | `due_date` (all-day) |
| `due` (datetime) | `due_at` |
| `status` | `open` / `done` |

Дополнительные поля:

```yaml
tasklerq_items:
  - id: "019..."
    title: "Оплатить интернет"
    status: "open"
    priority: "high"
    due: "2026-11-05T18:00:00+03:00"
    assignee: "Алексей"
    tags: ["дом", "финансы"]
    recurrence:
      freq: "monthly"
      interval: 1
      until: null
```

Эти поля доступны в шаблонах и автоматизациях, но не отображаются в стандартной
карточке `todo-list`. Это ограничение HA, а не потеря данных.

Позиции, созданные голосом или автоматизацией, появляются в тех же `todo`-
сущностях. В `tasklerq_items` есть `source` (`telegram`, `ha_todo`,
`ha_voice`, `ha_automation`, `api`, `import`) — по нему можно строить фильтры и
уведомления.

### 5.2 `calendar.tasklerq`

Одна read-only сущность. События:

- события списков событий (kind `events`) — с настоящим началом и концом;
  многодневное событие приходит одним событием и показывается целиком;
- задачи с `due_at` — timed events;
- задачи с `due_date` — all-day events;
- повторяющиеся задачи и события — отдельные события на горизонте;
- завершённые задачи могут отображаться с признаком статуса; фильтрация зависит
  от карточки.

Начало и конец берутся из ответа API; тип элемента — поле `kind` (`tasks` или
`events`), см. [`ha-api.md`](ha-api.md#6-calendar). У задачи и у события без
конца длительность — час (timed) или день (all-day); у события с `end_at` или
`end_date` конец настоящий (для all-day — исключающий, следующий день за
последним).

Создание, редактирование и удаление событий через календарь не поддерживаются.
Редактируйте задачу через `todo` или Telegram, событие — в Telegram.

### 5.3 Атрибуты и статусы

- `todo` state — количество незавершённых позиций.
- `calendar` state — `on`/`off` в зависимости от текущего события.
- При недоступности Tasklerq сущности становятся `unavailable`.
- Ошибки записи возвращаются как `HomeAssistantError` с русским текстом.

## 6. Синхронизация

```text
HA coordinator ──GET /api/v1/snapshot?since=cursor──▶ Tasklerq
      │                                                   │
      │◀──────── lists, items, deleted_item_ids, next_since ────┘
      │
      ├── обновляет todo/calendar
      │
      └── PATCH/POST/DELETE ──▶ Tasklerq (version)
```

- Polling по умолчанию 60 с.
- Инкрементальный снапшот по курсору; полная синхронизация при старте, смене
  токена и раз в сутки.
- Запись из HA инициирует внеочередной refresh.
- Конфликт версий: `409` → refresh + ошибка, без молчаливой перезаписи.
- Удалённые в Tasklerq позиции удаляются из HA по `deleted_item_ids`.

Задержка:

- изменения из Telegram → HA: до 60 с (или сразу после записи из HA);
- изменения из HA → Telegram: данные обновляются сразу после успешного PATCH,
  бот показывает их при следующем открытии экрана;
- календарь: обновляется вместе с координатором.

## 7. LLM-разбор и слоты

Tasklerq разбирает текст сам: вызывает OpenAI-совместимый API основного и
необязательного резервного слота (`LLM_PRIMARY_*`, `LLM_FALLBACK_*`). Home
Assistant AI Task для разбора не нужен: ни сущность `ai_task.*`, ни
Assist-инструменты, ни токен HA сервису Tasklerq. Ключи провайдеров LLM
хранятся в окружении Tasklerq, а не в HA.

Что нужно от Home Assistant теперь:

- компонент Tasklerq — `todo`/`calendar` и сервисы `tasklerq.capture`,
  `tasklerq.undo_last_capture`;
- голосовой pipeline Assist с пользовательскими предложениями и
  `intent_script`: Assist распознаёт речь и вызывает `tasklerq.capture`;
- Tasklerq разбирает полученный текст своими слотами и возвращает `speech`,
  который Assist озвучивает.

Настройка разбора — в Tasklerq, а не в HA:

1. Задайте `LLM_CAPTURE_ENABLED=true`, `LLM_PRIMARY_URL` и
   `LLM_PRIMARY_MODEL`, при необходимости — `LLM_FALLBACK_*`.
2. Перезапустите Tasklerq и отправьте боту или в Assist тестовую фразу,
   проверьте черновик или созданные элементы.

Если LLM выключена или все слоты недоступны, Tasklerq продолжает работать:
свободный текст в Telegram открывает редактор, внешний `auto` создаёт
fallback-позицию из исходного текста, Assist озвучивает «Записал как есть в
«<список>»: …».
При `LLM_CAPTURE_ENABLED=false` запросов к слотам нет, редактор открывается
так же.

Подробно о промпте, слотах и деградации: [`llm-capture.md`](llm-capture.md).
Переменные окружения — [`deployment.md`, раздел 6](deployment.md#6-переменные-окружения).

### Переход со старой версии (AI Task)

В прежней версии Tasklerq вызывал `ai_task.generate_data` в Home Assistant.
Теперь разбор идёт напрямую через слоты, поэтому:

1. Удалите из env-файла Tasklerq `HA_BASE_URL`, `HA_TOKEN` и
   `HA_AI_TASK_ENTITY_ID`.
2. Отзовите long-lived token, который Tasklerq использовал для HA.
3. Оставьте в HA только компонент Tasklerq и голосовой сценарий Assist;
   сущность AI Task для разбора Tasklerq больше не нужна.

Порядок обновления и откат — в
[`deployment.md`, раздел 12](deployment.md#переход-на-слоты-llm).

## 7.1. Голосовой capture через Assist

Tasklerq можно использовать голосом без Telegram. HA Assist распознаёт речь,
вызывает сервис `tasklerq.capture`, а Tasklerq разбирает текст своими слотами
LLM и создаёт задачи, покупки или события. Ответ озвучивается. Это основной
голосовой сценарий; если Assist уже настроен, добавьте только пользовательские
предложения (custom sentences) и `intent_script` ниже.

### Сервис

```yaml
action: tasklerq.capture
data:
  text: "завтра купить молоко и хлеб"
  source: ha_voice
  mode: auto
  hint: shopping
response_variable: result
```

Поля:

| Поле | Обязательно | Значение |
| --- | --- | --- |
| `text` | да | Фраза для разбора. |
| `source` | нет | `ha_voice` или `ha_automation`; по умолчанию `ha_automation`. |
| `mode` | нет | `auto` (по умолчанию) или `draft`. |
| `hint` | нет | `tasks`, `shopping`, `checklist`. |
| `list_id` | нет | Конкретный список. |
| `idempotency_key` | нет | Обычно генерируется компонентом. |

Ответ: `status`, `speech`, `items`, `draft_id`, `capture_id`. `speech` —
готовая фраза для озвучивания.

### Подключение к Assist

Нужны два файла: предложения в `custom_sentences` и пакет с `intent_script`.
Объявить фразы в `conversation: intents:` нельзя: `{tasklerq_text}` остался бы
ссылкой на несуществующий слот-лист, и hassil завершил бы разбор с
`MissingListError`. В HA 2026.10 `speech` — это mapping с ключом `text`, а
шаблон рендерится после действий: ответ сервиса доступен только как
`action_response` (его возвращает `stop` с `response_variable`).

`/config/custom_sentences/ru/tasklerq.yaml`:

```yaml
language: ru
intents:
  TasklerqAddTask:
    data:
      - sentences:
          - "добавь задачу {tasklerq_text}"
          - "запиши задачу {tasklerq_text}"
          - "напомни {tasklerq_text}"

  TasklerqAddShopping:
    data:
      - sentences:
          - "добавь в покупки {tasklerq_text}"
          - "купи {tasklerq_text}"
          - "в список покупок {tasklerq_text}"

  TasklerqUndo:
    data:
      - sentences:
          - "отмени последнее добавление"
          - "убери последнюю задачу"

lists:
  tasklerq_text:
    wildcard: true
```

Подключите каталог пакетов в `configuration.yaml`:

```yaml
homeassistant:
  packages: !include_dir_named packages
```

`/config/packages/tasklerq_assist.yaml`:

```yaml
intent_script:
  TasklerqAddTask:
    speech:
      text: >-
        {{ action_response.speech if action_response is defined and action_response.speech is defined and action_response.speech else 'Не удалось добавить задачу. Возможно, она не сохранена: проверьте список в Tasklerq.' }}
    action:
      - action: tasklerq.capture
        data:
          text: "{{ tasklerq_text }}"
          source: ha_voice
          mode: auto
          hint: tasks
        response_variable: response
        continue_on_error: true
      - stop: ""
        response_variable: response

  TasklerqAddShopping:
    speech:
      text: >-
        {{ action_response.speech if action_response is defined and action_response.speech is defined and action_response.speech else 'Не удалось добавить покупки. Возможно, они не сохранены: проверьте список в Tasklerq.' }}
    action:
      - action: tasklerq.capture
        data:
          text: "{{ tasklerq_text }}"
          source: ha_voice
          mode: auto
          hint: shopping
        response_variable: response
        continue_on_error: true
      - stop: ""
        response_variable: response

  TasklerqUndo:
    speech:
      text: >-
        {{ action_response.speech if action_response is defined and action_response.speech is defined and action_response.speech else 'Не удалось отменить последнее добавление. Проверьте Tasklerq.' }}
    action:
      - action: tasklerq.undo_last_capture
        response_variable: response
        continue_on_error: true
      - stop: ""
        response_variable: response
```

Если Tasklerq вернул ошибку, `continue_on_error` пропускает шаг,
`action_response` не появляется, и озвучивается запасная фраза; причина
остаётся в журнале и трассировке HA.

Готовые файлы: [`tasklerq-ha/examples/assist`](https://github.com/StellaLupus/tasklerq-ha/tree/main/examples/assist).

Перезапустите HA и проверьте в **Developer Tools → Assist**:

- «купи молоко и хлеб» → две позиции в «Покупках»;
- «добавь задачу позвонить маме завтра» → задача со сроком;
- «отмени последнее добавление» → отмена последнего голосового capture.

### Поведение

- `auto` создаёт элементы сразу; подтверждение в Telegram не отправляется.
- `tasklerq.undo_last_capture` вызывает `POST /api/v1/captures/undo-last` и
  отменяет последний голосовой capture за 10 минут.
- При недоступности LLM создаётся одна позиция из исходного текста (fallback
  включён по умолчанию); Assist отвечает «Записал как есть в «<список>»: …»
  (называя фактический список назначения).
- Таймаут голосового разбора — 8 секунд, чтобы pipeline успел ответить.
- Если Tasklerq недоступен, Assist озвучивает запасную фразу («Не удалось
  добавить …»), причина остаётся в журнале и трассировке HA; частичные данные
  не создаются.
- `todo.add_item` остаётся простым путём без разбора: он создаёт позицию с
  названием, но без дат, тегов и повторений.
- Базовый сценарий с пользовательскими предложениями (`custom_sentences`)
  работает без LLM-агента, без AI Task и без `llm_hass_api`.
- Если в Assist выбран LLM-агент, отдельный pipeline создавать не нужно —
  используйте **единый конвейер Assist** с `prefer_local_intents: true`
  (приоритет локальных интентов) и опционально подключённым LLM API
  **`Tasklerq`** (`tasklerq-ha` 0.3.0+):
  1. Шаблонные фразы из `custom_sentences` обрабатываются локально без
     обращения к агенту.
  2. Свободные фразы агент отправляет в инструменты `tasklerq_add` и
     `tasklerq_undo` (чтение списков и расписания остаётся за открытыми
     сущностями `todo.*` и `calendar.tasklerq`). Разбор сроков, списков и
     повторений по-прежнему выполняет Tasklerq своими слотами LLM без сущности
     AI Task.
  3. В настройках Assist (**Настройки → Голосовые ассистенты →
     Экспонирование**) отключите экспонирование встроенного `todo.shopping_list`,
     чтобы свободные покупки не перехватывались мимо Tasklerq.

### Другие клиенты

- **Автоматизации HA** — вызывайте `tasklerq.capture` из `action`; это тот же
  путь, что у голоса.
- **Внешние HTTP-клиенты** — вызывайте `POST /api/v1/capture` напрямую с
  Bearer-токеном; HA не обязателен.

Подробно об API: [`llm-capture.md`](llm-capture.md#21-внешний-capture-без-telegram).

## 8. Примеры

### Дашборд

```yaml
type: vertical-stack
cards:
  - type: todo-list
    entity: todo.zadachi
    title: Задачи
  - type: todo-list
    entity: todo.pokupki
    title: Покупки
  - type: calendar
    entities:
      - calendar.tasklerq
    title: Календарь
```

### Автоматизация: напоминание о событии

```yaml
alias: "Tasklerq: напомнить о событии"
trigger:
  - platform: calendar
    entity_id: calendar.tasklerq
    event: start
    offset: "-00:15:00"
action:
  - service: notify.mobile_app_phone
    data:
      title: "Скоро событие"
      message: "{{ trigger.calendar_event.summary }}"
mode: queued
```

### Автоматизация: уведомление о просроченных

```yaml
alias: "Tasklerq: просроченные задачи"
trigger:
  - platform: time
    at: "09:00:00"
condition:
  - condition: numeric_state
    entity_id: todo.zadachi
    above: 0
action:
  - service: notify.mobile_app_phone
    data:
      message: "В списке задач есть незавершённые дела."
```

### Шаблон: задачи с высоким приоритетом

```yaml
{% set items = state_attr('todo.zadachi', 'tasklerq_items') or [] %}
{% for item in items if item.priority == 'high' and item.status == 'open' %}
- {{ item.title }}{% if item.due %} ({{ item.due }}){% endif %}
{% endfor %}
```

## 9. Ограничения

- **Приоритет, теги, исполнитель, повторение** не отображаются в стандартной
  карточке `todo-list`; доступны в `tasklerq_items`.
- **Календарь read-only**: нельзя создать событие и превратить его в задачу.
- **Повторения** нельзя редактировать через HA; изменения — в Telegram.
- **Голосовой capture** зависит от HA Assist и качества STT; Tasklerq получает
  только текст.
- **Свободный текст через внешние клиенты** ограничен их интеграциями; HA Assist
  и HTTP API дают полный сценарий.
- **Polling**: задержка до 60 с; webhook из Tasklerq в HA не используется.
- **Нет приватных списков**: все списки household видны всем участникам и HA.
- **Нет MQTT discovery** для `todo`/`calendar`; компонент обязателен.
- **Нет add-on/ingress**; HA Container поддерживается через custom component.
- **Один household** на пользователя.
- **Завершённые задачи** в календаре могут отображаться; фильтрация зависит от
  карточки.

## 10. Диагностика

**Настройки → Устройства и службы → Tasklerq → Диагностика** содержит:

- URL Tasklerq;
- интервал polling и горизонт;
- версию компонента;
- список сущностей;
- время последней успешной синхронизации;
- количество позиций;
- последнюю ошибку (код и время).

Токен, названия задач и имена участников в diagnostics не попадают.

### 10.1. Проверка на живой установке (прежняя версия)

Проверено 2026-10-31: Home Assistant 2026.10.4, HA Container, amd64, Python
3.14.9; сервер — образ `stellalupus/tasklerq:pr-3` в Docker на том же NAS, URL
интеграции `http://127.0.0.1:18080`. Компонент 0.1.0 установлен через HACS
(custom repository `StellaLupus/tasklerq-ha`). Сервер работал без Telegram
(`TELEGRAM_MODE=disabled` в окружении прежней версии): бот был выключен, токена
бота в окружении сервера не было.

Записи ниже относятся к прежней версии разбора через Home Assistant AI Task.
После перехода на слоты LLM (change `0011`) сценарий capture и Assist нужно
проверить заново; обновление отчёта — пункт 10.2.

- [x] Интеграция добавлена через UI (URL и токен), состояние `loaded`, заголовок — имя household.
- [x] Сущности `todo.zadachi`, `todo.pokupki` и `calendar.tasklerq` созданы и доступны.
- [x] HA → Tasklerq: создание задачи со сроком-датой и описанием (позиция получила id сервера), переименование, перенос на дату со временем (10:30 МСК сохранено как 07:30Z), завершение и возврат, удаление.
- [x] Tasklerq → HA: `tasklerq.capture` «купить молоко и хлеб» через LLM (в прежней версии — AI Task, без fallback) создал две позиции в `todo.pokupki`; после `undo_last_capture` для capture с `source: ha_voice` удалённая на сервере позиция исчезла из HA.
- [x] Календарь: all-day событие для срока-даты, timed-событие 10:30–11:30 после переноса на время.
- [x] Diagnostics: URL, интервал 60 с, горизонт 30 дней, время синхронизации, `last_sync_error: null`; токена, названий задач и имён нет.
- [x] Логи HA: ошибок компонента нет.
- [x] Assist (агент Home Assistant, `conversation.process`, язык ru) с файлами из `tasklerq-ha/examples/assist`: «купи молоко и хлеб» → «Добавил 2 покупки: Молоко, Хлеб.» (две позиции с `source: ha_voice`); «добавь задачу позвонить маме завтра» → «Добавил задачу: Позвонить маме.», срок — завтрашняя дата; «отмени последнее добавление» → «Отменил добавление: 1 элемент.», задача удалена.
- [ ] Ручная установка копированием каталога: отдельно не проверялась.
- [ ] Подхват изменений, сделанных на сервере через бота, плановым опросом: не проверено — бот на момент проверки был выключен (в прежней версии — `TELEGRAM_MODE=disabled`).

### 10.2. Проверка Assist со слотами LLM и LLM API Tasklerq (0.3.0)

Проверено 2026-12-22: Home Assistant `core-2026.12.3` (HA Container, amd64,
Python 3.14.10), сервер Tasklerq — образ `stellalupus/tasklerq:sha-744b5ae`
(коммит `744b5ae`, `0021-ha-assist-agent`, миграции применены после бэкапа БД),
компонент `tasklerq-ha` `0.3.0` (релиз `v0.3.0`, коммит `f46633f`). Проверка
выполнена текстовыми вызовами `conversation.process` (без микрофона и STT) на
живых списках `todo.pokupki`, `todo.zadachi` и встроенном `todo.shopping_list`
с последующим откатом всех тестовых записей.

- [x] Интеграция `tasklerq-ha` `0.3.0` загружена (`state: loaded`, diagnostics
  показывает `version: "0.3.0"`, `lists_count: 3`, `last_sync_error: null`, без
  токена и текстов задач); LLM API `Tasklerq` (`id: "tasklerq"`) появился в
  списке `llm_hass_api` агентов диалога.
- [x] Экспонирование встроенного `todo.shopping_list` для Assist отключено
  (`options.conversation.should_expose = false`); на протяжении всех проверок
  `todo.shopping_list` оставался пустым (`0`).
- [x] LLM API `Tasklerq` подключён к агентам диалога
  `conversation.google_ai_conversation_4` (основной конвейер «Русский
  ассистент», `prefer_local_intents: true`) и
  `conversation.deepseek_deepseek_v4_1_flash` (`llm_hass_api: ["assist",
  "tasklerq"]`).
- [x] Конвейер с `prefer_local_intents: true` — шаблонная фраза через локальный
  интент (`conversation.home_assistant`, `custom_sentences` + `intent_script`):
  - «добавь задачу позвонить тестовому мастеру завтра» → разбор слотом LLM за
    6,8 с (`status: applied`), ответ «Добавил задачу: Позвонить тестовому
    мастеру.»;
  - «купи тестовые спички и соль» при таймауте слота LLM (8,0 с) → fallback с
    именем списка «Записал как есть в «Покупки»: тестовые спички и соль»;
  - «отмени последнее добавление» в окне 10 минут → «Отменил добавление: 1
    элемент.», задача удалена; повтор после истечения окна → «Нечего отменять:
    за последние 10 минут голосовых добавлений не было.» (`removed = 0`).
- [x] Конвейер с `prefer_local_intents: true` — свободная фраза через агента
  `conversation.google_ai_conversation_4`: «не забыть бы завтра купить тестовые
  батарейки» → вызов `tasklerq_add` (разбор слотом LLM за 4,0 с, `status:
  applied`), создана покупка «Тестовые батарейки» в `todo.pokupki` со сроком
  `2026-12-23` и `source: ha_voice`, ответ «Добавил покупку: Тестовые
  батарейки.»; `todo.shopping_list` остался пуст (`0`); отмена через агента
  «отмени то, что только что добавил» (`tasklerq_undo`) → «Отменил добавление: 1
  элемент.», `todo.pokupki` вернулся к исходному состоянию.
- [x] Чисто агентный вызов (`prefer_local_intents: false`, без локальных
  интентов) через второго LLM-агента `conversation.deepseek_deepseek_v4_1_flash`
  (прежний агент конвейера «Админ (Sonnet 5)»
  `conversation.anthropic_claude_sonnet_5` на момент проверки отсутствовал в
  реестре HA): «послезавтра в 15 часов надо позвонить тестовому сантехнику» →
  агент передал исходную фразу дословно в `tasklerq_add` (при таймауте слота LLM
  за 5,0 с сработал fallback в «Задачи» с `source: ha_voice`), отмена «отмени
  последнее добавление» → «Отменил добавление: 1 элемент.», `todo.zadachi`
  вернулся к исходному состоянию.
- [x] Логи HA и Tasklerq после серии проверок: нет ошибок `tasklerq` и
  `homeassistant.components.llm`, нет предупреждений `report_usage`, тексты
  тестовых задач и токены в логи не попали.
- [ ] Распознавание и синтез речи (STT/TTS) на физических сателлитах: вне объёма
  проверки `0021-ha-assist-agent`.

## 11. Troubleshooting

| Симптом | Причина | Решение |
| --- | --- | --- |
| Интеграция не появляется | Компонент не скопирован/не перезапущен | Проверить `/config/custom_components/tasklerq`, перезапустить HA, смотреть логи. |
| `401 Unauthorized` | Неверный/отозванный токен | Выпустить новый токен в **Настройки → 🔌 Интеграции** (или `tasklerq admin token create`), reauth, отозвать старый. |
| `404` | Неверный URL или префикс | Проверить `http://127.0.0.1:18080`, без `/api`. |
| `cannot connect` | Tasklerq не слушает `127.0.0.1:18080` | Проверить `ports: "127.0.0.1:18080:8080"` и `docker compose ps`. |
| Сущности `unavailable` | Tasklerq недоступен | Проверить `/health/ready`, логи, сеть. |
| Нет событий в календаре | Нет задач со сроком и событий или горизонт мал | Добавить срок или событие, увеличить горизонт. |
| Дубли `unique_id` | Старая интеграция не удалена | Удалить старую запись, перезапустить HA. |
| LLM всегда fallback | Неверный адрес, модель или токен слота; LLM выключена; исчерпана квота; открыты предохранители слотов | Проверить `LLM_CAPTURE_ENABLED`, `LLM_PRIMARY_URL`, `LLM_PRIMARY_MODEL` и `LLM_*_TOKEN` (при резервном слоте — `LLM_FALLBACK_*`); посмотреть лог с именем слота и причиной отказа и `/health/ready`. Статус проверки слота выводится в readiness предупреждением `llm_slot_unverified:<slot>[:<режим>]`; как его прочитать и что делать при «устарел» или «не прошёл» — в разделе «Переход на слоты LLM» в `docs/deployment.md`. |
| Время сдвинуто | Разные timezone HA и Tasklerq | Проверить timezone household/пользователя и HA. |
| Нет priority/tags в карточке | Ограничение HA | Использовать `tasklerq_items`. |
| Покупки из Assist попадают мимо Tasklerq | Для Assist открыт встроенный `todo.shopping_list`, и агент или интент добавляет позиции туда | Отключите экспонирование `todo.shopping_list` для Assist (**Настройки → Голосовые ассистенты → Экспонирование**) и включите LLM API `Tasklerq` в настройках агента диалога. |
| Конфликт при записи | Позиция изменена в Telegram | Обновить и повторить. |

Логи HA:

```bash
sudo /usr/local/bin/docker logs homeassistant 2>&1 | grep -i tasklerq
```

## 12. Удаление

1. **Настройки → Устройства и службы → Tasklerq → Удалить**.
2. Удалить `/volume2/docker/homeassistant/custom_components/tasklerq`
   (внутри HA — `/config/custom_components/tasklerq`).
3. Перезапустить Home Assistant.
4. При необходимости отозвать API-токен в **Настройки → 🔌 Интеграции** или
   командой `tasklerq admin token revoke <id> --yes`.

Данные в Tasklerq при удалении компонента не удаляются.

## 13. Безопасность

- API-токен — только `Authorization: Bearer`; не в URL.
- Для чтения достаточно `ha:read`; для записи — `ha:write`.
- В локальной сети допустим HTTP; за её пределами — HTTPS.
- Токен отзывается в **Настройки → 🔌 Интеграции** или через CLI; после отзыва
  HA получит `401` и запустит reauth.
- Diagnostics не содержит токен и контент задач.
- Не передавайте токен в шаблоны, автоматизации и логи.

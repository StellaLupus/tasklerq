## MODIFIED Requirements

### Requirement: Выгрузка household в консоли

Консоль SHALL отдавать выгрузку household файлом JSON в том же формате, что
`tasklerq admin export`, включая `saved_views`, `shopping_categories`,
`shopping_stores`, `shopping_category_memory`, `members[].settings` и поля
напоминаний `items[]` (фильтруя `reminders` по `item_id IS NOT NULL`). Выгрузка
MUST NOT содержать хеши токенов и секреты, ответ MUST запрещать кеширование.
Событие выгрузки MUST писаться в аудит без содержимого — и из консоли, и из CLI.

#### Scenario: Выгрузка

- **WHEN** администратор скачивает выгрузку household
- **THEN** файл содержит списки, задачи и настройки household
- **AND** не содержит хешей токенов и секретов
- **AND** ответ содержит `Cache-Control: no-store`

#### Scenario: Выгрузка включает сохранённые виды

- **WHEN** в household созданы семейный и личный сохранённые виды и администратор
  выполняет выгрузку через консоль или `tasklerq admin export`
- **THEN** JSON-выгрузка содержит массив `saved_views` с их `id`, `scope`,
  `owner_user_id`, `name`, `filter`, `created_at` и `updated_at`
- **AND** выгрузка по-прежнему не содержит токенов, секретов и данных другого
  household

#### Scenario: Выгрузка включает категории и магазины покупок

- **WHEN** у household есть категории покупок, магазин с настроенным порядком
  отделов и записи памяти автокатегоризации, и администратор выполняет выгрузку
- **THEN** JSON-выгрузка содержит массивы `shopping_categories`,
  `shopping_stores` (включая `category_ids` порядка отделов) и
  `shopping_category_memory`, а `items[]` содержат `category_id`
- **AND** выгрузка по-прежнему не содержит токенов, секретов и данных другого
  household

#### Scenario: Выгрузка с индивидуальными напоминаниями и существующими сводками

- **WHEN** в household есть задачи с `reminder_mode`/`reminder_offsets`/`remind_at`,
  расширенные настройки уведомлений участников и записи сводок (`item_id IS NULL`)
  в `notification_deliveries`
- **THEN** выгрузка завершается без ошибки (`reminders` отфильтрованы по
  `item_id IS NOT NULL`), `items[]` содержат поля напоминаний, а
  `members[].settings` — настройки уведомлений

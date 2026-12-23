## MODIFIED Requirements

### Requirement: Выгрузка household в консоли

Консоль SHALL отдавать выгрузку household файлом JSON в том же формате, что
`tasklerq admin export`, включая сохранённые виды (`saved_views`) household.
Выгрузка MUST NOT содержать хеши токенов и секреты, ответ MUST запрещать
кеширование. Событие выгрузки MUST записываться в аудит без содержимого — и при
выгрузке из консоли, и при выгрузке через CLI.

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

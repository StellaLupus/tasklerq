//! Доменная модель категорий, магазинов и памяти автокатегоризации покупок.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::de::Deserializer;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::validation::MAX_TITLE;

/// Максимальное число категорий покупок в household.
pub const MAX_SHOPPING_CATEGORIES: usize = 50;
/// Максимальное число магазинов в household.
pub const MAX_SHOPPING_STORES: usize = 20;
/// Максимальное число записей памяти автокатегоризации на household.
pub const MAX_CATEGORY_MEMORY: usize = 2000;
/// Максимальная длина названия категории или магазина.
pub const MAX_SHOPPING_NAME: usize = 64;
/// Ключ настроек сортировки покупок в `users.settings`.
pub const SHOPPING_SETTINGS_KEY: &str = "shopping";

/// Стартовые редактируемые отделы нового household (в порядке `position = 0..10`).
pub const DEFAULT_SHOPPING_CATEGORIES: [&str; 11] = [
    "Овощи и фрукты",
    "Молочное и яйца",
    "Мясо и рыба",
    "Хлеб и выпечка",
    "Бакалея и крупы",
    "Заморозка",
    "Напитки",
    "Сладости и снеки",
    "Бытовая химия и дом",
    "Гигиена и уход",
    "Аптека",
];

/// Категория (отдел) покупок household.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShoppingCategory {
    /// Идентификатор.
    pub id: Uuid,
    /// Household.
    pub household_id: Uuid,
    /// Название отдела.
    pub name: String,
    /// Порядковый номер отдела.
    pub position: i32,
    /// Время создания.
    pub created_at: DateTime<Utc>,
    /// Время изменения.
    pub updated_at: DateTime<Utc>,
}

/// Профиль магазина household с индивидуальным порядком отделов.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShoppingStore {
    /// Идентификатор.
    pub id: Uuid,
    /// Household.
    pub household_id: Uuid,
    /// Название магазина.
    pub name: String,
    /// Идентификаторы настроенных отделов в порядке обхода магазина.
    pub category_ids: Vec<Uuid>,
    /// Время создания.
    pub created_at: DateTime<Utc>,
    /// Время изменения.
    pub updated_at: DateTime<Utc>,
}

/// Режим сортировки списка покупок.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ShoppingSortMode {
    /// Обычный порядок по `position, created_at, id`.
    Default,
    /// По отделам household (`shopping_categories.position`).
    #[default]
    Category,
    /// По порядку отделов выбранного магазина (`shopping_store_categories.position`).
    Store(Uuid),
}

#[derive(Debug, Serialize, Deserialize)]
struct RawSortMode {
    mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    store_id: Option<Uuid>,
}

impl Serialize for ShoppingSortMode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let raw = match *self {
            Self::Default => RawSortMode {
                mode: "default".to_owned(),
                store_id: None,
            },
            Self::Category => RawSortMode {
                mode: "category".to_owned(),
                store_id: None,
            },
            Self::Store(store_id) => RawSortMode {
                mode: "store".to_owned(),
                store_id: Some(store_id),
            },
        };
        raw.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ShoppingSortMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawSortMode::deserialize(deserializer)?;
        match raw.mode.as_str() {
            "default" => Ok(Self::Default),
            "category" => Ok(Self::Category),
            "store" => raw
                .store_id
                .map(Self::Store)
                .ok_or_else(|| serde::de::Error::missing_field("store_id")),
            other => Err(serde::de::Error::unknown_variant(
                other,
                &["default", "category", "store"],
            )),
        }
    }
}

/// Личные настройки сортировки списков покупок в `users.settings["shopping"]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShoppingUserSettings {
    /// Выбранный режим сортировки по идентификатору списка.
    #[serde(default, deserialize_with = "deserialize_list_modes")]
    pub list_modes: BTreeMap<Uuid, ShoppingSortMode>,
}

fn deserialize_list_modes<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<Uuid, ShoppingSortMode>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    let Some(entries) = value.as_object() else {
        return Ok(BTreeMap::new());
    };
    let mut modes = BTreeMap::new();
    for (key, raw_mode) in entries {
        let Ok(list_id) = Uuid::parse_str(key) else {
            continue;
        };
        let mode = serde_json::from_value::<ShoppingSortMode>(raw_mode.clone())
            .unwrap_or(ShoppingSortMode::Category);
        modes.insert(list_id, mode);
    }
    Ok(modes)
}

impl ShoppingUserSettings {
    /// Прочитать настройки из `users.settings`; повреждённые записи мягко
    /// деградируют в [`ShoppingSortMode::Category`].
    pub fn from_user_settings(settings: &Value) -> Self {
        settings
            .get(SHOPPING_SETTINGS_KEY)
            .and_then(|value| serde_json::from_value::<Self>(value.clone()).ok())
            .unwrap_or_default()
    }

    /// Режим сортировки для указанного списка (по умолчанию [`ShoppingSortMode::Category`]).
    pub fn mode_for(&self, list_id: Uuid) -> ShoppingSortMode {
        self.list_modes
            .get(&list_id)
            .copied()
            .unwrap_or(ShoppingSortMode::Category)
    }

    /// Задать режим сортировки для указанного списка.
    pub fn set_mode(&mut self, list_id: Uuid, mode: ShoppingSortMode) {
        self.list_modes.insert(list_id, mode);
    }
}

/// Запись памяти автокатегоризации покупок household.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryMemoryEntry {
    /// Household.
    pub household_id: Uuid,
    /// Нормализованное название позиции.
    pub normalized_title: String,
    /// Запомненный отдел.
    pub category_id: Uuid,
    /// Время последнего обновления записи.
    pub updated_at: DateTime<Utc>,
}

fn is_edge_punctuation(ch: char) -> bool {
    ch.is_ascii_punctuation()
        || matches!(
            ch,
            '«' | '»'
                | '„'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '—'
                | '–'
                | '―'
                | '‐'
                | '‑'
                | '‒'
                | '…'
                | '·'
                | '•'
                | '¿'
                | '¡'
        )
}

/// Нормализовать название покупки для ключа `shopping_category_memory`.
///
/// Выполняет `trim`, замену `ё`/`Ё` → `е`, `to_lowercase`, снятие краевой
/// пунктуации и пробелов вокруг неё, схлопывание подряд идущих пробельных
/// символов в одиночный пробел. Возвращает `None`, если результат пуст или
/// длиннее [`MAX_TITLE`] символов.
pub fn normalize_shopping_title(raw: &str) -> Option<String> {
    let lowered = super::validation::sanitize(raw)
        .trim()
        .to_lowercase()
        .replace('ё', "е");
    let trimmed = lowered.trim_matches(|ch: char| ch.is_whitespace() || is_edge_punctuation(ch));
    let collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || collapsed.chars().count() > MAX_TITLE {
        return None;
    }
    Some(collapsed)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn default_categories_have_eleven_russian_departments() {
        assert_eq!(DEFAULT_SHOPPING_CATEGORIES.len(), 11);
        assert_eq!(DEFAULT_SHOPPING_CATEGORIES[0], "Овощи и фрукты");
        assert_eq!(DEFAULT_SHOPPING_CATEGORIES[10], "Аптека");
    }

    #[test]
    fn normalize_handles_case_yo_edge_punctuation_and_spaces() {
        assert_eq!(
            normalize_shopping_title("  Сырники   домашние  ").as_deref(),
            Some("сырники домашние")
        );
        assert_eq!(
            normalize_shopping_title("Ёжики и свёкла").as_deref(),
            Some("ежики и свекла")
        );
        assert_eq!(
            normalize_shopping_title("  ... «Мёд\t\nлиповый»!!  ").as_deref(),
            Some("мед липовый")
        );
        assert_eq!(
            normalize_shopping_title("— Хлеб, белый! —").as_deref(),
            Some("хлеб, белый")
        );
    }

    #[test]
    fn normalize_rejects_empty_and_punctuation_only_strings() {
        for raw in ["", "   ", "\t\n", "...", "---", "???", " . - ? ! ", "«»—…"] {
            assert_eq!(normalize_shopping_title(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn normalize_enforces_max_title_after_unicode_lowercasing() {
        let exact = "а".repeat(MAX_TITLE);
        assert_eq!(normalize_shopping_title(&exact), Some(exact));

        let too_long = "а".repeat(MAX_TITLE + 1);
        assert_eq!(normalize_shopping_title(&too_long), None);

        // 200 × 'İ' расширяется в 400 символов после `.to_lowercase()`.
        let expanded = "İ".repeat(MAX_TITLE);
        assert_eq!(normalize_shopping_title(&expanded), None);
    }

    #[test]
    fn user_settings_round_trip_and_soft_degradation() {
        let list_default = Uuid::now_v7();
        let list_category = Uuid::now_v7();
        let list_store = Uuid::now_v7();
        let list_missing = Uuid::now_v7();
        let store_id = Uuid::now_v7();

        // Отсутствующий ключ -> Category по умолчанию.
        let empty = ShoppingUserSettings::from_user_settings(&json!({}));
        assert_eq!(empty.mode_for(list_missing), ShoppingSortMode::Category);

        // Round-trip всех трёх режимов.
        let mut settings = ShoppingUserSettings::default();
        settings.set_mode(list_default, ShoppingSortMode::Default);
        settings.set_mode(list_category, ShoppingSortMode::Category);
        settings.set_mode(list_store, ShoppingSortMode::Store(store_id));

        let encoded = json!({ SHOPPING_SETTINGS_KEY: serde_json::to_value(&settings).unwrap() });
        assert_eq!(
            encoded["shopping"]["list_modes"][list_default.to_string()],
            json!({ "mode": "default" })
        );
        assert_eq!(
            encoded["shopping"]["list_modes"][list_category.to_string()],
            json!({ "mode": "category" })
        );
        assert_eq!(
            encoded["shopping"]["list_modes"][list_store.to_string()],
            json!({ "mode": "store", "store_id": store_id })
        );

        let decoded = ShoppingUserSettings::from_user_settings(&encoded);
        assert_eq!(decoded.mode_for(list_default), ShoppingSortMode::Default);
        assert_eq!(decoded.mode_for(list_category), ShoppingSortMode::Category);
        assert_eq!(
            decoded.mode_for(list_store),
            ShoppingSortMode::Store(store_id)
        );
        assert_eq!(decoded.mode_for(list_missing), ShoppingSortMode::Category);

        // Повреждённые записи мягко деградируют в Category, не ломая валидные.
        let list_broken_store = Uuid::now_v7();
        let list_broken_mode = Uuid::now_v7();
        let corrupted = json!({
            "shopping": {
                "list_modes": {
                    list_default.to_string(): { "mode": "default" },
                    list_broken_store.to_string(): { "mode": "store" },
                    list_broken_mode.to_string(): { "mode": "unknown" },
                    "not-a-uuid": { "mode": "default" }
                }
            }
        });
        let parsed = ShoppingUserSettings::from_user_settings(&corrupted);
        assert_eq!(parsed.mode_for(list_default), ShoppingSortMode::Default);
        assert_eq!(
            parsed.mode_for(list_broken_store),
            ShoppingSortMode::Category
        );
        assert_eq!(
            parsed.mode_for(list_broken_mode),
            ShoppingSortMode::Category
        );

        // Полностью битый блок shopping -> Category по умолчанию.
        let broken_root = ShoppingUserSettings::from_user_settings(&json!({ "shopping": "bad" }));
        assert_eq!(
            broken_root.mode_for(list_default),
            ShoppingSortMode::Category
        );
    }
}

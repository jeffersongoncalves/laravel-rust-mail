//! Replacement for spatie/laravel-translatable: a JSON column holding a locale → text map,
//! stored exactly like the PHP package (`{"en":"..","pt_BR":".."}`).

use std::collections::BTreeMap;

use laravel::config::Env;
use laravel::db;
use serde::{Deserialize, Serialize};

/// The locales of the translatable columns, set by the service provider from the env.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Locales {
    /// `APP_AVAILABLE_LOCALES` (comma list), else `[APP_LOCALE]` (default `en`).
    pub available: Vec<String>,
    /// `APP_FALLBACK_LOCALE`, default `en`: tried when the requested locale has no text.
    pub fallback: String,
}

impl Default for Locales {
    fn default() -> Self {
        Self {
            available: vec!["en".to_owned()],
            fallback: "en".to_owned(),
        }
    }
}

impl Locales {
    /// Reads `APP_AVAILABLE_LOCALES`, `APP_LOCALE` and `APP_FALLBACK_LOCALE`.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let available: Vec<String> = env
            .get::<String>("APP_AVAILABLE_LOCALES")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect();
        Self {
            available: if available.is_empty() {
                vec![env.get("APP_LOCALE").unwrap_or_else(|| "en".to_owned())]
            } else {
                available
            },
            fallback: env
                .get("APP_FALLBACK_LOCALE")
                .unwrap_or_else(|| "en".to_owned()),
        }
    }

    /// The configured locales (needs the app context).
    #[must_use]
    pub fn current() -> Self {
        laravel::config::config().section::<Self>().clone()
    }
}

/// A translatable column value.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, db::Json)]
#[serde(transparent)]
pub struct Translations(pub BTreeMap<String, String>);

impl Translations {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The text of exactly `locale`, `None` when missing or empty.
    #[must_use]
    pub fn get(&self, locale: &str) -> Option<&str> {
        self.0
            .get(locale)
            .map(String::as_str)
            .filter(|t| !t.is_empty())
    }

    /// Sets the text of `locale`.
    pub fn set(&mut self, locale: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.0.insert(locale.into(), value.into());
        self
    }

    /// The locales with a value.
    pub fn locales(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    /// The text of `locale`, falling back to `fallback`, then to any non-empty text (like the
    /// PHP provider's `fallback(fallbackAny: true)`).
    #[must_use]
    pub fn translate_with(&self, locale: &str, fallback: &str) -> Option<&str> {
        self.get(locale)
            .or_else(|| self.get(fallback))
            .or_else(|| self.0.values().map(String::as_str).find(|t| !t.is_empty()))
    }

    /// [`translate_with`](Self::translate_with) using the configured fallback locale (needs the
    /// app context).
    #[must_use]
    pub fn translate(&self, locale: &str) -> Option<&str> {
        self.translate_with(locale, &Locales::current().fallback)
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for Translations {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        Self(
            iter.into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        )
    }
}

impl<K: Into<String>, V: Into<String>, const N: usize> From<[(K, V); N]> for Translations {
    fn from(pairs: [(K, V); N]) -> Self {
        pairs.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falls_back_to_the_fallback_locale_then_any_value() {
        let t = Translations::from([("en", "Billing"), ("pt_BR", "Faturamento")]);
        assert_eq!(t.translate_with("pt_BR", "en"), Some("Faturamento"));
        assert_eq!(t.translate_with("es", "en"), Some("Billing"));
        let only = Translations::from([("pt_BR", "Faturamento"), ("en", "")]);
        assert_eq!(only.translate_with("es", "en"), Some("Faturamento"));
        assert_eq!(Translations::new().translate_with("en", "en"), None);
    }

    #[test]
    fn stores_the_php_json_shape() {
        let mut t = Translations::new();
        t.set("pt_BR", "Olá").set("en", "Hi");
        assert_eq!(
            serde_json::to_string(&t).unwrap(),
            r#"{"en":"Hi","pt_BR":"Olá"}"#
        );
        assert_eq!(t.locales().collect::<Vec<_>>(), ["en", "pt_BR"]);
    }

    #[test]
    fn reads_locales_from_the_env() {
        let env = Env::from_iter([("APP_AVAILABLE_LOCALES", "en, pt_BR")]);
        assert_eq!(Locales::from_env(&env).available, ["en", "pt_BR"]);
        let env = Env::from_iter([("APP_LOCALE", "pt_BR"), ("APP_FALLBACK_LOCALE", "pt_BR")]);
        let locales = Locales::from_env(&env);
        assert_eq!(locales.available, ["pt_BR"]);
        assert_eq!(locales.fallback, "pt_BR");
    }
}

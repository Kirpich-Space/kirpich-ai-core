//! Terminal interface strings. Catalog keys use canonical English display text.
use std::{collections::BTreeMap, path::PathBuf, sync::OnceLock};

struct Locale {
    russian: bool,
    overrides: BTreeMap<String, String>,
}

static LOCALE: OnceLock<Locale> = OnceLock::new();

pub fn init_terminal() -> anyhow::Result<()> {
    let language = std::env::var("KAIC_LANG").unwrap_or_else(|_| "en".into());
    let russian = language
        .split(['-', '_'])
        .next()
        .is_some_and(|code| code.eq_ignore_ascii_case("ru"));
    let overrides = if let Some(path) = std::env::var_os("KAIC_LOCALE_FILE") {
        let path = PathBuf::from(path);
        anyhow::ensure!(
            path.metadata()?.len() <= 256 * 1024,
            "Locale catalog exceeds 256 KiB"
        );
        let catalog: BTreeMap<String, String> = crate::storage::load_json(&path)?;
        anyhow::ensure!(
            catalog.values().all(|value| !value.is_empty()
                && value.len() <= 512
                && !value.chars().any(char::is_control)),
            "Locale labels must be nonempty, single-line text"
        );
        catalog
    } else {
        BTreeMap::new()
    };
    let _ = LOCALE.set(Locale { russian, overrides });
    Ok(())
}

pub fn text(english: &'static str, russian: &'static str) -> &'static str {
    match LOCALE.get() {
        Some(locale) => locale
            .overrides
            .get(english)
            .map(String::as_str)
            .unwrap_or(if locale.russian { russian } else { english }),
        None => russian,
    }
}

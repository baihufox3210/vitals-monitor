//! Interface languages. The Traditional Chinese text in the source is the key; the other languages
//! are tables shared with the DMS plugin, which ships the same files.

use std::{
    collections::HashMap,
    env,
    fmt::Display,
    sync::{
        LazyLock,
        atomic::{AtomicUsize, Ordering},
    },
};

macro_rules! table {
    ($code:literal) => {
        (
            $code,
            include_str!(concat!("../dms/Vitals/i18n/", $code, ".json")),
        )
    };
}

const TABLES: [(&str, &str); 13] = [
    table!("en"),
    table!("zh_CN"),
    table!("ja"),
    table!("ko"),
    table!("es"),
    table!("fr"),
    table!("de"),
    table!("pt_BR"),
    table!("ru"),
    table!("it"),
    table!("pl"),
    table!("tr"),
    table!("vi"),
];

/// Every choice by its own name, in the order they are offered.
pub const LANGUAGES: [(&str, &str); 14] = [
    ("zh_TW", "繁體中文"),
    ("zh_CN", "简体中文"),
    ("en", "English"),
    ("ja", "日本語"),
    ("ko", "한국어"),
    ("es", "Español"),
    ("fr", "Français"),
    ("de", "Deutsch"),
    ("pt_BR", "Português (Brasil)"),
    ("ru", "Русский"),
    ("it", "Italiano"),
    ("pl", "Polski"),
    ("tr", "Türkçe"),
    ("vi", "Tiếng Việt"),
];

type Table = HashMap<String, String>;

static PARSED: LazyLock<Vec<Table>> = LazyLock::new(|| {
    TABLES
        .iter()
        .map(|(_, json)| serde_json::from_str(json).unwrap_or_default())
        .collect()
});

/// Index into [`TABLES`] plus one; zero is the language of the keys, which tests rely on.
static CURRENT: AtomicUsize = AtomicUsize::new(0);

fn index(code: &str) -> usize {
    TABLES
        .iter()
        .position(|(name, _)| *name == code)
        .map_or(0, |i| i + 1)
}

/// The language a POSIX locale name such as `pt_BR.UTF-8` asks for, if there is one.
fn of_locale(locale: &str) -> Option<&'static str> {
    let name = locale.split(['.', '@']).next().unwrap_or("");
    let (language, region) = name.split_once(['_', '-']).unwrap_or((name, ""));
    match language {
        "zh" if matches!(region, "TW" | "HK" | "MO") || region.starts_with("Hant") => Some("zh_TW"),
        "zh" => Some("zh_CN"),
        "pt" => Some("pt_BR"),
        "C" | "POSIX" => Some("en"),
        _ => LANGUAGES
            .iter()
            .map(|&(code, _)| code)
            .find(|&code| code == language),
    }
}

/// What the desktop's locale settings ask for, and English if that is not available.
fn system(var: impl Fn(&str) -> Option<String>) -> &'static str {
    let set = |name| var(name).filter(|value| !value.is_empty());
    let locale = set("LC_ALL")
        .or_else(|| set("LC_MESSAGES"))
        .or_else(|| set("LANG"))
        .unwrap_or_default();
    // A list of preferences, which gettext ignores in the C locale.
    let plain = matches!(locale.split('.').next(), Some("" | "C" | "POSIX"));
    set("LANGUAGE")
        .filter(|_| !plain)
        .and_then(|list| list.split(':').find_map(of_locale))
        .or_else(|| of_locale(&locale))
        .unwrap_or("en")
}

/// The code in effect for a saved preference; an empty or unknown one follows the system.
pub fn resolve(preference: &str) -> &'static str {
    LANGUAGES
        .iter()
        .map(|&(code, _)| code)
        .find(|&code| code == preference)
        .unwrap_or_else(|| system(|name| env::var(name).ok()))
}

/// Switches the language of everything translated from now on.
pub fn set(preference: &str) {
    CURRENT.store(index(resolve(preference)), Ordering::Relaxed);
}

fn lookup(language: usize, key: &'static str) -> &'static str {
    let Some(table) = language.checked_sub(1).and_then(|i| PARSED.get(i)) else {
        // A "context|" prefix only tells equal Chinese texts apart.
        return key.split_once('|').map_or(key, |(_, text)| text);
    };
    // English is the first table.
    table
        .get(key)
        .or_else(|| PARSED.first()?.get(key))
        .map_or(key, String::as_str)
}

pub fn tr(key: &'static str) -> &'static str {
    lookup(CURRENT.load(Ordering::Relaxed), key)
}

fn fill(text: &str, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let argument = rest.find('}').and_then(|close| {
            let value = args.get(rest[1..close].parse::<usize>().ok()?)?;
            Some((value, close))
        });
        match argument {
            Some((value, close)) => {
                out.push_str(&value.to_string());
                rest = &rest[close + 1..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// [`tr`] with `{0}`, `{1}`, … replaced, so that a translation may reorder them.
pub fn trf(key: &'static str, args: &[&dyn Display]) -> String {
    fill(tr(key), args)
}

#[cfg(test)]
mod tests {
    use super::{LANGUAGES, PARSED, TABLES, fill, index, lookup, system};

    #[test]
    fn every_language_has_a_complete_table() {
        assert_eq!(TABLES.len() + 1, LANGUAGES.len());
        assert!(
            LANGUAGES
                .iter()
                .all(|&(code, _)| code == "zh_TW" || index(code) > 0)
        );
        let english = &PARSED[0];
        assert!(!english.is_empty());
        let placeholders = |text: &str| {
            let mut found: Vec<_> = (0..8)
                .filter(|i| text.contains(&format!("{{{i}}}")))
                .collect();
            found.sort_unstable();
            found
        };
        for ((code, _), table) in TABLES.iter().zip(PARSED.iter()) {
            assert_eq!(table.len(), english.len(), "{code}");
            for (key, text) in table {
                assert!(english.contains_key(key), "{code}: unknown {key}");
                assert!(!text.is_empty(), "{code}: {key}");
                assert_eq!(placeholders(text), placeholders(key), "{code}: {key}");
            }
        }
    }

    /// A text added without its translations would silently stay in Chinese.
    #[test]
    fn every_translated_text_is_in_the_tables() {
        fn visit(dir: &std::path::Path, missing: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, missing);
                    continue;
                }
                if !path.extension().is_some_and(|e| e == "rs" || e == "qml") {
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                let source = source.split("#[cfg(test)]\nmod tests").next().unwrap();
                for call in ["tr(\"", "trf(\""] {
                    for rest in source.split(call).skip(1) {
                        let mut end = 0;
                        while rest.as_bytes()[end] != b'"' {
                            end += if rest.as_bytes()[end] == b'\\' { 2 } else { 1 };
                        }
                        let key: String =
                            serde_json::from_str(&format!("\"{}\"", &rest[..end])).unwrap();
                        let chinese = key.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
                        if chinese && !PARSED[0].contains_key(&key) {
                            missing.push(key);
                        }
                    }
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut missing = Vec::new();
        visit(&root.join("src"), &mut missing);
        visit(&root.join("dms"), &mut missing);
        assert_eq!(missing, Vec::<String>::new());
    }

    #[test]
    fn the_system_locale_picks_the_language() {
        let with = |vars: &[(&str, &str)]| {
            system(|name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).into())
            })
        };
        assert_eq!(with(&[("LANG", "zh_TW.UTF-8")]), "zh_TW");
        assert_eq!(with(&[("LANG", "zh_HK")]), "zh_TW");
        assert_eq!(with(&[("LANG", "zh_SG.UTF-8")]), "zh_CN");
        assert_eq!(with(&[("LANG", "de_AT.UTF-8@euro")]), "de");
        assert_eq!(with(&[("LANG", "pt_PT")]), "pt_BR");
        assert_eq!(with(&[("LANG", "sv_SE")]), "en");
        assert_eq!(with(&[]), "en");
        assert_eq!(with(&[("LANG", "en_US"), ("LC_MESSAGES", "ja_JP")]), "ja");
        assert_eq!(with(&[("LANG", "en_US"), ("LANGUAGE", "sv:fr:de")]), "fr");
        assert_eq!(with(&[("LANG", "C.UTF-8"), ("LANGUAGE", "fr")]), "en");
    }

    #[test]
    fn arguments_fill_their_places_in_any_order() {
        assert_eq!(fill("{1} of {0}", &[&"a", &2]), "2 of a");
        assert_eq!(fill("{0}{0} {x} {", &[&"{1}"]), "{1}{1} {x} {");
        assert_eq!(lookup(0, "指標"), "指標");
        assert_eq!(lookup(0, "HUD|遊戲"), "遊戲");
        assert_eq!(lookup(index("en"), "no such text"), "no such text");
    }
}

//! The texts of an alert in several languages, and which one a device gets.
//!
//! Languages are named by BCP 47 tags (`ur`, `pt-br`), kept in lower case.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::errors::AppError;

/// The most translations one alert may carry.
pub const MAX_TRANSLATIONS: usize = 20;
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_MESSAGE_CHARS: usize = 2000;
const MAX_TAG_LENGTH: usize = 35;

/// An alert's text in one more language.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Translation {
    pub title: String,
    pub message: String,
}

/// By language tag, as `normalize_tag` returns it.
pub type Translations = BTreeMap<String, Translation>;

/// The tag in lower case with `-` between its parts (`pt_BR`, as some
/// platforms write it, becomes `pt-br`). None if it is not a language tag:
/// two or three letters, then parts of 1 to 8 letters or digits.
pub fn normalize_tag(tag: &str) -> Option<String> {
    if tag.len() > MAX_TAG_LENGTH {
        return None;
    }
    let tag = tag.trim().to_ascii_lowercase().replace('_', "-");
    let mut parts = tag.split('-');
    let primary = parts.next()?;
    let valid = (2..=3).contains(&primary.len())
        && primary.bytes().all(|b| b.is_ascii_alphabetic())
        && parts
            .all(|p| (1..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()));
    valid.then_some(tag)
}

/// The same, for a tag an operator gave: a bad one is an error.
pub fn check_tag(tag: &str) -> Result<String, AppError> {
    normalize_tag(tag).ok_or_else(|| {
        AppError::Validation(format!(
            "'{}' is not a language tag such as ur or pt-BR",
            tag.chars().take(MAX_TAG_LENGTH).collect::<String>()
        ))
    })
}

/// Checks translations an operator gave and brings their tags into the form
/// they are stored in.
pub fn check_translations(given: Translations) -> Result<Translations, AppError> {
    if given.len() > MAX_TRANSLATIONS {
        return Err(AppError::Validation(format!(
            "an alert can have at most {MAX_TRANSLATIONS} translations"
        )));
    }
    let mut checked = Translations::new();
    for (tag, text) in given {
        let tag = check_tag(&tag)?;
        for (what, value, max) in [
            ("title", &text.title, MAX_TITLE_CHARS),
            ("message", &text.message, MAX_MESSAGE_CHARS),
        ] {
            if value.trim().is_empty() || value.chars().count() > max {
                return Err(AppError::Validation(format!(
                    "the {what} in '{tag}' must have 1 to {max} characters"
                )));
            }
        }
        if checked.insert(tag.clone(), text).is_some() {
            return Err(AppError::Validation(format!(
                "there are two translations for '{tag}'"
            )));
        }
    }
    Ok(checked)
}

fn primary(tag: &str) -> &str {
    tag.split('-').next().unwrap_or(tag)
}

/// Which translation suits a device that asked for `wanted` (a normalized
/// tag); None for the alert's main text, which is in `main`.
///
/// The tag is shortened from the right until something matches: `pt-br`,
/// then `pt`. After that any variant of the same language will do, because
/// `pt-br` helps a reader of `pt-pt` more than the main text in another
/// language. With no match at all, it is the main text.
pub fn choose<'a>(
    translations: &'a Translations,
    main: Option<&str>,
    wanted: &str,
) -> Option<&'a str> {
    let mut range = wanted;
    loop {
        if let Some((tag, _)) = translations.get_key_value(range) {
            return Some(tag);
        }
        if main == Some(range) {
            return None;
        }
        match range.rfind('-') {
            Some(at) => range = &range[..at],
            None => break,
        }
    }
    if main.is_some_and(|m| primary(m) == range) {
        return None;
    }
    translations
        .keys()
        .find(|tag| primary(tag) == range)
        .map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(tags: &[&str]) -> Translations {
        tags.iter()
            .map(|tag| {
                (
                    tag.to_string(),
                    Translation {
                        title: format!("title {tag}"),
                        message: "m".into(),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn tags_are_checked_and_put_in_one_form() {
        for (given, want) in [
            ("ur", "ur"),
            ("pt-BR", "pt-br"),
            ("pt_BR", "pt-br"),
            ("zh-Hant-TW", "zh-hant-tw"),
            ("SND", "snd"),
        ] {
            assert_eq!(normalize_tag(given).as_deref(), Some(want));
        }
        let long = "en-".repeat(20);
        for bad in [
            "", "e", "english", "u1", "en-", "-en", "en--us", "اردو", &long,
        ] {
            assert_eq!(normalize_tag(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_closest_text_is_chosen() {
        let t = texts(&["pt-br", "sd", "ur", "zh"]);
        for (wanted, want) in [
            ("ur", Some("ur")),
            ("ur-pk", Some("ur")),
            ("zh-hant-tw", Some("zh")),
            ("pt-br", Some("pt-br")),
            // another variant of the same language
            ("pt-pt", Some("pt-br")),
            ("pt", Some("pt-br")),
            // the main text's own language, and one nobody wrote
            ("en-gb", None),
            ("fr", None),
        ] {
            assert_eq!(choose(&t, Some("en"), wanted), want, "{wanted}");
        }
        // The main text in the same language beats a variant of it.
        assert_eq!(choose(&t, Some("pt-pt"), "pt"), None);
        assert_eq!(choose(&t, None, "fr"), None);
    }

    #[test]
    fn translations_are_checked() {
        assert_eq!(
            check_translations(texts(&["pt-BR", "UR"])).unwrap(),
            [("pt-br", "pt-BR"), ("ur", "UR")]
                .into_iter()
                .map(|(tag, given)| (tag.to_string(), texts(&[given])[given].clone()))
                .collect()
        );
        assert!(check_translations(Translations::new()).unwrap().is_empty());
        assert!(check_translations(texts(&["ur", "UR"])).is_err(), "twice");
        assert!(check_translations(texts(&["urdu!"])).is_err());
        let tags: Vec<String> = (0..=MAX_TRANSLATIONS).map(|i| format!("en-{i}")).collect();
        let tags: Vec<&str> = tags.iter().map(String::as_str).collect();
        assert!(check_translations(texts(&tags)).is_err(), "too many");
        assert!(check_translations(texts(&tags[1..])).is_ok());
        for (title, message) in [
            (" ".to_string(), "m".to_string()),
            ("t".into(), "".into()),
            ("t".repeat(MAX_TITLE_CHARS + 1), "m".into()),
            ("t".into(), "m".repeat(MAX_MESSAGE_CHARS + 1)),
        ] {
            let one = Translations::from([("ur".to_string(), Translation { title, message })]);
            assert!(check_translations(one).is_err());
        }
        // Characters, not bytes.
        let long = Translation {
            title: "ا".repeat(MAX_TITLE_CHARS),
            message: "ا".repeat(MAX_MESSAGE_CHARS),
        };
        assert!(check_translations(Translations::from([("ur".to_string(), long)])).is_ok());
    }
}

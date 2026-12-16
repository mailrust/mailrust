// SPDX-License-Identifier: AGPL-3.0-only
//! Interface translations.
//!
//! Strings are not written in templates, only keys. Language files live in
//! `locales/` and are baked into the binary, so adding a language means dropping in
//! one more JSON and rebuilding; no files next to the executable.
//!
//! The key decision: the template gets not a function but the ready dictionary of the current
//! language. Then the markup says `{{ t.compose }}`: short, and a typo
//! in the key shows at once as an empty spot, not as a call that failed at runtime.

use std::collections::HashMap;
use std::sync::OnceLock;

/// The default language, if nothing matched.
pub const FALLBACK: &str = "ru";

type Dictionary = HashMap<String, String>;

/// The product's languages: the code and the baked dictionary.
const SOURCES: [(&str, &str); 10] = [
    ("ru", include_str!("../locales/ru.json")),
    ("en", include_str!("../locales/en.json")),
    ("de", include_str!("../locales/de.json")),
    ("nl", include_str!("../locales/nl.json")),
    ("fr", include_str!("../locales/fr.json")),
    ("es", include_str!("../locales/es.json")),
    ("it", include_str!("../locales/it.json")),
    ("pl", include_str!("../locales/pl.json")),
    ("pt", include_str!("../locales/pt.json")),
    ("cs", include_str!("../locales/cs.json")),
];

/// Each language's own dictionary as baked, without words filled in from another: for tests
/// elsewhere that read what a language says, not what the interface would show.
#[cfg(test)]
pub(crate) fn baked() -> Vec<(&'static str, HashMap<String, String>)> {
    SOURCES.iter().map(|(code, raw)| (*code, serde_json::from_str(raw).unwrap())).collect()
}

fn parse(sources: impl Iterator<Item = (&'static str, String)>) -> HashMap<&'static str, Dictionary> {
    let mut map = HashMap::new();
    for (code, raw) in sources {
        match serde_json::from_str::<Dictionary>(&raw) {
            Ok(dict) => {
                map.insert(code, dict);
            }
            // A broken language file must not bring down the mail client:
            // the language simply will not be available.
            Err(e) => tracing::error!("language file {code} not parsed: {e}"),
        }
    }
    map
}

/// All known dictionaries. In production they are parsed once on first access;
/// in development mode they are reread from disk, so a string edit shows up on
/// a page reload.
fn dictionaries() -> std::borrow::Cow<'static, HashMap<&'static str, Dictionary>> {
    use std::borrow::Cow;

    if crate::dev::dir().is_some() {
        let fresh = parse(SOURCES.iter().map(|(code, baked)| {
            let raw = crate::dev::read(&format!("locales/{code}.json"))
                .unwrap_or_else(|| baked.to_string());
            (*code, raw)
        }));
        return Cow::Owned(fresh);
    }

    static CELL: OnceLock<HashMap<&'static str, Dictionary>> = OnceLock::new();
    Cow::Borrowed(
        CELL.get_or_init(|| parse(SOURCES.iter().map(|(code, raw)| (*code, raw.to_string())))),
    )
}

tokio::task_local! {
    static LOCALE: &'static str;
}

/// Runs a request handler in the person's language.
///
/// The language is needed not only by templates. An invitation email, a read
/// receipt, the explanation of a refusal are assembled by code deep inside the handler,
/// and pulling the dictionary there through every function would mean one day forgetting
/// and writing a word right in the code. That has happened: the Russian "Read:" went out
/// to English-speaking recipients.
pub async fn scope<F: std::future::Future>(locale: &'static str, work: F) -> F::Output {
    LOCALE.scope(locale, work).await
}

/// The current request's language. Outside a request (background work), the default language.
pub fn here() -> &'static str {
    LOCALE.try_with(|locale| *locale).unwrap_or(FALLBACK)
}

/// A word in the current request's language.
pub fn word(key: &str) -> String {
    dictionary(here()).get(key).cloned().unwrap_or_default()
}

/// The list of available languages, for the switcher in the settings.
pub fn available() -> Vec<(&'static str, String)> {
    let mut list: Vec<_> = dictionaries()
        .iter()
        .map(|(code, dict)| {
            (
                *code,
                dict.get("locale_name")
                    .cloned()
                    .unwrap_or_else(|| code.to_string()),
            )
        })
        .collect();
    list.sort_by(|a, b| a.0.cmp(b.0));
    list
}

/// The dictionary for the requested language.
///
/// Missing keys are filled in from the default language: a translation lagging
/// a couple of strings behind must not leave holes in the interface.
pub fn dictionary(locale: &str) -> Dictionary {
    let plain = plain_dictionary(locale);
    let Some(brand) = crate::hosting::brand() else {
        return plain;
    };
    // With a host's brand every word is renamed once per language, not on every page.
    if crate::dev::dir().is_none()
        && let Ok(cache) = BRANDED.lock()
        && let Some(done) = cache.as_ref().and_then(|all| all.get(locale))
    {
        return done.clone();
    }
    let mut dict: Dictionary = if brand.name.is_empty() {
        plain
    } else {
        // The words of the Brand section itself talk about mailrust: "instead of
        // mailrust", "back to mailrust". Renamed, they would say nothing.
        plain.into_iter().map(|(key, value)| {
            let value = if key.starts_with("brand_") { value } else { crate::hosting::rename(&value, &brand.name) };
            (key, value)
        }).collect()
    };
    // What the page head and the logo need: the dictionary goes to every template,
    // so this is the one road to all of them.
    // The keys start with `skin_`, which no dictionary uses: a key of the dictionary
    // with the same name would be overwritten, or would pass for a brand where there
    // is none ("brand_logo" is the word "Logo" of the admin console).
    dict.insert("skin_on".into(), "1".into());
    dict.insert("skin_css".into(), brand.css());
    dict.insert("skin_logo".into(), crate::hosting::logo_url(&brand));
    dict.insert("skin_named".into(), if brand.name.is_empty() { String::new() } else { "1".into() });
    dict.insert("skin_logo_only".into(), if brand.logo_only && !brand.logo.is_empty() { "1".into() } else { String::new() });
    if let Ok(mut cache) = BRANDED.lock() {
        cache.get_or_insert_with(HashMap::new).insert(locale.to_string(), dict.clone());
    }
    dict
}

/// Dictionaries with the host's brand, by language.
static BRANDED: std::sync::Mutex<Option<HashMap<String, Dictionary>>> = std::sync::Mutex::new(None);

/// The brand changed: the renamed dictionaries are stale.
pub fn forget_brand() {
    if let Ok(mut cache) = BRANDED.lock() {
        *cache = None;
    }
}

fn plain_dictionary(locale: &str) -> Dictionary {
    let all = dictionaries();
    // A missing word is taken from the language the person most likely reads after their own:
    // English for everyone but Russian, which is the default.
    let filler = if all.contains_key(locale) && locale != FALLBACK { "en" } else { FALLBACK };
    let base = all.get(filler).cloned().unwrap_or_default();

    match all.get(locale) {
        Some(dict) if locale != filler => {
            let mut merged = base;
            for (key, value) in dict {
                merged.insert(key.clone(), value.clone());
            }
            merged
        }
        Some(dict) => dict.clone(),
        None => base,
    }
}

/// Picks the language from the `Accept-Language` header.
///
/// The parsing is deliberately simple: we take the codes in order and return the first known one.
/// The `q=` weights are ignored: browsers send the list in descending order anyway, and
/// a full parse would improve nothing here.
pub fn pick_from_header(header: Option<&str>) -> &'static str {
    let all = dictionaries();
    let Some(header) = header else { return FALLBACK };

    for chunk in header.split(',') {
        let tag = chunk.split(';').next().unwrap_or("").trim().to_lowercase();
        if tag.is_empty() {
            continue;
        }
        // First the exact match (`ru-RU`), then the base language (`ru`).
        if let Some((code, _)) = all.get_key_value(tag.as_str()) {
            return *code;
        }
        let base = tag.split('-').next().unwrap_or("");
        if let Some((code, _)) = all.get_key_value(base) {
            return *code;
        }
    }

    FALLBACK
}

/// Which word form a number asks for in a language.
///
/// The dictionaries have three forms: one, few and many. Russian uses all three and looks at
/// the last two digits (21 письмо, 22 письма, 25 писем). Polish has the same "few", but its
/// singular is only exactly one (21 wiadomości). Czech counts 2 to 4 as "few" without looking
/// at the tens. French and Brazilian Portuguese take the singular for zero too (0 message).
/// The other languages have two forms, and the singular is only one.
pub fn plural_form(locale: &str, count: i64) -> &'static str {
    let n = count.unsigned_abs();
    let few = |n: u64| matches!(n % 10, 2..=4) && !(12..=14).contains(&(n % 100));

    match locale {
        "ru" => match (n % 10, n % 100) {
            (1, tail) if tail != 11 => "one",
            _ if few(n) => "few",
            _ => "many",
        },
        "pl" if n == 1 => "one",
        "pl" if few(n) => "few",
        "cs" if n == 1 => "one",
        "cs" if (2..=4).contains(&n) => "few",
        "fr" | "pt" if n <= 1 => "one",
        "pl" | "cs" | "fr" | "pt" => "many",
        _ if n == 1 => "one",
        _ => "many",
    }
}

/// The language a dictionary is in, by its own `locale_code`.
pub fn code_of(dict: &Dictionary) -> &str {
    dict.get("locale_code").map(String::as_str).unwrap_or(FALLBACK)
}

/// How a language writes numbers: the thousands separator and the decimal mark.
///
/// Russian, Polish, Czech and French part thousands with a space that does not wrap (French
/// with the narrow one), German, Dutch, Spanish, Italian and Portuguese with a dot; all of them
/// write the fraction after a comma. English is the other way round: 1,234.5.
pub fn number_marks(locale: &str) -> (char, char) {
    match locale {
        "en" => (',', '.'),
        "ru" | "pl" | "cs" => ('\u{a0}', ','),
        "fr" => ('\u{202f}', ','),
        _ => ('.', ','),
    }
}

/// The language's name in English: the AI assistant is told in it which language to answer in.
pub fn english_name(locale: &str) -> &'static str {
    match locale {
        "ru" => "Russian",
        "de" => "German",
        "nl" => "Dutch",
        "fr" => "French",
        "es" => "Spanish",
        "it" => "Italian",
        "pl" => "Polish",
        "pt" => "Brazilian Portuguese",
        "cs" => "Czech",
        _ => "English",
    }
}

/// A number with a word in the right form: "1 message", "21 messages".
///
/// Each language has its own rule, see `plural_form`. While the rule was shared, the English
/// interface wrote "21 message" and "91 message": in Russian twenty-one
/// takes the singular, in English it does not.
pub fn plural(dict: &Dictionary, base: &str, count: i64) -> String {
    let form = plural_form(code_of(dict), count);

    let word = dict
        .get(&format!("{base}_{form}"))
        .or_else(|| dict.get(&format!("{base}_many")))
        .cloned()
        .unwrap_or_default();

    format!("{count} {word}")
}

/// Full month names in a form fit for a date: "7 August".
/// In Russian this is the genitive case, hence a separate list rather than
/// one glued together from the abbreviated names.
pub fn months_full(dict: &Dictionary) -> Vec<String> {
    split_list(dict, "months_full")
}

/// A list of names from one dictionary string: months, weekdays.
pub fn split_names(dict: &Dictionary, key: &str) -> Vec<String> {
    split_list(dict, key)
}

fn split_list(dict: &Dictionary, key: &str) -> Vec<String> {
    dict.get(key)
        .map(|s| s.split(',').map(|m| m.trim().to_string()).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(code: &str) -> Dictionary {
        let mut d = Dictionary::new();
        d.insert("locale_code".into(), code.into());
        if code == "ru" {
            d.insert("count_messages_one".into(), "письмо".into());
            d.insert("count_messages_few".into(), "письма".into());
            d.insert("count_messages_many".into(), "писем".into());
        } else {
            d.insert("count_messages_one".into(), "message".into());
            d.insert("count_messages_few".into(), "messages".into());
            d.insert("count_messages_many".into(), "messages".into());
        }
        d
    }

    /// The brand adds its own keys to every dictionary: a word of the same name would
    /// be lost, or would pass for a brand where there is none.
    #[test]
    fn no_word_is_named_like_a_brand_key() {
        for (locale, _) in SOURCES {
            let taken: Vec<_> = plain_dictionary(locale).into_keys().filter(|k| k.starts_with("skin_")).collect();
            assert!(taken.is_empty(), "{locale}: {taken:?}");
        }
    }

    #[test]
    fn russian_has_three_forms() {
        let d = words("ru");
        assert_eq!(plural(&d, "count_messages", 1), "1 письмо");
        assert_eq!(plural(&d, "count_messages", 2), "2 письма");
        assert_eq!(plural(&d, "count_messages", 5), "5 писем");
        assert_eq!(plural(&d, "count_messages", 11), "11 писем");
        assert_eq!(plural(&d, "count_messages", 21), "21 письмо");
        assert_eq!(plural(&d, "count_messages", 112), "112 писем");
        assert_eq!(plural(&d, "count_messages", 0), "0 писем");
    }

    /// In English the singular is only exactly one: "21 message"
    /// and "91 message" were a mistake of the rule shared with Russian.
    #[test]
    fn english_singular_is_exactly_one() {
        let d = words("en");
        assert_eq!(plural(&d, "count_messages", 1), "1 message");
        assert_eq!(plural(&d, "count_messages", 0), "0 messages");
        assert_eq!(plural(&d, "count_messages", 2), "2 messages");
        assert_eq!(plural(&d, "count_messages", 21), "21 messages");
        assert_eq!(plural(&d, "count_messages", 91), "91 messages");
        assert_eq!(plural(&d, "count_messages", 101), "101 messages");
    }

    /// The places a string fills in: `{n}` and `{{name|fallback}}`, without the fallback,
    /// which every language words its own way.
    fn holes(text: &str) -> Vec<String> {
        let mut found = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find('{') {
            let tail = &rest[start..];
            let (hole, used) = if let Some(inner) = tail.strip_prefix("{{") {
                match inner.find("}}") {
                    Some(end) if !inner[..end].contains('{') => (format!("{{{{{}}}}}", inner[..end].split('|').next().unwrap_or("")), end + 4),
                    _ => (String::new(), 1),
                }
            } else {
                match tail[1..].find('}') {
                    Some(end) if !tail[1..1 + end].is_empty() && tail[1..1 + end].chars().all(|c| c.is_ascii_lowercase() || c == '_') => (tail[..end + 2].to_string(), end + 2),
                    _ => (String::new(), 1),
                }
            };
            if !hole.is_empty() {
                found.push(hole);
            }
            rest = &tail[used..];
        }
        found.sort();
        found
    }

    /// Every language must know every word, and fill in the same places: a key forgotten
    /// in one of them silently shows text in a foreign language, a lost `{n}` shows
    /// a sentence without its number.
    #[test]
    fn every_language_has_every_word_and_hole() {
        let en: Dictionary = serde_json::from_str(include_str!("../locales/en.json")).unwrap();
        for (code, raw) in SOURCES {
            let dict: Dictionary = serde_json::from_str(raw).unwrap_or_else(|e| panic!("{code}: {e}"));
            assert_eq!(dict.get("locale_code").map(String::as_str), Some(code), "{code}: locale_code");

            let mut missing: Vec<&String> = en.keys().filter(|k| !dict.contains_key(*k)).collect();
            let mut extra: Vec<&String> = dict.keys().filter(|k| !en.contains_key(*k)).collect();
            missing.sort();
            extra.sort();
            assert!(missing.is_empty(), "missing in {code}: {missing:?}");
            assert!(extra.is_empty(), "only in {code}: {extra:?}");

            // Russian names the email variables its own way ({{имя}}), and the code knows both
            // sets; every other language writes the English names, the only others it knows.
            if code == "ru" {
                continue;
            }
            let mut wrong: Vec<&String> = en.keys().filter(|k| holes(&en[*k]) != holes(&dict[*k])).collect();
            wrong.sort();
            assert!(wrong.is_empty(), "{code} fills in other places than English: {wrong:?}");
        }
        assert_eq!(available().len(), SOURCES.len(), "a language file did not parse");
    }

    #[test]
    fn holes_ignore_the_fallback() {
        assert_eq!(holes("Hi, {{name|friend}}! {n} new"), vec!["{n}".to_string(), "{{name}}".to_string()]);
        assert_eq!(holes("{{{name|x}}}"), holes("{{{name|y}}}"));
        assert!(holes("{ not a hole }").is_empty());
    }

    /// Polish takes "few" by the last digit but not in the teens, and the singular only
    /// for exactly one; Czech takes "few" for 2 to 4 only; French and Portuguese put zero
    /// in the singular; German counts like English.
    #[test]
    fn each_language_picks_its_word_form() {
        let cases = [
            ("pl", [(0, "many"), (1, "one"), (2, "few"), (5, "many"), (12, "many"), (21, "many"), (22, "few"), (104, "few"), (112, "many")]),
            ("cs", [(0, "many"), (1, "one"), (2, "few"), (4, "few"), (5, "many"), (12, "many"), (21, "many"), (22, "many"), (104, "many")]),
            ("fr", [(0, "one"), (1, "one"), (2, "many"), (5, "many"), (12, "many"), (21, "many"), (22, "many"), (101, "many"), (-1, "one")]),
            ("pt", [(0, "one"), (1, "one"), (2, "many"), (5, "many"), (12, "many"), (21, "many"), (22, "many"), (101, "many"), (-1, "one")]),
            ("de", [(0, "many"), (1, "one"), (2, "many"), (5, "many"), (12, "many"), (21, "many"), (22, "many"), (101, "many"), (-1, "one")]),
        ];
        for (code, list) in cases {
            for (n, form) in list {
                assert_eq!(plural_form(code, n), form, "{code} {n}");
            }
        }
    }

    /// A browser in one of the languages gets it, regional variants included.
    #[test]
    fn header_picks_every_language() {
        assert_eq!(pick_from_header(Some("de-AT,de;q=0.9")), "de");
        assert_eq!(pick_from_header(Some("pt-BR")), "pt");
        assert_eq!(pick_from_header(Some("cs")), "cs");
        assert_eq!(pick_from_header(Some("ja,nl;q=0.5")), "nl");
        assert_eq!(pick_from_header(Some("ja")), FALLBACK);
    }
}

/// A refusal explained to the person: "a label must have a name".
///
/// It differs from other errors in that its text is not for the log but for
/// the screen, and so it lives in the dictionary, not in the code. The error itself carries
/// only the key; the word is filled in in the language of whoever it is shown to.
#[derive(Debug)]
pub struct Told(pub &'static str);

/// Builds such a refusal: `ensure!(!name.is_empty(), told("told_label_name"))`.
pub fn told(key: &'static str) -> Told {
    Told(key)
}

impl Told {
    /// The text in the current request's language.
    pub fn text(&self) -> String {
        word(self.0)
    }
}

impl std::fmt::Display for Told {
    /// In the log and in the chain of explanations, in the default language: the log
    /// is read by the server owner, not by whoever pressed the button.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match dictionary(FALLBACK).get(self.0) {
            Some(text) => f.write_str(text),
            None => f.write_str(self.0),
        }
    }
}

impl std::error::Error for Told {}

/// A number with a word in the right form, in the current request's language: "5 folders".
pub fn count(key: &str, n: i64) -> String {
    plural(&dictionary(here()), key, n)
}

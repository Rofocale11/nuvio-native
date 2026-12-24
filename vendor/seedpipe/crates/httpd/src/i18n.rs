//! English is the source text for the console and API. Translate pages, live
//! updates and problem details on the way out, keeping shared snapshots in
//! English. Each requested language builds its own lookup table once.
//!
//! Catalogs map English to translated text. A key with holes is a
//! pattern: `{}` captures any text, `{n}` a number or clock (`12`, `1.5`,
//! `~12:34`), `{b}` a size (`1.5 GiB`). The translation puts captures back as
//! `{0}`, `{1}`, …, as `{0t}` translated by the table, or as the plural form
//! for its number, `{0:файл|файла|файлов}`. A text node or attribute that
//! matches no key whole is tried again part by part between ` · `
//! separators. Markup inside `translate="no"` (torrent and file names) is
//! left alone.

use std::{borrow::Cow, sync::OnceLock};

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderValue, header},
    middleware::Next,
    response::Response,
};

mod be;
mod fr;
mod ru;
mod uk;
mod zh;

/// The languages the console and the API speak.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lang {
    #[default]
    En,
    Ru,
    Uk,
    Be,
    Fr,
    Zh,
}

/// The console's language choice, which wins over `Accept-Language`.
pub const LANG_COOKIE: &str = "seedpipe_lang";

impl Lang {
    pub(crate) const ALL: &[Self] = &[Self::En, Self::Ru, Self::Uk, Self::Be, Self::Fr, Self::Zh];

    #[cfg(feature = "web-ui")]
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::Ru => "Русский",
            Self::Uk => "Українська",
            Self::Be => "Беларуская",
            Self::Fr => "Français",
            Self::Zh => "简体中文",
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Ru => "ru",
            Self::Uk => "uk",
            Self::Be => "be",
            Self::Fr => "fr",
            Self::Zh => "zh-Hans",
        }
    }

    /// A language tag (`ru`, `ru-RU`, `en-GB`) this server speaks.
    pub fn from_tag(tag: &str) -> Option<Self> {
        let mut parts = tag.trim().split(['-', '_']);
        let primary = parts.next().unwrap_or_default();
        if primary.eq_ignore_ascii_case("zh") {
            // An explicit script wins over the region. Only Simplified Chinese ships.
            let subtag = parts.next().unwrap_or_default();
            return (subtag.is_empty()
                || ["Hans", "CN", "SG"]
                    .iter()
                    .any(|tag| subtag.eq_ignore_ascii_case(tag)))
            .then_some(Self::Zh);
        }
        Self::ALL
            .iter()
            .copied()
            .find(|lang| primary.eq_ignore_ascii_case(lang.code()))
    }

    /// The language a request asks for: the console's cookie, else the
    /// best-liked language of `Accept-Language` this server speaks, else English.
    pub fn of(headers: &HeaderMap) -> Self {
        Self::cookie(headers).unwrap_or_else(|| Self::accepted(headers))
    }

    /// The language the console's cookie names, if any.
    pub fn cookie(headers: &HeaderMap) -> Option<Self> {
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .find_map(|pair| {
                let (name, value) = pair.trim().split_once('=')?;
                (name == LANG_COOKIE)
                    .then(|| Self::from_tag(value))
                    .flatten()
            })
    }

    /// The best-liked language of `Accept-Language` this server speaks; the
    /// earlier of equal weights; English without one.
    pub fn accepted(headers: &HeaderMap) -> Self {
        let mut best: Option<(Self, f32)> = None;
        for value in headers
            .get_all(header::ACCEPT_LANGUAGE)
            .iter()
            .filter_map(|value| value.to_str().ok())
        {
            for range in value.split(',') {
                let mut parts = range.split(';');
                let Some(lang) = parts.next().and_then(Self::from_tag) else {
                    continue;
                };
                let weight = parts
                    .find_map(|param| param.trim().strip_prefix("q="))
                    .map_or(Some(1.0), |q| q.trim().parse::<f32>().ok())
                    .unwrap_or(0.0);
                if weight > 0.0 && best.is_none_or(|(_, w)| weight > w) {
                    best = Some((lang, weight));
                }
            }
        }
        best.map_or(Self::En, |(lang, _)| lang)
    }
}

/// What a pattern's hole captures.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hole {
    /// Any text.
    Text,
    /// A number or clock: digits with `.,:~≥`.
    Number,
    /// A size: a number and a unit (`512 B`, `1.5 GiB`).
    Size,
}

impl Hole {
    fn admits(self, capture: &str) -> bool {
        let number = |text: &str| {
            text.bytes().any(|b| b.is_ascii_digit())
                && text
                    .chars()
                    .all(|c| c.is_ascii_digit() || ".,:~≥ ".contains(c))
        };
        match self {
            Self::Text => true,
            Self::Number => number(capture),
            Self::Size => capture.split_once(' ').is_some_and(|(value, unit)| {
                number(value) && ["B", "KiB", "MiB", "GiB", "TiB"].contains(&unit)
            }),
        }
    }
}

/// A pattern: the literals around its holes, the holes, and the translation.
struct Pattern {
    literals: Vec<&'static str>,
    holes: Vec<Hole>,
    translation: &'static str,
}

impl Pattern {
    /// `en` split at its holes, if it has any.
    fn parse(en: &'static str, translation: &'static str) -> Option<Self> {
        let mut literals = Vec::new();
        let mut holes = Vec::new();
        let mut rest = en;
        loop {
            let found = ["{}", "{n}", "{b}"]
                .iter()
                .filter_map(|hole| rest.find(hole).map(|at| (at, *hole)))
                .min_by_key(|(at, _)| *at);
            let Some((at, hole)) = found else {
                literals.push(rest);
                break;
            };
            literals.push(&rest[..at]);
            holes.push(match hole {
                "{n}" => Hole::Number,
                "{b}" => Hole::Size,
                _ => Hole::Text,
            });
            rest = &rest[at + hole.len()..];
        }
        (!holes.is_empty()).then_some(Self {
            literals,
            holes,
            translation,
        })
    }
}

/// The table, keys sorted for lookup; patterns in their written order.
struct Table {
    exact: Vec<(&'static str, &'static str)>,
    patterns: Vec<Pattern>,
}

/// Keep the API-only build free of console strings.
fn entries(lang: Lang) -> impl Iterator<Item = &'static (&'static str, &'static str)> {
    let api: &[(&str, &str)] = match lang {
        Lang::En => &[],
        Lang::Ru => ru::API,
        Lang::Uk => uk::API,
        Lang::Be => be::API,
        Lang::Fr => fr::API,
        Lang::Zh => zh::API,
    };
    #[cfg(feature = "web-ui")]
    let ui: &[(&str, &str)] = match lang {
        Lang::En => &[],
        Lang::Ru => ru::UI,
        Lang::Uk => uk::UI,
        Lang::Be => be::UI,
        Lang::Fr => fr::UI,
        Lang::Zh => zh::UI,
    };
    #[cfg(not(feature = "web-ui"))]
    let ui = &[];
    api.iter().chain(ui)
}

fn table(lang: Lang) -> &'static Table {
    static TABLES: [OnceLock<Table>; Lang::ALL.len()] =
        [const { OnceLock::new() }; Lang::ALL.len()];
    TABLES[lang as usize].get_or_init(|| {
        let mut exact = Vec::new();
        let mut patterns = Vec::new();
        for &(en, translation) in entries(lang) {
            match Pattern::parse(en, translation) {
                Some(pattern) => patterns.push(pattern),
                None => exact.push((en, translation)),
            }
        }
        exact.sort_unstable_by_key(|(en, _)| *en);
        Table { exact, patterns }
    })
}

/// The translation for `text` matched whole, with no pattern.
fn exact(lang: Lang, text: &str) -> Option<&'static str> {
    let exact = &table(lang).exact;
    exact
        .binary_search_by_key(&text, |(en, _)| en)
        .ok()
        .map(|at| exact[at].1)
}

/// The translation for `text` (trimmed, single-spaced): a key, a pattern, or
/// ` · `-separated parts of which at least one translates.
fn phrase(lang: Lang, text: &str) -> Option<String> {
    // A part that a separator joins to markup beside it.
    if let Some(rest) = text.strip_prefix("· ") {
        return phrase(lang, rest).map(|translation| format!("· {translation}"));
    }
    if let Some(rest) = text.strip_suffix(" ·") {
        return phrase(lang, rest).map(|translation| format!("{translation} ·"));
    }
    whole(lang, text).or_else(|| {
        if !text.contains(" · ") {
            return None;
        }
        let mut changed = false;
        let parts: Vec<Cow<str>> = text
            .split(" · ")
            .map(|part| match whole(lang, part) {
                Some(translation) => {
                    changed = true;
                    Cow::Owned(translation)
                }
                None => Cow::Borrowed(part),
            })
            .collect();
        changed.then(|| parts.join(" · "))
    })
}

/// A key or a pattern that matches all of `text`.
fn whole(lang: Lang, text: &str) -> Option<String> {
    if let Some(translation) = exact(lang, text) {
        return Some(translation.to_owned());
    }
    table(lang).patterns.iter().find_map(|pattern| {
        captures(text, pattern).map(|caps| fill(lang, pattern.translation, &caps))
    })
}

/// What the `{}` of a pattern split at them (`parts`) capture in `text`:
/// each capture is non-empty and the earliest that lets the rest match.
/// Holes are never adjacent in the table.
fn captures<'a>(text: &'a str, pattern: &Pattern) -> Option<Vec<&'a str>> {
    let (first, rest) = pattern.literals.split_first()?;
    let (last, middle) = rest.split_last()?;
    let mut at = first.len();
    if !text.starts_with(first) || !text.ends_with(last) || text.len() < first.len() + last.len() {
        return None;
    }
    let end = text.len() - last.len();
    let mut caps = Vec::with_capacity(rest.len());
    for literal in middle {
        // A capture holds at least one character.
        let from = at + text.get(at..end)?.chars().next()?.len_utf8();
        let found = from + text.get(from..end)?.find(literal)?;
        caps.push(&text[at..found]);
        at = found + literal.len();
    }
    let last_capture = text.get(at..end).filter(|cap| !cap.is_empty())?;
    caps.push(last_capture);
    // Text with separators is matched part by part instead ([`phrase`]).
    caps.iter()
        .zip(&pattern.holes)
        .all(|(cap, hole)| !cap.contains(" · ") && hole.admits(cap))
        .then_some(caps)
}

/// Fill a translated template with captures and plural forms. A `{0t}` capture
/// uses the same language's catalog when it has a matching entry.
fn fill(lang: Lang, translation: &str, caps: &[&str]) -> String {
    let mut out = String::with_capacity(translation.len() + 16);
    let mut rest = translation;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('}').map(|close| open + close) else {
            break;
        };
        let inner = &rest[open + 1..close];
        let (index, forms) = inner.split_once(':').unwrap_or((inner, ""));
        let (index, translated) = match index.strip_suffix('t') {
            Some(index) => (index, true),
            None => (index, false),
        };
        match index
            .parse::<usize>()
            .ok()
            .and_then(|index| caps.get(index))
        {
            Some(cap) if !forms.is_empty() => out.push_str(plural(lang, cap, forms)),
            Some(cap) => match translated.then(|| phrase(lang, cap)).flatten() {
                Some(translation) => out.push_str(&translation),
                None => out.push_str(cap),
            },
            None => out.push_str(&rest[open..=close]),
        }
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Select a form from a pipe-separated list using the leading count.
fn plural<'a>(lang: Lang, number: &str, forms: &'a str) -> &'a str {
    let digits = number.trim().trim_start_matches(['~', '≥', ' ']);
    let whole_len = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let fraction = digits[whole_len..].starts_with(['.', ',']);
    let n = digits[..whole_len].parse::<u64>().unwrap_or(0);
    let index = match lang {
        Lang::En => usize::from(n != 1 || fraction),
        Lang::Fr => usize::from(n >= 2),
        Lang::Zh => 0,
        Lang::Ru | Lang::Uk | Lang::Be => slavic_form(n, fraction),
    };
    forms.split('|').nth(index).unwrap_or_default()
}

/// These East Slavic catalogs use one, few and many. Fractions use the second form.
fn slavic_form(n: u64, fraction: bool) -> usize {
    if fraction {
        return 1;
    }
    match (n % 10, n % 100) {
        (1, 11) => 2,
        (1, _) => 0,
        (2..=4, 12..=14) => 2,
        (2..=4, _) => 1,
        _ => 2,
    }
}

/// `text` in the requested language, its surrounding whitespace kept, if the table knows it.
pub fn text(lang: Lang, text: &str) -> Option<String> {
    if !text.chars().any(char::is_alphabetic) {
        return None;
    }
    let trimmed = text.trim();
    let lead = &text[..text.len() - text.trim_start().len()];
    let trail = &text[text.trim_end().len()..];
    let mut key: Cow<str> = if trimmed.contains(['\n', '\t', '\r']) || trimmed.contains("  ") {
        Cow::Owned(trimmed.split_whitespace().collect::<Vec<_>>().join(" "))
    } else {
        Cow::Borrowed(trimmed)
    };
    // The console escapes apostrophes in HTML; the table has them plain.
    if key.contains("&#39;") {
        key = Cow::Owned(key.replace("&#39;", "'"));
    }
    phrase(lang, &key).map(|translation| format!("{lead}{translation}{trail}"))
}

/// Console pages and their live updates; with the console only.
#[cfg(feature = "web-ui")]
mod page {
    use super::{Lang, exact};

    /// Elements with no end tag.
    const VOID: [&str; 14] = [
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source",
        "track", "wbr", "!doctype",
    ];
    /// Attributes whose value is text for people.
    const TEXT_ATTRIBUTES: [&str; 5] = ["aria-label", "title", "placeholder", "alt", "data-all"];

    /// An HTML page or fragment in the requested language: text, the attributes people read, and
    /// the quoted strings of Datastar expressions the table knows whole. Raw text
    /// (`script`, `style`, `textarea`) and `translate="no"` subtrees are kept.
    pub fn html(lang: Lang, src: &str) -> String {
        let mut out = String::with_capacity(src.len() + src.len() / 4);
        // Open elements inside a translate="no" one, itself counted.
        let mut kept = 0_u32;
        let mut at = 0;
        while let Some(offset) = src[at..].find('<') {
            let lt = at + offset;
            push_text(lang, &mut out, &src[at..lt], kept > 0);
            if src[lt..].starts_with("<!--") {
                let end = src[lt..].find("-->").map_or(src.len(), |end| lt + end + 3);
                out.push_str(&src[lt..end]);
                at = end;
                continue;
            }
            let Some(end) = tag_end(src, lt) else {
                out.push_str(&src[lt..]);
                return out;
            };
            let tag = &src[lt..end];
            at = end;
            if tag.starts_with("</") {
                kept = kept.saturating_sub(1);
                out.push_str(tag);
                continue;
            }
            let name_end = tag[1..]
                .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
                .map_or(tag.len(), |i| i + 1);
            let name = tag[1..name_end].to_ascii_lowercase();
            let closed = tag.ends_with("/>") || VOID.contains(&name.as_str());
            if kept > 0 {
                kept += u32::from(!closed);
                out.push_str(tag);
            } else if tag.contains(r#" translate="no""#) {
                kept = u32::from(!closed);
                out.push_str(tag);
            } else {
                attributes(lang, &mut out, tag, name_end, &name);
            }
            // Raw text runs to its end tag.
            if matches!(name.as_str(), "script" | "style" | "textarea" | "title") {
                let close = format!("</{name}");
                let end = src[at..]
                    .to_ascii_lowercase()
                    .find(&close)
                    .map_or(src.len(), |end| at + end);
                let inner = &src[at..end];
                // A page's title is translated only whole: it may be a torrent's name.
                match exact(lang, inner.trim()).filter(|_| name == "title" && kept == 0) {
                    Some(translation) => out.push_str(translation),
                    None => out.push_str(inner),
                }
                at = end;
            }
        }
        push_text(lang, &mut out, &src[at..], kept > 0);
        out
    }

    /// Where the tag that starts at `lt` ends (after its `>`), quotes skipped.
    fn tag_end(src: &str, lt: usize) -> Option<usize> {
        let mut quote = None;
        for (i, c) in src[lt + 1..].char_indices() {
            match (quote, c) {
                (None, '"' | '\'') => quote = Some(c),
                (Some(q), c) if c == q => quote = None,
                (None, '>') => return Some(lt + 1 + i + 1),
                _ => {}
            }
        }
        None
    }

    fn push_text(lang: Lang, out: &mut String, text: &str, kept: bool) {
        match (!kept).then(|| translated(lang, text)).flatten() {
            Some(translation) => out.push_str(&translation),
            None => out.push_str(text),
        }
    }

    /// [`text`], noting in tests what had words and stayed English.
    fn translated(lang: Lang, text: &str) -> Option<String> {
        let translation = super::text(lang, text);
        #[cfg(test)]
        if translation.is_none() {
            MISSED.with_borrow_mut(|missed| missed.push(text.trim().to_owned()));
        }
        translation
    }

    #[cfg(test)]
    thread_local! {
        static MISSED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// The text of `html` that [`html`] leaves English, but for `allowed` words
    /// (names, units, commands) and anything without a word of three letters.
    #[cfg(test)]
    pub fn untranslated(html: &str, allowed: &[&str]) -> Vec<String> {
        MISSED.with_borrow_mut(Vec::clear);
        for &lang in Lang::ALL {
            if lang != Lang::En {
                let _ = self::html(lang, html);
            }
        }
        let mut missed = MISSED.with_borrow_mut(std::mem::take);
        missed.retain(|text| {
            let mut rest = text.clone();
            for word in allowed {
                rest = rest.replace(word, " ");
            }
            rest.split(|c: char| c.is_whitespace() || ".,:;()".contains(c))
                .any(|word| word.len() >= 3 && word.chars().all(|c| c.is_ascii_alphabetic()))
        });
        missed.sort();
        missed.dedup();
        missed
    }

    /// Write `tag` with its attributes translated.
    fn attributes(lang: Lang, out: &mut String, tag: &str, name_end: usize, element: &str) {
        out.push_str(&tag[..name_end]);
        let bytes = tag.as_bytes();
        let mut i = name_end;
        while i < tag.len() {
            let start = i;
            while i < tag.len()
                && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/' || bytes[i] == b'>')
            {
                i += 1;
            }
            out.push_str(&tag[start..i]);
            if i >= tag.len() {
                break;
            }
            let name_start = i;
            while i < tag.len()
                && !matches!(bytes[i], b'=' | b'>' | b'/')
                && !bytes[i].is_ascii_whitespace()
            {
                i += 1;
            }
            let name = &tag[name_start..i];
            out.push_str(name);
            if bytes.get(i) != Some(&b'=') {
                continue;
            }
            out.push('=');
            i += 1;
            let (value, quote) = match bytes.get(i) {
                Some(&q @ (b'"' | b'\'')) => {
                    let end = tag[i + 1..]
                        .find(q as char)
                        .map_or(tag.len(), |end| i + 1 + end);
                    let value = &tag[i + 1..end];
                    i = (end + 1).min(tag.len());
                    (value, Some(q as char))
                }
                _ => {
                    let end = tag[i..]
                        .find(|c: char| c.is_ascii_whitespace() || c == '>')
                        .map_or(tag.len(), |end| i + end);
                    let value = &tag[i..end];
                    i = end;
                    (value, None)
                }
            };
            let name = name.to_ascii_lowercase();
            let translated = if element == "html" && name == "lang" {
                Some(lang.code().to_owned())
            } else if TEXT_ATTRIBUTES.contains(&name.as_str()) {
                translated(lang, value)
            } else if name.starts_with("data-") && value.contains('\'') {
                script_strings(lang, value)
            } else {
                None
            };
            if let Some(q) = quote {
                out.push(q);
            }
            out.push_str(translated.as_deref().unwrap_or(value));
            if let Some(q) = quote {
                out.push(q);
            }
        }
    }

    /// A Datastar expression with its single-quoted strings for people (with a
    /// space or non-ASCII, or On and Off) that the table knows whole in the requested language.
    /// A one-word string is code (`types.includes('Files')`), and patterns are
    /// not used.
    fn script_strings(lang: Lang, script: &str) -> Option<String> {
        let mut out = String::with_capacity(script.len() + 32);
        let mut changed = false;
        let mut rest = script;
        while let Some(open) = rest.find('\'') {
            let Some(close) = rest[open + 1..].find('\'').map(|close| open + 1 + close) else {
                break;
            };
            out.push_str(&rest[..=open]);
            let literal = &rest[open + 1..close];
            let words =
                literal.contains(' ') || !literal.is_ascii() || matches!(literal, "On" | "Off");
            match exact(lang, literal).filter(|_| words) {
                Some(translation) => {
                    changed = true;
                    out.push_str(translation);
                }
                None => out.push_str(literal),
            }
            out.push('\'');
            rest = &rest[close + 1..];
        }
        out.push_str(rest);
        changed.then_some(out)
    }

    /// The signals a Datastar patch may set to text for people.
    const TEXT_SIGNALS: [&str; 3] = ["_toast", "_toastError", "_copyMessage"];

    /// A server-sent event frame (one or more `datastar-*` events) in the requested language:
    /// the HTML of element patches and the text of signal patches.
    pub fn sse(lang: Lang, frame: &str) -> Option<String> {
        if !frame.contains("data: elements ") && !frame.contains("data: signals ") {
            return None;
        }
        let mut out = String::with_capacity(frame.len() + frame.len() / 4);
        let mut elements = String::new();
        let flush = |out: &mut String, elements: &mut String| {
            if !elements.is_empty() {
                for line in html(lang, elements).split('\n') {
                    out.push_str("data: elements ");
                    out.push_str(line);
                    out.push('\n');
                }
                elements.clear();
            }
        };
        for line in frame.split_inclusive('\n') {
            if let Some(markup) = line.strip_prefix("data: elements ") {
                if !elements.is_empty() {
                    elements.push('\n');
                }
                elements.push_str(markup.strip_suffix('\n').unwrap_or(markup));
                continue;
            }
            flush(&mut out, &mut elements);
            match line
                .strip_prefix("data: signals ")
                .and_then(|json| signals(lang, json))
            {
                Some(json) => {
                    out.push_str("data: signals ");
                    out.push_str(&json);
                    out.push('\n');
                }
                None => out.push_str(line),
            }
        }
        flush(&mut out, &mut elements);
        Some(out)
    }

    /// A signal patch with its [`TEXT_SIGNALS`] in the requested language.
    fn signals(lang: Lang, json: &str) -> Option<String> {
        let mut value: serde_json::Value = serde_json::from_str(json.trim_end()).ok()?;
        let mut changed = false;
        for name in TEXT_SIGNALS {
            if let Some(serde_json::Value::String(text)) = value.get_mut(name)
                && let Some(translation) = super::text(lang, text)
            {
                *text = translation;
                changed = true;
            }
        }
        changed.then(|| value.to_string())
    }
}

#[cfg(all(test, feature = "web-ui"))]
pub use page::untranslated;
#[cfg(feature = "web-ui")]
use page::{html, sse};

#[cfg(all(test, feature = "web-ui"))]
pub fn russian_html(src: &str) -> String {
    html(Lang::Ru, src)
}

/// An `application/problem+json` body with its `title` and `detail` in the requested language.
pub fn problem(lang: Lang, json: &[u8]) -> Option<Vec<u8>> {
    let mut value: serde_json::Value = serde_json::from_slice(json).ok()?;
    let mut changed = false;
    for name in ["title", "detail"] {
        if let Some(serde_json::Value::String(text)) = value.get_mut(name)
            && let Some(translation) = self::text(lang, text)
        {
            *text = translation;
            changed = true;
        }
    }
    changed.then(|| value.to_string().into_bytes())
}

/// Middleware: API problems (`application/problem+json`) in the language of
/// `Accept-Language`, with `Content-Language` saying which.
pub async fn localize_problems(req: Request, next: Next) -> Response {
    let lang = Lang::accepted(req.headers());
    let response = next.run(req).await;
    if lang == Lang::En
        || response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_none_or(|value| value.as_bytes() != b"application/problem+json")
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    // Problem bodies are a few hundred bytes.
    let Ok(bytes) = axum::body::to_bytes(body, 64 << 10).await else {
        return Response::from_parts(parts, Body::empty());
    };
    let body = match problem(lang, &bytes) {
        Some(translation) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            parts.headers.insert(
                header::CONTENT_LANGUAGE,
                HeaderValue::from_static(lang.code()),
            );
            Body::from(translation)
        }
        None => Body::from(bytes),
    };
    parts
        .headers
        .append(header::VARY, HeaderValue::from_static("accept-language"));
    Response::from_parts(parts, body)
}

/// A console response in `lang`: its HTML page, or the events of its
/// Datastar stream as they are sent. Other responses pass as they are.
#[cfg(feature = "web-ui")]
pub async fn localize_page(lang: Lang, response: Response) -> Response {
    use futures::StreamExt;
    if lang == Lang::En {
        return response;
    }
    let kind = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let html = kind.starts_with("text/html");
    let events = kind.starts_with("text/event-stream");
    if !html && !events {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_LANGUAGE,
        HeaderValue::from_static(lang.code()),
    );
    let body = if html {
        match axum::body::to_bytes(body, 32 << 20).await {
            Ok(bytes) => match std::str::from_utf8(&bytes) {
                Ok(page) => Body::from(self::html(lang, page)),
                Err(_) => Body::from(bytes),
            },
            Err(_) => Body::empty(),
        }
    } else {
        // axum's Sse sends each event (and keep-alive) as one frame.
        Body::from_stream(body.into_data_stream().map(move |frame| {
            frame.map(|bytes| {
                match std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|frame| sse(lang, frame))
                {
                    Some(translation) => axum::body::Bytes::from(translation),
                    None => bytes,
                }
            })
        }))
    };
    Response::from_parts(parts, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn the_language_is_the_cookie_then_accept_language() {
        assert_eq!(Lang::of(&HeaderMap::new()), Lang::En);
        assert_eq!(
            Lang::of(&headers(&[("accept-language", "ru-RU,ru;q=0.9,en;q=0.8")])),
            Lang::Ru
        );
        assert_eq!(
            Lang::of(&headers(&[(
                "accept-language",
                "de-DE, en;q=0.5, ru;q=0.4"
            )])),
            Lang::En
        );
        assert_eq!(
            Lang::of(&headers(&[("accept-language", "de, ru;q=0.3")])),
            Lang::Ru
        );
        assert_eq!(
            Lang::of(&headers(&[("accept-language", "ru;q=0, en")])),
            Lang::En
        );
        assert_eq!(Lang::of(&headers(&[("accept-language", "zz")])), Lang::En);
        assert_eq!(
            Lang::of(&headers(&[
                ("accept-language", "ru"),
                ("cookie", "a=b; seedpipe_lang=en")
            ])),
            Lang::En
        );
        assert_eq!(
            Lang::of(&headers(&[("cookie", "seedpipe_lang=ru")])),
            Lang::Ru
        );
    }

    #[test]
    fn regional_tags_and_overrides() {
        let request = headers(&[
            ("accept-language", "ru;q=0.3, uk-UA;q=0.9, be-BY;q=0.8"),
            ("cookie", "seedpipe_lang=be"),
        ]);
        assert_eq!(Lang::accepted(&request), Lang::Uk);
        assert_eq!(Lang::of(&request), Lang::Be);
        assert_eq!(Lang::from_tag("BE_by"), Some(Lang::Be));
        assert_eq!(Lang::from_tag("ua"), None);
        assert_eq!(Lang::from_tag("fr-CA"), Some(Lang::Fr));
        for tag in ["zh", "zh_CN", "zh-SG", "zh-Hans-TW"] {
            assert_eq!(Lang::from_tag(tag), Some(Lang::Zh));
        }
        for tag in ["zh-TW", "zh-HK", "zh-MO", "zh-Hant-CN"] {
            assert_eq!(Lang::from_tag(tag), None);
        }
        assert_eq!(
            Lang::accepted(&headers(&[("accept-language", "zh-TW,fr;q=0.8")])),
            Lang::Fr
        );
    }

    #[cfg(feature = "web-ui")]
    #[test]
    fn live_updates_and_pages_share_the_requested_catalog() {
        for (lang, title) in [
            (Lang::Uk, "Бібліотека"),
            (Lang::Be, "Бібліятэка"),
            (Lang::Fr, "Bibliothèque"),
            (Lang::Zh, "媒体库"),
        ] {
            let frame = "event: datastar-patch-signals\ndata: signals {\"_toast\":\"Library\"}\n\n";
            let page = html(lang, r#"<html lang="en"><h1>Library</h1></html>"#);
            assert_eq!(
                page,
                format!(r#"<html lang="{}"><h1>{title}</h1></html>"#, lang.code())
            );
            assert!(sse(lang, frame).is_some_and(|update| update.contains(title)));
        }
    }

    #[test]
    fn plurals_follow_the_selected_language() {
        assert_eq!(plural(Lang::En, "1", "file|files"), "file");
        assert_eq!(plural(Lang::En, "21", "file|files"), "files");
        for n in ["0", "1", "1.5"] {
            assert_eq!(plural(Lang::Fr, n, "fichier|fichiers"), "fichier");
        }
        assert_eq!(plural(Lang::Fr, "2", "fichier|fichiers"), "fichiers");
        assert_eq!(plural(Lang::Zh, "21", "文件"), "文件");
        let forms = "файл|файла|файлов";
        let cases = [
            ("1", "файл"),
            ("2", "файла"),
            ("4", "файла"),
            ("5", "файлов"),
            ("11", "файлов"),
            ("12", "файлов"),
            ("21", "файл"),
            ("22", "файла"),
            ("111", "файлов"),
            ("0", "файлов"),
            ("1.5", "файла"),
        ];
        for (n, form) in cases {
            for lang in [Lang::Ru, Lang::Uk, Lang::Be] {
                assert_eq!(plural(lang, n, forms), form, "{lang:?}: {n}");
            }
        }
    }

    #[test]
    #[cfg(feature = "web-ui")]
    fn patterns_capture_translate_and_pluralize() {
        assert_eq!(
            text(Lang::Ru, "3 torrents · 1.5 GiB").as_deref(),
            Some("3 торрента · 1.5 GiB")
        );
        assert_eq!(
            text(Lang::Ru, "21 torrent · 512 B").as_deref(),
            Some("21 торрент · 512 B")
        );
        assert_eq!(
            text(Lang::Ru, "Movie · 1.0 GiB · 2 seeders").as_deref(),
            Some("Фильм · 1.0 GiB · 2 сида")
        );
        assert_eq!(text(Lang::Ru, "1.0 MiB ·").as_deref(), None);
        assert_eq!(
            text(Lang::Ru, "· no trackers").as_deref(),
            Some("· нет трекеров")
        );
        assert_eq!(
            text(
                Lang::Ru,
                "Buffering 40% · 1.0 MiB of 5.0 MiB · about 3 s left"
            )
            .as_deref(),
            Some("Буферизация 40% · 1.0 MiB из 5.0 MiB · осталось около 3 с")
        );
        assert_eq!(
            text(Lang::Ru, "Stopped at ~1:02:03 of 1:30:00").as_deref(),
            Some("Остановлено на ~1:02:03 из 1:30:00")
        );
        // A name in a pattern stays as it is, and counts need numbers.
        assert_eq!(
            text(Lang::Ru, "Play Lord of the Rings").as_deref(),
            Some("Смотреть Lord of the Rings")
        );
        assert_eq!(text(Lang::Ru, "Many torrents"), None);
        assert_eq!(
            text(Lang::Ru, "Stall timeout must be between 5 and 120 seconds.").as_deref(),
            Some("Тайм-аут простоя: значение должно быть от 5 до 120 секунд.")
        );
        assert_eq!(
            text(Lang::Ru, "  Library \n").as_deref(),
            Some("  Библиотека \n")
        );
        assert_eq!(
            text(Lang::Ru, "Play Big Buck Bunny").as_deref(),
            Some("Смотреть Big Buck Bunny")
        );
        assert_eq!(text(Lang::Ru, "12:34"), None);
        assert_eq!(text(Lang::Ru, "Some torrent name"), None);
        assert_eq!(
            text(Lang::Ru, "Expires in 5 minutes.").as_deref(),
            Some("Истекает через 5 минут.")
        );
        assert_eq!(
            text(Lang::Ru, "Expires in 1 minute.").as_deref(),
            Some("Истекает через 1 минуту.")
        );
    }

    #[test]
    #[cfg(feature = "web-ui")]
    fn html_keeps_names_code_and_markup() {
        let page = r#"<!doctype html><html lang="en"><head><title>Library · seedpipe</title><script>if (a < b) "Library"</script></head><body><h1>Library</h1><p translate="no"><a href="/x">Library</a><img src="a" alt=""> Settings</p><p>Settings</p><button aria-label="Play Movie" data-on:click="$_toast = 'Link copied.'; types.includes('Files')">Copy link</button><textarea>Library</textarea><input value="Library"><!-- Library --></body></html>"#;
        let ru = html(Lang::Ru, page);
        assert_eq!(
            ru,
            r#"<!doctype html><html lang="ru"><head><title>Библиотека · seedpipe</title><script>if (a < b) "Library"</script></head><body><h1>Библиотека</h1><p translate="no"><a href="/x">Library</a><img src="a" alt=""> Settings</p><p>Настройки</p><button aria-label="Смотреть Movie" data-on:click="$_toast = 'Ссылка скопирована.'; types.includes('Files')">Копировать ссылку</button><textarea>Library</textarea><input value="Library"><!-- Library --></body></html>"#
        );
        // A torrent's name as the title is not translated by parts.
        let titled = html(Lang::Ru, "<title>Play · seedpipe</title>");
        assert_eq!(titled, "<title>Play · seedpipe</title>");
    }

    #[test]
    #[cfg(feature = "web-ui")]
    fn events_translate_elements_and_text_signals() {
        let frame =
            "event: datastar-patch-elements\ndata: elements <p>\ndata: elements Library</p>\n\n";
        assert_eq!(
            sse(Lang::Ru, frame).as_deref(),
            Some(
                "event: datastar-patch-elements\ndata: elements <p>\ndata: elements Библиотека</p>\n\n"
            )
        );
        let signal = "event: datastar-patch-signals\ndata: signals {\"_toast\":\"Torrent added.\",\"_search\":\"Library\"}\n\n";
        let ru = sse(Lang::Ru, signal).unwrap_or_default();
        assert!(ru.contains("Торрент добавлен."), "{ru}");
        assert!(ru.contains("\"_search\":\"Library\""), "{ru}");
        assert_eq!(sse(Lang::Ru, ": keep-alive\n\n"), None);
    }

    #[test]
    fn problems_translate_title_and_detail() {
        let body = br#"{"type":"urn:seedpipe:problem:torrent-not-found","title":"Not Found","status":404,"detail":"torrent not found"}"#;
        for (lang, title, detail) in [
            (Lang::Ru, "Не найдено", "торрент не найден"),
            (Lang::Uk, "Не знайдено", "торент не знайдено"),
            (Lang::Be, "Не знойдзена", "торэнт не знойдзены"),
            (Lang::Fr, "Introuvable", "torrent introuvable"),
            (Lang::Zh, "未找到", "未找到种子"),
        ] {
            let translated: serde_json::Value =
                serde_json::from_slice(&problem(lang, body).unwrap_or_default())
                    .unwrap_or_default();
            assert_eq!(translated["title"], title);
            assert_eq!(translated["detail"], detail);
            assert_eq!(translated["type"], "urn:seedpipe:problem:torrent-not-found");
            assert_eq!(translated["status"], 404);
        }
    }

    #[test]
    #[cfg(feature = "web-ui")]
    fn browser_messages_cover_the_language_menu() {
        type Catalogs =
            std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>;
        fn catalogs(script: &str) -> Catalogs {
            let (_, tail) = script
                .split_once("const catalogs = ")
                .expect("missing message catalogs");
            // Parse the first JSON value only, independent of the script's layout.
            serde_json::Deserializer::from_str(tail)
                .into_iter::<Catalogs>()
                .next()
                .expect("empty catalogs")
                .expect("invalid message catalogs")
        }
        let player = catalogs(include_str!("web_ui/assets/player.js"));
        let console = catalogs(include_str!("web_ui/assets/console.js"));
        let reference = &player["ru"];
        assert!(!reference.is_empty());
        for &lang in Lang::ALL {
            let code = lang.code();
            if lang != Lang::En {
                let messages = &player[code];
                assert!(messages.keys().eq(reference.keys()), "{code}");
                assert!(
                    messages.values().all(|text| !text.trim().is_empty()),
                    "{code}"
                );
            }
            let messages = &console[code];
            for key in ["playlist", "stream", "magnet", "other"] {
                assert!(!messages[key].trim().is_empty(), "{code}: {key}");
            }
            for (key, text) in messages {
                if !matches!(key.as_str(), "playlist" | "stream" | "magnet") {
                    assert!(
                        text.contains("{shown}") && text.contains("{total}"),
                        "{code}: {text}"
                    );
                }
            }
        }
    }

    /// Translations go into HTML text, attribute values and JS strings as
    /// they are, so they carry no quotes or markup; patterns use their captures.
    #[test]
    fn all_catalogs_are_well_formed() {
        let keys = |lang| entries(lang).map(|&(key, _)| key).collect::<Vec<_>>();
        let reference = keys(Lang::Ru);
        for &lang in Lang::ALL {
            assert_eq!(Lang::from_tag(lang.code()), Some(lang));
            assert_eq!(
                Lang::accepted(&headers(&[("accept-language", lang.code())])),
                lang
            );
            assert_eq!(
                Lang::from_tag(&lang.code().to_ascii_uppercase()),
                Some(lang)
            );
            if lang != Lang::En {
                // Pattern priority depends on the order of the English keys.
                assert_eq!(keys(lang), reference, "{lang:?}");
                check_catalog(lang);
            }
        }
    }

    fn check_catalog(lang: Lang) {
        let mut seen = std::collections::HashSet::new();
        for &(en, value) in entries(lang) {
            assert!(seen.insert(en), "duplicate key {en:?}");
            assert!(!value.trim().is_empty(), "{lang:?}: {en:?}");
            assert!(!value.contains(['"', '\'', '<', '>']), "{en:?} → {value:?}");
            assert_eq!(en.trim(), en, "{en:?} has surrounding space");
            assert!(!en.contains("  "), "{en:?} has a double space");
            assert!(!en.contains("}{"), "{en:?} has adjacent holes");
            let holes = Pattern::parse(en, value).map_or(0, |pattern| pattern.holes.len());
            for i in 0..holes {
                assert!(
                    value.contains(&format!("{{{i}")),
                    "{en:?} → {value:?} drops capture {i}"
                );
            }
            for part in value.split('{').skip(1) {
                let (token, _) = part.split_once('}').unwrap_or_default();
                let (index, forms) = token.split_once(':').unwrap_or((token, ""));
                let index = index.strip_suffix('t').unwrap_or(index);
                assert!(
                    index.parse::<usize>().is_ok_and(|i| i < holes),
                    "{en:?} → {value:?}"
                );
                if token.contains(':') {
                    let count = match lang {
                        Lang::Ru | Lang::Uk | Lang::Be => 3,
                        Lang::En | Lang::Fr => 2,
                        Lang::Zh => 1,
                    };
                    assert_eq!(forms.split('|').count(), count, "{en:?} → {value:?}");
                    assert!(forms.split('|').all(|form| !form.is_empty()), "{en:?}");
                }
            }
        }
    }
}

//! Sidecar subtitles (DESIGN §11): SRT, WebVTT and ASS/SSA files of a torrent
//! matched to its videos by file name. SRT and WebVTT are served as WebVTT at
//! `/stream/{ih}/{file}.vtt` (SRT converted on the fly); ASS/SSA, whose styling
//! and positioning do not survive a conversion, are listed with their plain
//! stream path for players that render them (VLC, MX Player, Just Player).
//!
//! A subtitle belongs to a video when, case-insensitively:
//! - it sits next to the video or in a `Subs`/`Subtitles` folder beside it, and
//!   its name is the video's (`Movie.srt`) or the video's followed by a
//!   language or other words (`Movie.en.srt`, `Movie.English.forced.srt`); of
//!   several videos whose names it starts with, the longest name wins, so
//!   `Toy Story 2.srt` is `Toy Story 2.mkv`'s and not `Toy Story.mkv`'s;
//! - it sits in `Subs/<video name>/` (`Subs/Movie/2_English.srt`, common in
//!   series packs);
//! - otherwise, when the torrent has a single video that is not a sample,
//!   anywhere in the torrent (`Subs/English.srt` beside `Movie.mkv` and
//!   `Sample/movie-sample.mkv`).
//!
//! Matching is linear in the file list (videos are indexed by folder and name),
//! since torrent metadata is untrusted and may list hundreds of thousands of
//! files.

use std::collections::HashMap;

use axum::{
    body::Body,
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures::StreamExt;
use seedpipe_engine::{Engine, EngineError, Entry, StoredFile};
use seedpipe_types::FileIdx;
use seedpipe_wire::Id20;
use tokio::sync::Semaphore;

/// The largest subtitle file converted; real ones are well under 1 MiB.
const MAX_SUBTITLE_BYTES: u64 = 4 << 20;
/// How long reading a subtitle file (from peers if it is not cached) may take.
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// Conversions in flight at once: each holds a whole file (up to
/// [`MAX_SUBTITLE_BYTES`]) and its converted copy. More get `503`.
static CONVERSIONS: Semaphore = Semaphore::const_new(4);
/// How many words after a video's name a subtitle's name may add
/// (`Movie.en.forced.sdh`); this bounds the lookups per subtitle.
const MAX_WORDS: usize = 8;
const SEPARATORS: &[u8] = b"._ -";

/// A subtitle file matched to a video.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subtitle {
    /// The subtitle's file index in the torrent.
    pub file: u32,
    /// An ISO 639-1 code, when the name says which language.
    pub lang: Option<&'static str>,
    /// What a player shows: the language's English name, else the words of the
    /// file name that follow the video's, with tags such as "forced".
    pub label: String,
    /// `srt`, `vtt`, `ass` or `ssa`, from the file name.
    pub format: &'static str,
}

impl Subtitle {
    /// Whether it is served as WebVTT (SRT and WebVTT; not ASS/SSA).
    pub fn webvtt(&self) -> bool {
        converts(self.format)
    }
}

/// The WebVTT URL path of subtitle `file` (root-relative, like a stream path).
pub fn vtt_path(ih: Id20, file: u32) -> String {
    format!("/stream/{}/{file}.vtt", ih.as_string())
}

/// Where a player reads `sub` of torrent `e` (root-relative): its WebVTT path,
/// or its stream path for ASS/SSA, which are served as they are.
pub fn subtitle_path(e: &Entry, sub: &Subtitle) -> String {
    if sub.webvtt() {
        vtt_path(e.info_hash(), sub.file)
    } else {
        crate::entry_stream_path(e, FileIdx(sub.file))
    }
}

/// The subtitle a player that takes only one (VLC) should get: the first in
/// language `lang` (an ISO 639-1 code), else the first; [`subtitles_of`] lists
/// the one named exactly like the video first.
pub fn preferred<'a>(subs: &'a [Subtitle], lang: Option<&str>) -> Option<&'a Subtitle> {
    lang.and_then(|lang| subs.iter().find(|s| s.lang.is_some_and(|l| same(l, lang))))
        .or_else(|| subs.first())
}

/// A subtitle format this module lists, from a file name.
fn subtitle_ext(name: &str) -> Option<&'static str> {
    let (_, ext) = name.rsplit_once('.')?;
    ["srt", "vtt", "ass", "ssa"]
        .into_iter()
        .find(|known| ext.eq_ignore_ascii_case(known))
}

fn converts(format: &str) -> bool {
    matches!(format, "srt" | "vtt")
}

fn is_video(name: &str) -> bool {
    crate::content_type(name).starts_with("video/")
}

/// A file split into its folder, its name without the extension, and its index.
struct Named<'a> {
    index: u32,
    dir: &'a [String],
    stem: &'a str,
}

fn named(index: usize, file: &StoredFile) -> Option<Named<'_>> {
    let (name, dir) = file.path.split_last()?;
    let stem = name
        .rsplit_once('.')
        .map_or(name.as_str(), |(stem, _)| stem);
    Some(Named {
        index: index as u32,
        dir,
        stem,
    })
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn subs_folder(name: &str) -> bool {
    ["subs", "sub", "subtitles", "subtitle"]
        .iter()
        .any(|s| same(s, name))
}

/// A folder as a lookup key: its components in ASCII lower case.
fn folder_key(dir: &[String]) -> String {
    let mut key = String::with_capacity(dir.iter().map(|c| c.len() + 1).sum());
    for component in dir {
        key.push_str(&component.to_ascii_lowercase());
        key.push('/');
    }
    key
}

/// A sample clip shipped beside the main video (`Sample/x.mkv`, `x-sample.mkv`).
fn is_sample(video: &Named<'_>) -> bool {
    let sample = |word: &str| same(word, "sample") || same(word, "samples");
    video.dir.iter().any(|folder| sample(folder))
        || video
            .stem
            .split(|c: char| SEPARATORS.contains(&(c as u8)) || !c.is_ascii())
            .any(sample)
}

/// Videos by folder, then by lower-case name: file indexes.
type VideoIndex = HashMap<String, HashMap<String, Vec<u32>>>;

/// The videos subtitle `sub` names and the words that tell it apart (`None`
/// for the video's own name): the longest video name it starts with, in its
/// folder or, from a subtitles folder, the one above.
fn beside<'v, 's>(videos: &'v VideoIndex, sub: &Named<'s>) -> Option<(&'v [u32], Option<&'s str>)> {
    let mut folders = Vec::with_capacity(2);
    folders.extend(videos.get(&folder_key(sub.dir)));
    if let Some((last, parent)) = sub.dir.split_last()
        && subs_folder(last)
    {
        folders.extend(videos.get(&folder_key(parent)));
    }
    if folders.is_empty() {
        return None;
    }
    let stem = sub.stem.to_ascii_lowercase();
    // The whole name, then the name cut before each separator from the end.
    let cuts = std::iter::once(stem.len()).chain(
        stem.bytes()
            .enumerate()
            .rev()
            .filter(|&(i, b)| i > 0 && i + 1 < stem.len() && SEPARATORS.contains(&b))
            .map(|(i, _)| i)
            .take(MAX_WORDS),
    );
    for cut in cuts {
        let Some(found) = folders.iter().find_map(|names| names.get(&stem[..cut])) else {
            continue;
        };
        // ASCII lower case keeps byte offsets, and a separator is one byte.
        let words = (cut < stem.len()).then(|| &sub.stem[cut + 1..]);
        return Some((found.as_slice(), words));
    }
    None
}

/// The subtitles of every file of a torrent, indexed like `files` (empty for
/// all but videos): for each video the one named exactly like it first, then
/// the rest in natural order of their labels.
pub fn subtitles_of(files: &[StoredFile]) -> Vec<Vec<Subtitle>> {
    let real = |want: fn(&str) -> bool| {
        files
            .iter()
            .enumerate()
            .filter(move |(_, f)| !f.padding && f.path.last().is_some_and(|n| want(n)))
            .filter_map(|(i, f)| named(i, f))
    };
    let videos: Vec<Named<'_>> = real(is_video).collect();
    if videos.is_empty() {
        return files.iter().map(|_| Vec::new()).collect();
    }
    let mut out: Vec<Vec<(bool, Subtitle)>> = files.iter().map(|_| Vec::new()).collect();
    let mut index = VideoIndex::new();
    for video in &videos {
        index
            .entry(folder_key(video.dir))
            .or_default()
            .entry(video.stem.to_ascii_lowercase())
            .or_default()
            .push(video.index);
    }
    // The one video a stray subtitle belongs to: the only one, or the only
    // one that is not a sample.
    let main = match videos.as_slice() {
        [only] => Some(only.index),
        _ => {
            let mut main = videos.iter().filter(|v| !is_sample(v));
            main.next()
                .filter(|_| main.next().is_none())
                .map(|v| v.index)
        }
    };
    for sub in real(|n| subtitle_ext(n).is_some()) {
        let format = files[sub.index as usize]
            .path
            .last()
            .and_then(|name| subtitle_ext(name))
            .unwrap_or("srt");
        // Subs/<video name>/<anything>
        let in_own_folder = || {
            let (own, parent) = sub.dir.split_last()?;
            let (folder, grandparent) = parent.split_last()?;
            if !subs_folder(folder) {
                return None;
            }
            let found = index
                .get(&folder_key(grandparent))?
                .get(&own.to_ascii_lowercase())?;
            Some((found.as_slice(), Some(sub.stem)))
        };
        let stray = || {
            main.as_ref()
                .map(|main| (std::slice::from_ref(main), Some(sub.stem)))
        };
        let Some((owners, words)) = beside(&index, &sub).or_else(in_own_folder).or_else(stray)
        else {
            continue;
        };
        for &video in owners {
            out[video as usize].push((words.is_some(), describe(sub.index, words, format)));
        }
    }
    out.into_iter()
        .map(|mut subs| {
            subs.sort_by(|(a_named, a), (b_named, b)| {
                a_named
                    .cmp(b_named)
                    .then_with(|| crate::natural_cmp(&a.label, &b.label))
                    .then(a.file.cmp(&b.file))
            });
            subs.into_iter().map(|(_, sub)| sub).collect()
        })
        .collect()
}

/// Languages a subtitle name may give: ISO 639-1, ISO 639-2 (B and T) and the
/// English name.
const LANGUAGES: &[(&str, &[&str], &str)] = &[
    ("en", &["eng"], "English"),
    ("ru", &["rus"], "Russian"),
    ("uk", &["ukr"], "Ukrainian"),
    ("be", &["bel"], "Belarusian"),
    ("kk", &["kaz"], "Kazakh"),
    ("de", &["ger", "deu"], "German"),
    ("fr", &["fre", "fra"], "French"),
    ("es", &["spa"], "Spanish"),
    ("it", &["ita"], "Italian"),
    ("pt", &["por"], "Portuguese"),
    ("nl", &["dut", "nld"], "Dutch"),
    ("sv", &["swe"], "Swedish"),
    ("no", &["nor", "nob"], "Norwegian"),
    ("da", &["dan"], "Danish"),
    ("fi", &["fin"], "Finnish"),
    ("pl", &["pol"], "Polish"),
    ("cs", &["cze", "ces"], "Czech"),
    ("sk", &["slo", "slk"], "Slovak"),
    ("sl", &["slv"], "Slovenian"),
    ("hr", &["hrv"], "Croatian"),
    ("sr", &["srp"], "Serbian"),
    ("bg", &["bul"], "Bulgarian"),
    ("ro", &["rum", "ron"], "Romanian"),
    ("hu", &["hun"], "Hungarian"),
    ("el", &["gre", "ell"], "Greek"),
    ("tr", &["tur"], "Turkish"),
    ("he", &["heb"], "Hebrew"),
    ("ar", &["ara"], "Arabic"),
    ("fa", &["per", "fas"], "Persian"),
    ("hi", &["hin"], "Hindi"),
    ("ja", &["jpn"], "Japanese"),
    ("ko", &["kor"], "Korean"),
    ("zh", &["chi", "zho"], "Chinese"),
    ("vi", &["vie"], "Vietnamese"),
    ("th", &["tha"], "Thai"),
    ("id", &["ind"], "Indonesian"),
    ("ms", &["may", "msa"], "Malay"),
    ("et", &["est"], "Estonian"),
    ("lv", &["lav"], "Latvian"),
    ("lt", &["lit"], "Lithuanian"),
];

/// Words in a subtitle name that say what kind it is, shown after the language.
const TAGS: &[(&str, &str)] = &[("forced", "forced"), ("sdh", "SDH"), ("cc", "CC")];

fn language(token: &str) -> Option<&'static (&'static str, &'static [&'static str], &'static str)> {
    LANGUAGES.iter().find(|(code, codes, name)| {
        same(code, token) || same(name, token) || codes.iter().any(|c| same(c, token))
    })
}

fn words_of(text: &str) -> impl DoubleEndedIterator<Item = &str> {
    text.split(['.', '_', ' ', '-', '(', ')', '[', ']'])
        .filter(|t| !t.is_empty())
}

/// The language and label from the words that tell a subtitle apart (`None`
/// when its name is the video's). ASS/SSA say so in the label.
fn describe(file: u32, words: Option<&str>, format: &'static str) -> Subtitle {
    let mut lang = None;
    let mut tags = Vec::new();
    for token in words.into_iter().flat_map(words_of) {
        if let Some(&(_, tag)) = TAGS.iter().find(|(word, _)| same(word, token)) {
            tags.push(tag);
        } else if lang.is_none() {
            lang = language(token);
        }
    }
    let mut label = match (lang, words) {
        (Some((_, _, name)), _) => (*name).to_owned(),
        (None, Some(words)) => words.to_owned(),
        (None, None) => "Subtitles".to_owned(),
    };
    if words.is_some() && lang.is_none() {
        tags.clear();
    }
    match format {
        "ass" => tags.push("ASS"),
        "ssa" => tags.push("SSA"),
        _ => {}
    }
    if !tags.is_empty() {
        label.push_str(&format!(" ({})", tags.join(", ")));
    }
    Subtitle {
        file,
        lang: lang.map(|(code, _, _)| *code),
        label,
        format,
    }
}

/// The language a subtitle's own name ends with (`Movie.en`, `2_English`,
/// `English.forced`), for reading a legacy encoding: only the last word that
/// is not a tag counts, so a title word (`Be Kind Rewind`) does not.
fn name_language(stem: &str) -> Option<&'static str> {
    let last = words_of(stem)
        .rev()
        .find(|token| !TAGS.iter().any(|(word, _)| same(word, token)))?;
    language(last).map(|(code, _, _)| *code)
}

fn status(code: StatusCode, msg: &'static str) -> Response {
    (code, msg).into_response()
}

/// `GET /stream/{ih}/{file}.vtt`: subtitle `file` (SRT or WebVTT) as WebVTT.
/// Read whole (it is small), from the cache or the swarm like any stream; at
/// most [`CONVERSIONS`] at once. `HEAD` checks the file and reads nothing.
pub(crate) async fn serve_vtt(engine: Engine, ih: &str, file: &str, method: &Method) -> Response {
    let (Ok(info_hash), Ok(index)) = (ih.parse::<Id20>(), file.parse::<u32>()) else {
        return status(StatusCode::NOT_FOUND, "no such subtitle\n");
    };
    let t = match tokio::time::timeout(crate::LOAD_TIMEOUT, engine.torrent(&info_hash)).await {
        Ok(Ok(t)) => t,
        Ok(Err(EngineError::NotFound)) => {
            return status(StatusCode::NOT_FOUND, "no such torrent\n");
        }
        Ok(Err(_)) | Err(_) => return crate::busy(),
    };
    let fidx = FileIdx(index);
    let Some((len, ext, lang)) = t.meta().file(fidx).filter(|f| !f.padding).and_then(|f| {
        let name = f.path.last()?;
        let ext = subtitle_ext(name).filter(|ext| converts(ext))?;
        let stem = name
            .rsplit_once('.')
            .map_or(name.as_str(), |(stem, _)| stem);
        Some((f.len, ext, name_language(stem)))
    }) else {
        return status(StatusCode::NOT_FOUND, "no such subtitle\n");
    };
    if len > MAX_SUBTITLE_BYTES {
        return status(
            StatusCode::UNPROCESSABLE_ENTITY,
            "subtitle file too large\n",
        );
    }
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        let Ok(_permit) = CONVERSIONS.try_acquire() else {
            return crate::busy();
        };
        let mut reader = match t.open_range(fidx, 0, len) {
            Ok(r) => r,
            Err(EngineError::Busy | EngineError::ShuttingDown) => return crate::busy(),
            Err(_) => return status(StatusCode::NOT_FOUND, "no such subtitle\n"),
        };
        let read = tokio::time::timeout(READ_TIMEOUT, async {
            let mut raw = Vec::with_capacity(len as usize);
            while let Some(chunk) = reader.next().await {
                raw.extend_from_slice(&chunk.ok()?);
            }
            Some(raw)
        })
        .await;
        let Ok(Some(raw)) = read else {
            return crate::busy();
        };
        let text = decode(raw, lang);
        Body::from(if ext == "srt" {
            srt_to_vtt(&text)
        } else {
            text
        })
    };
    let mut response = body.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/vtt; charset=utf-8"),
    );
    response
}

/// Subtitle text as UTF-8: UTF-8 (a BOM dropped; the bytes reused), UTF-16
/// with a BOM, else a legacy Windows code page: the one of `lang` (an ISO
/// 639-1 code from the file name) when known, else Windows-1251 when the
/// bytes look Cyrillic and Windows-1252 otherwise.
pub fn decode(raw: Vec<u8>, lang: Option<&str>) -> String {
    let utf16 = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = rest.as_chunks::<2>().0.iter().map(|&c| unit(c)).collect();
        String::from_utf16_lossy(&units)
    };
    if let Some(rest) = raw.strip_prefix(b"\xFF\xFE") {
        return utf16(rest, u16::from_le_bytes);
    }
    if let Some(rest) = raw.strip_prefix(b"\xFE\xFF") {
        return utf16(rest, u16::from_be_bytes);
    }
    let raw = match String::from_utf8(raw) {
        Ok(mut text) => {
            if text.starts_with('\u{feff}') {
                text.drain(..'\u{feff}'.len_utf8());
            }
            return text;
        }
        Err(error) => error.into_bytes(),
    };
    if let Some(rest) = raw.strip_prefix(b"\xEF\xBB\xBF") {
        return String::from_utf8_lossy(rest).into_owned();
    }
    let table = lang.and_then(code_page).unwrap_or_else(|| {
        if looks_cyrillic(&raw) {
            &CP1251
        } else {
            &CP1252
        }
    });
    raw.iter()
        .map(|&b| match b {
            0..=0x7F => char::from(b),
            _ => char::from_u32(u32::from(table[usize::from(b - 0x80)])).unwrap_or('\u{FFFD}'),
        })
        .collect()
}

/// The Windows code page legacy subtitles in language `lang` usually use.
fn code_page(lang: &str) -> Option<&'static [u16; 128]> {
    Some(match lang {
        "pl" | "cs" | "sk" | "sl" | "hr" | "hu" | "ro" => &CP1250,
        "ru" | "uk" | "be" | "bg" | "kk" => &CP1251,
        "el" => &CP1253,
        "tr" => &CP1254,
        "he" => &CP1255,
        "ar" | "fa" => &CP1256,
        "et" | "lv" | "lt" => &CP1257,
        "en" | "de" | "fr" | "es" | "it" | "pt" | "nl" | "sv" | "no" | "da" | "fi" | "id"
        | "ms" => &CP1252,
        _ => return None,
    })
}

/// Whether legacy-encoded text is mostly words of high bytes (Cyrillic in
/// Windows-1251) rather than accented letters among ASCII ones (Windows-1252).
fn looks_cyrillic(raw: &[u8]) -> bool {
    let high = |b: u8| b >= 0xC0;
    let letters = raw.iter().filter(|&&b| high(b)).count();
    let paired = raw.windows(2).filter(|w| high(w[0]) && high(w[1])).count();
    letters > 0 && paired * 2 >= letters
}

/// Windows-1250 0x80..=0xFF.
const CP1250: [u16; 128] = [
    0x20AC, 0x0081, 0x201A, 0x0083, 0x201E, 0x2026, 0x2020, 0x2021, 0x0088, 0x2030, 0x0160, 0x2039,
    0x015A, 0x0164, 0x017D, 0x0179, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x0098, 0x2122, 0x0161, 0x203A, 0x015B, 0x0165, 0x017E, 0x017A, 0x00A0, 0x02C7, 0x02D8, 0x0141,
    0x00A4, 0x0104, 0x00A6, 0x00A7, 0x00A8, 0x00A9, 0x015E, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x017B,
    0x00B0, 0x00B1, 0x02DB, 0x0142, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00B8, 0x0105, 0x015F, 0x00BB,
    0x013D, 0x02DD, 0x013E, 0x017C, 0x0154, 0x00C1, 0x00C2, 0x0102, 0x00C4, 0x0139, 0x0106, 0x00C7,
    0x010C, 0x00C9, 0x0118, 0x00CB, 0x011A, 0x00CD, 0x00CE, 0x010E, 0x0110, 0x0143, 0x0147, 0x00D3,
    0x00D4, 0x0150, 0x00D6, 0x00D7, 0x0158, 0x016E, 0x00DA, 0x0170, 0x00DC, 0x00DD, 0x0162, 0x00DF,
    0x0155, 0x00E1, 0x00E2, 0x0103, 0x00E4, 0x013A, 0x0107, 0x00E7, 0x010D, 0x00E9, 0x0119, 0x00EB,
    0x011B, 0x00ED, 0x00EE, 0x010F, 0x0111, 0x0144, 0x0148, 0x00F3, 0x00F4, 0x0151, 0x00F6, 0x00F7,
    0x0159, 0x016F, 0x00FA, 0x0171, 0x00FC, 0x00FD, 0x0163, 0x02D9,
];
/// Windows-1251 0x80..=0xFF.
const CP1251: [u16; 128] = [
    0x0402, 0x0403, 0x201A, 0x0453, 0x201E, 0x2026, 0x2020, 0x2021, 0x20AC, 0x2030, 0x0409, 0x2039,
    0x040A, 0x040C, 0x040B, 0x040F, 0x0452, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x0098, 0x2122, 0x0459, 0x203A, 0x045A, 0x045C, 0x045B, 0x045F, 0x00A0, 0x040E, 0x045E, 0x0408,
    0x00A4, 0x0490, 0x00A6, 0x00A7, 0x0401, 0x00A9, 0x0404, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x0407,
    0x00B0, 0x00B1, 0x0406, 0x0456, 0x0491, 0x00B5, 0x00B6, 0x00B7, 0x0451, 0x2116, 0x0454, 0x00BB,
    0x0458, 0x0405, 0x0455, 0x0457, 0x0410, 0x0411, 0x0412, 0x0413, 0x0414, 0x0415, 0x0416, 0x0417,
    0x0418, 0x0419, 0x041A, 0x041B, 0x041C, 0x041D, 0x041E, 0x041F, 0x0420, 0x0421, 0x0422, 0x0423,
    0x0424, 0x0425, 0x0426, 0x0427, 0x0428, 0x0429, 0x042A, 0x042B, 0x042C, 0x042D, 0x042E, 0x042F,
    0x0430, 0x0431, 0x0432, 0x0433, 0x0434, 0x0435, 0x0436, 0x0437, 0x0438, 0x0439, 0x043A, 0x043B,
    0x043C, 0x043D, 0x043E, 0x043F, 0x0440, 0x0441, 0x0442, 0x0443, 0x0444, 0x0445, 0x0446, 0x0447,
    0x0448, 0x0449, 0x044A, 0x044B, 0x044C, 0x044D, 0x044E, 0x044F,
];
/// Windows-1252 0x80..=0xFF.
const CP1252: [u16; 128] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178, 0x00A0, 0x00A1, 0x00A2, 0x00A3,
    0x00A4, 0x00A5, 0x00A6, 0x00A7, 0x00A8, 0x00A9, 0x00AA, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x00AF,
    0x00B0, 0x00B1, 0x00B2, 0x00B3, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00B8, 0x00B9, 0x00BA, 0x00BB,
    0x00BC, 0x00BD, 0x00BE, 0x00BF, 0x00C0, 0x00C1, 0x00C2, 0x00C3, 0x00C4, 0x00C5, 0x00C6, 0x00C7,
    0x00C8, 0x00C9, 0x00CA, 0x00CB, 0x00CC, 0x00CD, 0x00CE, 0x00CF, 0x00D0, 0x00D1, 0x00D2, 0x00D3,
    0x00D4, 0x00D5, 0x00D6, 0x00D7, 0x00D8, 0x00D9, 0x00DA, 0x00DB, 0x00DC, 0x00DD, 0x00DE, 0x00DF,
    0x00E0, 0x00E1, 0x00E2, 0x00E3, 0x00E4, 0x00E5, 0x00E6, 0x00E7, 0x00E8, 0x00E9, 0x00EA, 0x00EB,
    0x00EC, 0x00ED, 0x00EE, 0x00EF, 0x00F0, 0x00F1, 0x00F2, 0x00F3, 0x00F4, 0x00F5, 0x00F6, 0x00F7,
    0x00F8, 0x00F9, 0x00FA, 0x00FB, 0x00FC, 0x00FD, 0x00FE, 0x00FF,
];
/// Windows-1253 0x80..=0xFF.
const CP1253: [u16; 128] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x0088, 0x2030, 0x008A, 0x2039,
    0x008C, 0x008D, 0x008E, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x0098, 0x2122, 0x009A, 0x203A, 0x009C, 0x009D, 0x009E, 0x009F, 0x00A0, 0x0385, 0x0386, 0x00A3,
    0x00A4, 0x00A5, 0x00A6, 0x00A7, 0x00A8, 0x00A9, 0x00AA, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x2015,
    0x00B0, 0x00B1, 0x00B2, 0x00B3, 0x0384, 0x00B5, 0x00B6, 0x00B7, 0x0388, 0x0389, 0x038A, 0x00BB,
    0x038C, 0x00BD, 0x038E, 0x038F, 0x0390, 0x0391, 0x0392, 0x0393, 0x0394, 0x0395, 0x0396, 0x0397,
    0x0398, 0x0399, 0x039A, 0x039B, 0x039C, 0x039D, 0x039E, 0x039F, 0x03A0, 0x03A1, 0x00D2, 0x03A3,
    0x03A4, 0x03A5, 0x03A6, 0x03A7, 0x03A8, 0x03A9, 0x03AA, 0x03AB, 0x03AC, 0x03AD, 0x03AE, 0x03AF,
    0x03B0, 0x03B1, 0x03B2, 0x03B3, 0x03B4, 0x03B5, 0x03B6, 0x03B7, 0x03B8, 0x03B9, 0x03BA, 0x03BB,
    0x03BC, 0x03BD, 0x03BE, 0x03BF, 0x03C0, 0x03C1, 0x03C2, 0x03C3, 0x03C4, 0x03C5, 0x03C6, 0x03C7,
    0x03C8, 0x03C9, 0x03CA, 0x03CB, 0x03CC, 0x03CD, 0x03CE, 0x00FF,
];
/// Windows-1254 0x80..=0xFF.
const CP1254: [u16; 128] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x008E, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x009E, 0x0178, 0x00A0, 0x00A1, 0x00A2, 0x00A3,
    0x00A4, 0x00A5, 0x00A6, 0x00A7, 0x00A8, 0x00A9, 0x00AA, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x00AF,
    0x00B0, 0x00B1, 0x00B2, 0x00B3, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00B8, 0x00B9, 0x00BA, 0x00BB,
    0x00BC, 0x00BD, 0x00BE, 0x00BF, 0x00C0, 0x00C1, 0x00C2, 0x00C3, 0x00C4, 0x00C5, 0x00C6, 0x00C7,
    0x00C8, 0x00C9, 0x00CA, 0x00CB, 0x00CC, 0x00CD, 0x00CE, 0x00CF, 0x011E, 0x00D1, 0x00D2, 0x00D3,
    0x00D4, 0x00D5, 0x00D6, 0x00D7, 0x00D8, 0x00D9, 0x00DA, 0x00DB, 0x00DC, 0x0130, 0x015E, 0x00DF,
    0x00E0, 0x00E1, 0x00E2, 0x00E3, 0x00E4, 0x00E5, 0x00E6, 0x00E7, 0x00E8, 0x00E9, 0x00EA, 0x00EB,
    0x00EC, 0x00ED, 0x00EE, 0x00EF, 0x011F, 0x00F1, 0x00F2, 0x00F3, 0x00F4, 0x00F5, 0x00F6, 0x00F7,
    0x00F8, 0x00F9, 0x00FA, 0x00FB, 0x00FC, 0x0131, 0x015F, 0x00FF,
];
/// Windows-1255 0x80..=0xFF.
const CP1255: [u16; 128] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x008A, 0x2039,
    0x008C, 0x008D, 0x008E, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x009A, 0x203A, 0x009C, 0x009D, 0x009E, 0x009F, 0x00A0, 0x00A1, 0x00A2, 0x00A3,
    0x20AA, 0x00A5, 0x00A6, 0x00A7, 0x00A8, 0x00A9, 0x00D7, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x00AF,
    0x00B0, 0x00B1, 0x00B2, 0x00B3, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00B8, 0x00B9, 0x00F7, 0x00BB,
    0x00BC, 0x00BD, 0x00BE, 0x00BF, 0x05B0, 0x05B1, 0x05B2, 0x05B3, 0x05B4, 0x05B5, 0x05B6, 0x05B7,
    0x05B8, 0x05B9, 0x00CA, 0x05BB, 0x05BC, 0x05BD, 0x05BE, 0x05BF, 0x05C0, 0x05C1, 0x05C2, 0x05C3,
    0x05F0, 0x05F1, 0x05F2, 0x05F3, 0x05F4, 0x00D9, 0x00DA, 0x00DB, 0x00DC, 0x00DD, 0x00DE, 0x00DF,
    0x05D0, 0x05D1, 0x05D2, 0x05D3, 0x05D4, 0x05D5, 0x05D6, 0x05D7, 0x05D8, 0x05D9, 0x05DA, 0x05DB,
    0x05DC, 0x05DD, 0x05DE, 0x05DF, 0x05E0, 0x05E1, 0x05E2, 0x05E3, 0x05E4, 0x05E5, 0x05E6, 0x05E7,
    0x05E8, 0x05E9, 0x05EA, 0x00FB, 0x00FC, 0x200E, 0x200F, 0x00FF,
];
/// Windows-1256 0x80..=0xFF.
const CP1256: [u16; 128] = [
    0x20AC, 0x067E, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0679, 0x2039,
    0x0152, 0x0686, 0x0698, 0x0688, 0x06AF, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x06A9, 0x2122, 0x0691, 0x203A, 0x0153, 0x200C, 0x200D, 0x06BA, 0x00A0, 0x060C, 0x00A2, 0x00A3,
    0x00A4, 0x00A5, 0x00A6, 0x00A7, 0x00A8, 0x00A9, 0x06BE, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x00AF,
    0x00B0, 0x00B1, 0x00B2, 0x00B3, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00B8, 0x00B9, 0x061B, 0x00BB,
    0x00BC, 0x00BD, 0x00BE, 0x061F, 0x06C1, 0x0621, 0x0622, 0x0623, 0x0624, 0x0625, 0x0626, 0x0627,
    0x0628, 0x0629, 0x062A, 0x062B, 0x062C, 0x062D, 0x062E, 0x062F, 0x0630, 0x0631, 0x0632, 0x0633,
    0x0634, 0x0635, 0x0636, 0x00D7, 0x0637, 0x0638, 0x0639, 0x063A, 0x0640, 0x0641, 0x0642, 0x0643,
    0x00E0, 0x0644, 0x00E2, 0x0645, 0x0646, 0x0647, 0x0648, 0x00E7, 0x00E8, 0x00E9, 0x00EA, 0x00EB,
    0x0649, 0x064A, 0x00EE, 0x00EF, 0x064B, 0x064C, 0x064D, 0x064E, 0x00F4, 0x064F, 0x0650, 0x00F7,
    0x0651, 0x00F9, 0x0652, 0x00FB, 0x00FC, 0x200E, 0x200F, 0x06D2,
];
/// Windows-1257 0x80..=0xFF.
const CP1257: [u16; 128] = [
    0x20AC, 0x0081, 0x201A, 0x0083, 0x201E, 0x2026, 0x2020, 0x2021, 0x0088, 0x2030, 0x008A, 0x2039,
    0x008C, 0x00A8, 0x02C7, 0x00B8, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x0098, 0x2122, 0x009A, 0x203A, 0x009C, 0x00AF, 0x02DB, 0x009F, 0x00A0, 0x00A1, 0x00A2, 0x00A3,
    0x00A4, 0x00A5, 0x00A6, 0x00A7, 0x00D8, 0x00A9, 0x0156, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x00C6,
    0x00B0, 0x00B1, 0x00B2, 0x00B3, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00F8, 0x00B9, 0x0157, 0x00BB,
    0x00BC, 0x00BD, 0x00BE, 0x00E6, 0x0104, 0x012E, 0x0100, 0x0106, 0x00C4, 0x00C5, 0x0118, 0x0112,
    0x010C, 0x00C9, 0x0179, 0x0116, 0x0122, 0x0136, 0x012A, 0x013B, 0x0160, 0x0143, 0x0145, 0x00D3,
    0x014C, 0x00D5, 0x00D6, 0x00D7, 0x0172, 0x0141, 0x015A, 0x016A, 0x00DC, 0x017B, 0x017D, 0x00DF,
    0x0105, 0x012F, 0x0101, 0x0107, 0x00E4, 0x00E5, 0x0119, 0x0113, 0x010D, 0x00E9, 0x017A, 0x0117,
    0x0123, 0x0137, 0x012B, 0x013C, 0x0161, 0x0144, 0x0146, 0x00F3, 0x014D, 0x00F5, 0x00F6, 0x00F7,
    0x0173, 0x0142, 0x015B, 0x016B, 0x00FC, 0x017C, 0x017E, 0x02D9,
];

/// SubRip text as WebVTT: the header, cues with `.` in their times (numbers and
/// position hints dropped), `<i>`, `<b>` and `<u>` kept, other markup dropped or
/// escaped. Blocks without a timing line are skipped.
pub fn srt_to_vtt(srt: &str) -> String {
    let mut out = String::with_capacity(srt.len() + 16);
    out.push_str("WEBVTT\n");
    let mut lines = srt.lines().map(|l| l.trim_end_matches('\r')).peekable();
    loop {
        while lines.next_if(|l| l.trim().is_empty()).is_some() {}
        let mut block = Vec::new();
        while let Some(line) = lines.next_if(|l| !l.trim().is_empty()) {
            block.push(line);
        }
        if block.is_empty() {
            return out;
        }
        let Some((at, timing)) = block
            .iter()
            .take(2)
            .enumerate()
            .find_map(|(i, l)| Some((i, cue_timing(l)?)))
        else {
            continue;
        };
        out.push('\n');
        out.push_str(&timing);
        out.push('\n');
        for line in &block[at + 1..] {
            cue_text(line, &mut out);
            out.push('\n');
        }
    }
}

/// `00:01:02,500 --> 00:01:04,000 X1:...` as `00:01:02.500 --> 00:01:04.000`.
fn cue_timing(line: &str) -> Option<String> {
    let (start, end) = line.split_once("-->")?;
    let start = timestamp(start.trim())?;
    let end = timestamp(end.split_whitespace().next()?)?;
    Some(format!("{} --> {}", clock(start), clock(end)))
}

/// `[h:]m:s[,.]fraction` in milliseconds.
fn timestamp(text: &str) -> Option<u64> {
    let (hms, fraction) = text.rsplit_once([',', '.']).unwrap_or((text, ""));
    let number = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    let parts: Vec<u64> = hms.split(':').map(number).collect::<Option<_>>()?;
    let (h, m, s) = match parts.as_slice() {
        [h, m, s] => (*h, *m, *s),
        [m, s] => (0, *m, *s),
        _ => return None,
    };
    // Digits only (checked before slicing: the text is untrusted), extra
    // digits past milliseconds dropped.
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms = match fraction.len() {
        0 => 0,
        1..=3 => number(fraction)? * 10u64.pow(3 - fraction.len() as u32),
        _ => number(&fraction[..3])?,
    };
    h.checked_mul(3_600_000)?
        .checked_add(m.checked_mul(60_000)?)?
        .checked_add(s.checked_mul(1000)?)?
        .checked_add(ms)
}

fn clock(ms: u64) -> String {
    let (h, m, s, ms) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

/// A line of cue text into `out`: `<i>`, `<b>`, `<u>` kept, `<font>` and ASS
/// override blocks (`{\an8}`) dropped, `&`, a stray `<` and `-->` escaped.
fn cue_text(line: &str, out: &mut String) {
    let mut rest = line;
    while let Some(c) = rest.chars().next() {
        match c {
            '{' if rest.starts_with("{\\") => {
                rest = rest.find('}').map_or("", |end| &rest[end + 1..]);
                continue;
            }
            '<' => {
                if let Some(end) = rest.find('>') {
                    let tag = rest[1..end].trim();
                    let closing = tag.starts_with('/');
                    let name = tag
                        .trim_start_matches('/')
                        .split_whitespace()
                        .next()
                        .unwrap_or("");
                    let kept = ["i", "b", "u"].into_iter().find(|n| same(n, name));
                    if kept.is_some() || same(name, "font") {
                        if let Some(name) = kept {
                            out.push_str(if closing { "</" } else { "<" });
                            out.push_str(name);
                            out.push('>');
                        }
                        rest = &rest[end + 1..];
                        continue;
                    }
                }
                out.push_str("&lt;");
            }
            '&' => out.push_str("&amp;"),
            '>' if out.ends_with("--") => out.push_str("&gt;"),
            c => out.push(c),
        }
        rest = &rest[c.len_utf8()..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(paths: &[&str]) -> Vec<StoredFile> {
        paths
            .iter()
            .map(|p| StoredFile {
                path: p.split('/').map(str::to_owned).collect(),
                len: 100,
                padding: p.starts_with(".pad"),
            })
            .collect()
    }

    fn summary(subs: &[Subtitle]) -> Vec<(u32, Option<&'static str>, &str)> {
        subs.iter()
            .map(|s| (s.file, s.lang, s.label.as_str()))
            .collect()
    }

    #[test]
    fn matches_by_stem_and_language_beside_and_in_subs_folders() {
        let list = files(&[
            "Show.S01E01.mkv",
            "Show.S01E01.en.srt",
            "Show.S01E01.srt",
            "show.s01e01.RUS.forced.srt",
            "Show.S01E02.mkv",
            "Subs/Show.S01E02.English.SDH.srt",
            "Subs/Show.S01E02/3_Deutsch.srt",
            "Subs/Show.S01E02/2_French.vtt",
            "Show.S01E02.ass",
            "Show.S01E10.srt",
            "notes.txt",
        ]);
        let subs = subtitles_of(&list);
        assert_eq!(subs.len(), list.len());
        // The one named like the video first, then by label.
        assert_eq!(
            summary(&subs[0]),
            [
                (2, None, "Subtitles"),
                (1, Some("en"), "English"),
                (3, Some("ru"), "Russian (forced)")
            ]
        );
        // An unknown word stays as written; ASS is listed, not converted.
        assert_eq!(
            summary(&subs[4]),
            [
                (8, None, "Subtitles (ASS)"),
                (6, None, "3_Deutsch"),
                (5, Some("en"), "English (SDH)"),
                (7, Some("fr"), "French")
            ]
        );
        assert_eq!(subs[4][0].format, "ass");
        assert!(!subs[4][0].webvtt() && subs[4][1].webvtt());
        // Not a video: nothing attached; E10 has no video.
        assert!(
            subs.iter()
                .enumerate()
                .all(|(i, s)| s.is_empty() || i == 0 || i == 4)
        );
    }

    #[test]
    fn a_single_video_takes_every_subtitle() {
        let list = files(&[
            "Movie (2019)/Movie.2019.1080p.mkv",
            "Movie (2019)/Subs/English.srt",
            "Movie (2019)/Subs/Spa.srt",
            "Other/x.srt",
            ".pad/0",
        ]);
        let subs = subtitles_of(&list);
        assert_eq!(
            summary(&subs[0]),
            [
                (1, Some("en"), "English"),
                (2, Some("es"), "Spanish"),
                (3, None, "x")
            ]
        );
        // Two videos: an unrelated subtitle belongs to neither.
        let list = files(&["a.mkv", "b.mp4", "Subs/English.srt"]);
        assert!(subtitles_of(&list).iter().all(Vec::is_empty));
        // A longer video name is not a prefix match of a shorter one.
        let list = files(&["E1.mkv", "E10.mkv", "E10.en.srt", "E1.en.srt"]);
        let subs = subtitles_of(&list);
        assert_eq!(summary(&subs[0]), [(3, Some("en"), "English")]);
        assert_eq!(summary(&subs[1]), [(2, Some("en"), "English")]);
    }

    #[test]
    fn a_subtitle_belongs_to_the_longest_video_name_it_starts_with() {
        let list = files(&[
            "Toy Story.mkv",
            "Toy Story 2.mkv",
            "Toy Story.srt",
            "Toy Story 2.srt",
            "Toy Story 2.en.srt",
            "Movie.mkv",
            "Movie.Extended.mkv",
            "Movie.Extended.srt",
            "Movie.ar.srt",
            "Movie.en.srt",
            "Movie.srt",
        ]);
        let subs = subtitles_of(&list);
        assert_eq!(summary(&subs[0]), [(2, None, "Subtitles")]);
        assert_eq!(
            summary(&subs[1]),
            [(3, None, "Subtitles"), (4, Some("en"), "English")]
        );
        assert_eq!(
            summary(&subs[5]),
            [
                (10, None, "Subtitles"),
                (8, Some("ar"), "Arabic"),
                (9, Some("en"), "English")
            ]
        );
        assert_eq!(summary(&subs[6]), [(7, None, "Subtitles")]);
        // VLC's one: the viewer's language, else the one named like the video.
        assert_eq!(preferred(&subs[5], Some("en")).map(|s| s.file), Some(9));
        assert_eq!(preferred(&subs[5], Some("EN")).map(|s| s.file), Some(9));
        assert_eq!(preferred(&subs[5], Some("ja")).map(|s| s.file), Some(10));
        assert_eq!(preferred(&subs[5], None).map(|s| s.file), Some(10));
        assert_eq!(preferred(&[], Some("en")), None);
    }

    #[test]
    fn a_stray_subtitle_goes_to_the_one_video_that_is_not_a_sample() {
        let list = files(&[
            "Movie/Movie.2019.mkv",
            "Movie/Sample/movie-sample.mkv",
            "Movie/Subs/English.srt",
        ]);
        let subs = subtitles_of(&list);
        assert_eq!(summary(&subs[0]), [(2, Some("en"), "English")]);
        assert!(subs[1].is_empty());
        let list = files(&["Movie.mkv", "movie.sample.mkv", "English.srt"]);
        assert_eq!(
            summary(&subtitles_of(&list)[0]),
            [(2, Some("en"), "English")]
        );
        // Two that are not samples: neither.
        let list = files(&["a.mkv", "b.mkv", "sample.mkv", "English.srt"]);
        assert!(subtitles_of(&list).iter().all(Vec::is_empty));
    }

    #[test]
    fn matching_is_linear_in_the_file_count() {
        // 40,000 videos and their subtitles in one folder: pairing every
        // subtitle with every video would take minutes.
        const N: usize = 20_000;
        let names: Vec<String> = (0..N)
            .flat_map(|i| [format!("v{i}.mkv"), format!("v{i}.en.srt")])
            .collect();
        let list = files(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let started = std::time::Instant::now();
        let subs = subtitles_of(&list);
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        assert!(
            (0..N).all(|i| summary(&subs[2 * i]) == [((2 * i + 1) as u32, Some("en"), "English")])
        );
    }

    #[test]
    fn srt_becomes_webvtt() {
        let srt = "\u{feff}1\r\n00:00:01,500 --> 00:00:03,000 X1:10 X2:20\r\n<i>Hello</i> & <font color=\"#fff\">bye</font>\r\n{\\an8}Top <3 --> x\r\n\r\n\r\n2\n0:00:04.5 --> 0:01:05,25\nSecond\n\nno timing here\n\n3\n01:00:00,000 --> 01:00:01,000\n";
        let vtt = srt_to_vtt(&decode(srt.as_bytes().to_vec(), None));
        assert_eq!(
            vtt,
            "WEBVTT\n\n00:00:01.500 --> 00:00:03.000\n<i>Hello</i> &amp; bye\nTop &lt;3 --&gt; x\n\n00:00:04.500 --> 00:01:05.250\nSecond\n\n01:00:00.000 --> 01:00:01.000\n"
        );
        assert_eq!(srt_to_vtt(""), "WEBVTT\n");
        assert_eq!(timestamp("1:2:3,4567"), Some(3_723_456));
        assert_eq!(timestamp("12:x3,000"), None);
    }

    #[test]
    fn a_multibyte_fraction_is_not_a_time() {
        // From torrent content (cp1252 0x80 decodes to a three-byte '€'):
        // slicing it at three bytes would panic the request.
        assert_eq!(timestamp("00:00:01,1€"), None);
        assert_eq!(timestamp("00:00:01,123€"), None);
        assert_eq!(timestamp("00:00:01,é"), None);
        let srt = decode(b"1\r\n00:00:01,1\x80 --> 00:00:02,000\r\nx\r\n\r\n2\r\n00:00:03,000 --> 00:00:04,000\r\ny\r\n".to_vec(), None);
        assert_eq!(
            srt_to_vtt(&srt),
            "WEBVTT\n\n00:00:03.000 --> 00:00:04.000\ny\n"
        );
    }

    #[test]
    fn legacy_encodings_are_decoded() {
        // "Привет, мир" in Windows-1251.
        let cp1251 = [
            0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2, b',', b' ', 0xEC, 0xE8, 0xF0, b' ', 0xB8, 0xEB,
            0xEA, 0xE0,
        ];
        assert_eq!(decode(cp1251.to_vec(), None), "Привет, мир ёлка");
        // "Café déjà vu – €5" in Windows-1252.
        let cp1252 = b"Caf\xE9 d\xE9j\xE0 vu \x96 \x805";
        assert_eq!(decode(cp1252.to_vec(), None), "Café déjà vu – €5");
        // UTF-16 with a byte-order mark.
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("Hi ё".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(decode(utf16, None), "Hi ё");
        assert_eq!(decode("ok ✓".as_bytes().to_vec(), None), "ok ✓");
        assert_eq!(decode(b"\xEF\xBB\xBFok".to_vec(), None), "ok");
    }

    #[test]
    fn the_name_language_picks_the_legacy_code_page() {
        // "Zażółć gęślą" in Windows-1250, read as Windows-1252 without a hint.
        let cp1250 = b"Za\xBF\xF3\xB3\xE6 g\xEA\x9Cl\xB9".to_vec();
        assert_eq!(decode(cp1250.clone(), Some("pl")), "Zażółć gęślą");
        assert_ne!(decode(cp1250, None), "Zażółć gęślą");
        // "Γειά" in Windows-1253, which looks Cyrillic without a hint.
        let cp1253 = b"\xC3\xE5\xE9\xDC".to_vec();
        assert_eq!(decode(cp1253.clone(), Some("el")), "Γειά");
        assert_eq!(decode(cp1253, None), "ГейЬ");
        // "שלום" in Windows-1255, "مرحبا" in Windows-1256, "Ağ" in Windows-1254.
        assert_eq!(decode(b"\xF9\xEC\xE5\xED".to_vec(), Some("he")), "שלום");
        assert_eq!(
            decode(b"\xE3\xD1\xCD\xC8\xC7".to_vec(), Some("ar")),
            "مرحبا"
        );
        assert_eq!(decode(b"A\xF0".to_vec(), Some("tr")), "Ağ");
        // UTF-8 never goes through a code page.
        assert_eq!(decode("Zażółć".as_bytes().to_vec(), Some("pl")), "Zażółć");
        assert_eq!(name_language("Movie.2019.pl"), Some("pl"));
        assert_eq!(name_language("2_Polish"), Some("pl"));
        assert_eq!(name_language("Movie.Greek.forced"), Some("el"));
        // Only the last word counts: a title word is not a language.
        assert_eq!(name_language("Be.Kind.Rewind"), None);
        assert_eq!(name_language("Movie"), None);
    }
}

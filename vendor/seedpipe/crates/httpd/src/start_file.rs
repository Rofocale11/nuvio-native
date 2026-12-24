//! Where playback of a torrent starts when no file is named and none stopped
//! part-way: after the last file watched, else at the first episode or the film.
//! The CLI, the web console, the API (`POST /api/v1/play`, `GET /stream?link=`)
//! and, with its own copy (`StartFile.java`), the TV app follow this one rule;
//! `testdata/start_file.txt` holds the cases both copies must pass.
//! [`start_file`] puts the whole choice together.

use std::collections::HashMap;

use crate::content_type;

/// A media file as [`next_up`] and [`first_file`] see it.
#[derive(Clone, Copy, Debug)]
pub struct Playable<'a> {
    /// Its path in the torrent, folders joined with `/`.
    pub path: &'a str,
    pub len: u64,
    /// Watched to the end: marked so, or its resume mark is at the end.
    pub watched: bool,
}

/// Of media files in play order, the position of the one after the last one
/// watched to the end: by order, not by time, so watching an early episode
/// again does not move it back. `None` when none is watched or the last one
/// is. Samples and extras (see [`main_files`]) neither count nor come next.
pub fn next_up(ordered: &[Playable<'_>]) -> Option<usize> {
    let main = main_files(ordered, &series(ordered));
    let last = main.iter().rposition(|&i| ordered[i].watched)?;
    main.get(last + 1).copied()
}

/// Of media files in play order, the position of the one to start with: the
/// first numbered episode (`S01E01`); else the film, a video over twice the
/// size of every other, unless it is one of a series or beside one; else the
/// first file. Samples and extras (see [`main_files`]) are passed over. `None`
/// only without files.
pub fn first_file(ordered: &[Playable<'_>]) -> Option<usize> {
    let series = series(ordered);
    let main = main_files(ordered, &series);
    let first = main.first().copied();
    let numbered = main
        .iter()
        .find(|&&i| season_episode(ordered[i].path).is_some());
    if numbered.is_some() {
        return numbered.copied();
    }
    let largest = main.iter().copied().max_by_key(|&i| ordered[i].len)?;
    let home = folder(ordered[largest].path);
    let film = main.iter().all(|&i| {
        let file = &ordered[i];
        let own = folder(file.path);
        // Extras lie deeper than the film, so a series there says nothing,
        // unless its folders count up too ("Season 1", "Season 2").
        let extras = own.len() > home.len() && own.starts_with(home) && !series[i].folder;
        let beside = series[i].number.is_some() && !extras;
        is_video(file.path) && !beside && (i == largest || file.len < ordered[largest].len / 2)
    });
    if film { Some(largest) } else { first }
}

/// A file of a torrent as [`start_file`] sees it.
#[derive(Clone, Copy, Debug)]
pub struct TorrentFile<'a> {
    /// Its path in the torrent, folders joined with `/`.
    pub path: &'a str,
    pub len: u64,
    /// A padding file, which is never picked.
    pub padding: bool,
    /// Watched to the end: marked so, or its resume mark is at the end.
    pub watched: bool,
    /// Stopped part-way and worth resuming: when that mark was saved.
    pub stopped_at: Option<u64>,
}

/// Which of `files` (a position in it) to play when none is named: the file
/// stopped part-way most recently; else, among media files in natural order of
/// their paths, the one after the last watched ([`next_up`]), else the first
/// episode or the film ([`first_file`]); else, without media, the largest file.
/// `None` only without a file that is not padding.
pub fn start_file(files: &[TorrentFile<'_>]) -> Option<usize> {
    let real = || (0..files.len()).filter(|&i| !files[i].padding);
    if let Some((_, i)) = real()
        .filter_map(|i| files[i].stopped_at.map(|at| (at, i)))
        .max_by_key(|&(at, _)| at)
    {
        return Some(i);
    }
    let mut media: Vec<usize> = real()
        .filter(|&i| {
            files[i]
                .path
                .rsplit('/')
                .next()
                .is_some_and(crate::is_media)
        })
        .collect();
    media.sort_by(|&a, &b| crate::natural_cmp(files[a].path, files[b].path));
    let ordered: Vec<Playable<'_>> = media
        .iter()
        .map(|&i| Playable {
            path: files[i].path,
            len: files[i].len,
            watched: files[i].watched,
        })
        .collect();
    if let Some(at) = next_up(&ordered).or_else(|| first_file(&ordered)) {
        return Some(media[at]);
    }
    // The first of equal sizes, so the choice is stable.
    real().max_by(|&i, &j| files[i].len.cmp(&files[j].len).then(j.cmp(&i)))
}

/// [`start_file`] over a torrent's stored files and its watch record: the
/// file index the API plays when the request names none.
pub(crate) fn start_file_of(
    files: &[seedpipe_engine::StoredFile],
    record: Option<&seedpipe_engine::TorrentRecord>,
) -> Option<u32> {
    let paths: Vec<String> = files.iter().map(|f| f.path.join("/")).collect();
    let view: Vec<TorrentFile<'_>> = files
        .iter()
        .zip(&paths)
        .enumerate()
        .map(|(i, (f, path))| {
            let mark = record.and_then(|r| r.resume_of(i as u32));
            TorrentFile {
                path,
                len: f.len,
                padding: f.padding,
                watched: record.is_some_and(|r| r.watched_at(i as u32).is_some())
                    || mark.is_some_and(|m| m.is_finished(f.len)),
                stopped_at: mark.filter(|m| m.in_progress(f.len)).map(|m| m.at),
            }
        })
        .collect();
    start_file(&view).map(|i| i as u32)
}

/// The positions of the files a torrent is about, in order. Beside videos,
/// these are not: separate sound tracks (`.mka`, `.ac3`, `.dts`); other audio,
/// when the videos are over four times its size (a film's soundtrack), unless
/// some of it was played to the end and no video was (an album with a DVD); the
/// menus of a DVD; season 0 beside other seasons; and videos named as a sample
/// or an extra. By name and not by size: a lecture, or a season in lower
/// quality, can be a fraction of another file. All files when none is left.
fn main_files(ordered: &[Playable<'_>], series: &[Series]) -> Vec<usize> {
    let all = || (0..ordered.len()).collect::<Vec<_>>();
    if !ordered.iter().any(|f| is_video(f.path)) {
        return all();
    }
    let (mut audio, mut video, mut listened) = (0u64, 0u64, false);
    for file in ordered.iter().filter(|f| !is_track(f.path)) {
        if is_video(file.path) {
            video = video.saturating_add(file.len);
        } else {
            audio = audio.saturating_add(file.len);
            listened |= file.watched;
        }
    }
    let watched = ordered.iter().any(|f| f.watched && is_video(f.path));
    if audio > video / 4 || (listened && !watched) {
        return all()
            .into_iter()
            .filter(|&i| !is_track(ordered[i].path))
            .collect();
    }
    let number: Vec<Option<(u32, u32)>> = ordered.iter().map(|f| season_episode(f.path)).collect();
    let seasons = (0..ordered.len())
        .any(|i| is_video(ordered[i].path) && number[i].is_some_and(|(season, _)| season > 0));
    let main: Vec<usize> = all()
        .into_iter()
        .filter(|&i| {
            let file = &ordered[i];
            if !is_video(file.path)
                || is_menu(file.path)
                || (seasons && number[i].is_some_and(|(s, _)| s == 0))
            {
                return false;
            }
            // A show's own name may have such a word ("Trailer Park Boys"):
            // a numbered episode is a sample only beside the larger real one,
            // and then by its whole name ("S01E01-Sample").
            let title = series[i].number.filter(|_| number[i].is_none());
            !named_extra(file.path, title)
                || (number[i].is_some()
                    && !(0..ordered.len())
                        .any(|j| number[j] == number[i] && ordered[j].len > file.len))
        })
        .collect();
    if main.is_empty() { all() } else { main }
}

/// Whether a folder or the file is named as a sample or an extra. Words after
/// a number that tells it from its neighbours are a title: "07 - Bonus
/// exercises" and "Lecture 2 - Sample Spaces" are part of a course. `number` is
/// where that number starts in the file's name (see [`series`]); without one
/// the whole name counts.
fn named_extra(path: &str, number: Option<usize>) -> bool {
    const NAMES: [&str; 26] = [
        "sample",
        "samples",
        "trailer",
        "trailers",
        "teaser",
        "teasers",
        "extra",
        "extras",
        "bonus",
        "featurette",
        "featurettes",
        "special features",
        "behind the scenes",
        "making of",
        "deleted scenes",
        "ncop",
        "nced",
        "трейлер",
        "трейлеры",
        "сэмпл",
        "семпл",
        "бонус",
        "бонусы",
        "доп материалы",
        "дополнительные материалы",
        "вырезанные сцены",
    ];
    let named = |text: &str| {
        let mut words = String::from(" ");
        for c in text.chars() {
            if c.is_alphabetic() {
                words.push(c);
            } else if !words.ends_with(' ') {
                words.push(' ');
            }
        }
        if !words.ends_with(' ') {
            words.push(' ');
        }
        NAMES
            .iter()
            .any(|name| words.contains(&format!(" {name} ")))
    };
    let path = path.to_lowercase();
    let (folders, name) = path.rsplit_once('/').unwrap_or(("", &path));
    named(&name[..number.unwrap_or(name.len())])
        || folders.split('/').any(|part| {
            // "Section 2 Bonus", but not "The Film 1999 Extras".
            let number = numbers(part).find(|n| n.digits <= 3);
            named(&part[..number.map_or(part.len(), |n| n.at)])
        })
}

/// How a file is numbered among its neighbours, as lectures, parts and episodes
/// without a season are.
#[derive(Clone, Copy, Default)]
struct Series {
    /// Where its number starts in its name (in lower case): another file in its
    /// folder has the same text before a different number. Or 0 for the only
    /// file of a numbered folder, when its name starts with a number.
    number: Option<usize>,
    /// Its folder is numbered the same way among the folders beside it.
    folder: bool,
}

fn series(ordered: &[Playable<'_>]) -> Vec<Series> {
    let names: Vec<String> = ordered.iter().map(|f| f.path.to_lowercase()).collect();
    // The text before a number, of a file or of a folder: the first number seen
    // there, and whether another one was.
    let mut seen: HashMap<(bool, &str), (u32, bool)> = HashMap::new();
    // The first few numbers of the last part of a path: hashes and codecs at
    // the end say nothing, nor do resolutions ("1080p").
    let runs = |path: &str| {
        let name = path.rfind('/').map_or(0, |at| at + 1);
        let runs: Vec<(usize, u32)> = numbers(&path[name..])
            .take(4)
            .filter(|n| n.digits <= 4 && !path[name + n.at + n.digits..].starts_with('p'))
            .map(|n| (name + n.at, n.value))
            .collect();
        (name, runs)
    };
    // The folder of a path, without its last `/`; `None` at the top.
    let parent = |path: &str| path.rfind('/');
    for path in &names {
        for (is_folder, part) in [(false, Some(path.len())), (true, parent(path))] {
            let Some(part) = part else { continue };
            for (at, value) in runs(&path[..part]).1 {
                let known = seen
                    .entry((is_folder, &path[..at]))
                    .or_insert((value, false));
                known.1 |= known.0 != value;
            }
        }
    }
    let number = |is_folder: bool, path: &str| {
        let (name, runs) = runs(path);
        runs.into_iter()
            .find(|(at, _)| {
                seen.get(&(is_folder, &path[..*at]))
                    .is_some_and(|known| known.1)
            })
            .map(|(at, _)| at - name)
    };
    names
        .iter()
        .map(|path| {
            let folder = parent(path).is_some_and(|at| number(true, &path[..at]).is_some());
            let name = path.rfind('/').map_or(0, |at| at + 1);
            let alone = folder && numbers(&path[name..]).any(|n| n.at == 0 && n.digits <= 3);
            Series {
                number: number(false, path).or(alone.then_some(0)),
                folder,
            }
        })
        .collect()
}

/// A run of digits in a name.
struct Number {
    at: usize,
    digits: usize,
    /// Its last nine digits at most, so it cannot overflow.
    value: u32,
}

fn numbers(name: &str) -> impl Iterator<Item = Number> + '_ {
    let bytes = name.as_bytes();
    let mut at = 0;
    std::iter::from_fn(move || {
        at += bytes[at..].iter().position(u8::is_ascii_digit)?;
        let start = at;
        at += bytes[at..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
        let value = bytes[start.max(at.saturating_sub(9))..at]
            .iter()
            .fold(0, |n, d| n * 10 + u32::from(d - b'0'));
        Some(Number {
            at: start,
            digits: at - start,
            value,
        })
    })
}

/// The folder part of a path, with its last `/`; empty at the top.
fn folder(path: &str) -> &str {
    &path[..path.rfind('/').map_or(0, |at| at + 1)]
}

/// A menu of a DVD, beside its film: `VIDEO_TS.VOB`, `VTS_01_0.VOB`.
fn is_menu(path: &str) -> bool {
    let name = path[folder(path).len()..].to_ascii_lowercase();
    name == "video_ts.vob" || (name.starts_with("vts_") && name.ends_with("_0.vob"))
}

/// A separate sound track of a video beside it, as dubs come.
fn is_track(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, ext)| {
        ["mka", "ac3", "dts"]
            .iter()
            .any(|track| ext.eq_ignore_ascii_case(track))
    })
}

fn is_video(path: &str) -> bool {
    content_type(path).starts_with("video/")
}

/// The season and episode a file's name states: `S01E03` (also `S01.E03`,
/// `S01 E03`), else `1x03` when it is not part of a longer number
/// (`1920x1080`). As the TV app reads them (`Episodes.java`).
fn season_episode(path: &str) -> Option<(u32, u32)> {
    let name = path.rsplit('/').next().unwrap_or(path).as_bytes();
    let digits = |at: usize| {
        name[at.min(name.len())..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count()
    };
    let is = |at: usize, c: u8| name.get(at).is_some_and(|x| x.eq_ignore_ascii_case(&c));
    let number = |at: usize, len: usize| {
        name[at..at + len]
            .iter()
            .fold(0, |n, d| n * 10 + u32::from(d - b'0'))
    };
    let sxe = |at: usize| {
        let season = digits(at + 1);
        if !is(at, b's') || !(1..=2).contains(&season) {
            return None;
        }
        let mut e = at + 1 + season;
        if name.get(e).is_some_and(|c| b" ._-".contains(c)) {
            e += 1;
        }
        let episode = digits(e + 1).min(3);
        (is(e, b'e') && episode > 0).then(|| (number(at + 1, season), number(e + 1, episode)))
    };
    let nxn = |at: usize| {
        let season = digits(at);
        let x = at + season;
        let episode = digits(x + 1);
        (!(at > 0 && name[at - 1].is_ascii_digit())
            && (1..=2).contains(&season)
            && is(x, b'x')
            && (2..=3).contains(&episode))
        .then(|| (number(at, season), number(x + 1, episode)))
    };
    (0..name.len())
        .find_map(sxe)
        .or_else(|| (0..name.len()).find_map(nxn))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::natural_cmp;

    #[test]
    fn start_file_resumes_then_follows_the_shared_rule() {
        let file = |path, len| TorrentFile {
            path,
            len,
            padding: false,
            watched: false,
            stopped_at: None,
        };
        let mut season = vec![
            file("Show/S01E10.mkv", 1000),
            file("Show/S01E02.mkv", 900),
            file("Show/S01E01.mkv", 950),
            file("Show/sample.mkv", 10),
            file("Show/notes.nfo", 5),
        ];
        assert_eq!(
            start_file(&season),
            Some(2),
            "the first episode, not the largest"
        );
        season[2].watched = true;
        assert_eq!(
            start_file(&season),
            Some(1),
            "the one after the last watched"
        );
        season[0].stopped_at = Some(5);
        season[4].stopped_at = Some(9);
        assert_eq!(start_file(&season), Some(4), "the latest stopped part-way");
        let film = [
            file("Film/sample.mkv", 50),
            file("Film/Film.mkv", 5000),
            file("Film/Film.srt", 9000),
        ];
        assert_eq!(start_file(&film), Some(1), "the film, not its sample");
        let mut docs = vec![file("a.txt", 5), file("b.pdf", 50), file(".pad", 500)];
        docs[2].padding = true;
        assert_eq!(start_file(&docs), Some(1), "the largest file without media");
        docs[2].stopped_at = Some(1);
        assert_eq!(start_file(&docs), Some(1), "padding is never picked");
        assert_eq!(start_file(&docs[2..]), None);
    }

    /// The cases the TV app's rule passes too (`StartFileTest.java`).
    #[test]
    fn start_file_cases_shared_with_the_tv_app() {
        let mut cases = 0;
        let mut name = "";
        let mut listed: Vec<(u64, bool, &str)> = Vec::new();
        for line in include_str!("../testdata/start_file.txt").lines() {
            let Some((word, rest)) = line.split_once(' ').filter(|(w, _)| *w != "#") else {
                continue;
            };
            match word {
                "case" => (name, listed) = (rest, Vec::new()),
                "next" | "first" => {
                    listed.sort_by(|a, b| natural_cmp(a.2, b.2));
                    let ordered: Vec<Playable<'_>> = listed
                        .iter()
                        .map(|&(len, watched, path)| Playable { path, len, watched })
                        .collect();
                    let path = |at: Option<usize>| at.map(|i| ordered[i].path);
                    let next = path(next_up(&ordered));
                    if word == "next" {
                        assert_eq!(next, Some(rest), "{name}");
                    } else {
                        assert_eq!(next, None, "{name}: nothing to go on from");
                        assert_eq!(path(first_file(&ordered)), Some(rest), "{name}");
                    }
                    cases += 1;
                }
                size => {
                    let path = rest.trim_start_matches('*');
                    let size: u64 = size.parse().unwrap_or_else(|e| panic!("{line}: {e}"));
                    listed.push((size * 1_000_000, path != rest, path));
                }
            }
        }
        assert!(cases > 20, "{cases} cases read");
        assert_eq!((next_up(&[]), first_file(&[])), (None, None));
    }

    /// As `EpisodesTest.java` has it.
    #[test]
    fn season_and_episode_of_a_name() {
        for (path, expected) in [
            ("Show/Show.S01E03.1080p.mkv", Some((1, 3))),
            ("show s1.e2.mkv", Some((1, 2))),
            ("Show S02 E010.mkv", Some((2, 10))),
            ("Show 1x03.avi", Some((1, 3))),
            ("Show.S00E01.mkv", Some((0, 1))),
            ("Film.1920x1080.mkv", None),
            ("Show.S123E01.mkv", None),
            ("S01E01/Trailer.mkv", None),
            ("Show S01.mkv", None),
            ("Files", None),
            ("s", None),
            ("1x", None),
            ("S01E", None),
            ("Серия s01e02.mkv", Some((1, 2))),
            ("", None),
        ] {
            assert_eq!(season_episode(path), expected, "{path}");
        }
    }
}

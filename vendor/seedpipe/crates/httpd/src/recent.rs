//! What a user can report without a terminal or logcat: the host's last
//! warnings, errors and notes (service starts, memory pressure), this run's
//! and the previous run's, and what the host recorded about its own stops.
//!
//! This run's lines are kept in memory and, once the host names a directory
//! ([`keep_in`]), in `events.log` there, so they survive the process being
//! killed: the next run shows them as the previous run and says whether it
//! ended with a clean stop. Lines are few (warnings are rare), so each is
//! written as it comes, unbuffered and without `fsync`: a kill loses nothing
//! the kernel already has.

use std::{
    collections::VecDeque,
    fs::File,
    io::{Seek as _, Write as _},
    path::Path,
    sync::{Mutex, MutexGuard, PoisonError},
};

/// Lines kept per run, the longest one in bytes, and the file size at which
/// it is rewritten from the lines kept: about 12 KiB in memory at most.
const LINES: usize = 40;
const LINE_MAX: usize = 300;
const FILE_MAX: usize = 32 * 1024;
/// Longest host stops text kept, in bytes: ten lines and their descriptions fit.
const STOPS_MAX: usize = 4096;
/// The note a clean stop leaves; a previous run without it at the end was
/// killed or crashed.
const STOPPED: &str = "stopped";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Note,
    Warn,
    Error,
}

impl Level {
    fn word(self) -> &'static str {
        match self {
            Self::Note => "NOTE",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }

    fn of(word: &str) -> Option<Self> {
        [Self::Note, Self::Warn, Self::Error]
            .into_iter()
            .find(|level| level.word() == word)
    }
}

struct Line {
    at: u64,
    level: Level,
    text: String,
}

impl Line {
    /// As stored: `1797455640 WARN text`.
    fn stored(&self) -> String {
        format!("{} {} {}\n", self.at, self.level.word(), self.text)
    }

    fn parse(stored: &str) -> Option<Self> {
        let (at, rest) = stored.split_once(' ')?;
        let (level, text) = rest.split_once(' ').unwrap_or((rest, ""));
        Some(Self {
            at: at.parse().ok()?,
            level: Level::of(level)?,
            text: text.to_owned(),
        })
    }

    /// As shown at `now` (Unix seconds): `-2h5m WARN text`.
    fn shown(&self, now: u64, out: &mut String) {
        use std::fmt::Write as _;
        let age = now.saturating_sub(self.at);
        let _ = match age {
            0..60 => write!(out, "-{age}s"),
            60..3600 => write!(out, "-{}m", age / 60),
            3600..86400 => write!(out, "-{}h{}m", age / 3600, age % 3600 / 60),
            _ => write!(out, "-{}d{}h", age / 86400, age % 86400 / 3600),
        };
        let _ = writeln!(out, " {} {}", self.level.word(), self.text);
    }
}

struct Recent {
    lines: VecDeque<Line>,
    previous: Vec<Line>,
    file: Option<File>,
    written: usize,
    stops: String,
}

static RECENT: Mutex<Recent> = Mutex::new(Recent {
    lines: VecDeque::new(),
    previous: Vec::new(),
    file: None,
    written: 0,
    stops: String::new(),
});

fn recent() -> MutexGuard<'static, Recent> {
    RECENT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `text` cut to `max` bytes at a character boundary.
fn cut(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

impl Recent {
    fn push(&mut self, level: Level, text: &str) {
        let line = Line {
            at: crate::auth::unix_seconds().unwrap_or_default(),
            level,
            text: cut(text, LINE_MAX).replace('\n', " "),
        };
        if self.lines.len() >= LINES {
            self.lines.pop_front();
        }
        let stored = line.stored();
        self.lines.push_back(line);
        let Some(file) = &mut self.file else {
            return;
        };
        // Past the size limit, start the file over with the lines kept.
        let result = if self.written + stored.len() > FILE_MAX {
            let all: String = self.lines.iter().map(Line::stored).collect();
            self.written = all.len();
            file.set_len(0)
                .and_then(|()| file.rewind())
                .and_then(|()| file.write_all(all.as_bytes()))
        } else {
            self.written += stored.len();
            file.write_all(stored.as_bytes())
        };
        if result.is_err() {
            // A full or vanished disk: keep to memory, and never log from here.
            self.file = None;
        }
    }
}

/// Keep this run's lines in `dir/events.log` from now on, those already
/// noted included, and read the file a previous run left there as the
/// previous run. The first call in a process counts; later ones (the TV app
/// restarts its engine in place) change nothing.
pub fn keep_in(dir: &Path) {
    let mut recent = recent();
    if recent.file.is_some() {
        return;
    }
    let path = dir.join("events.log");
    if let Ok(old) = std::fs::read_to_string(&path) {
        let mut previous: Vec<Line> = old.lines().filter_map(Line::parse).collect();
        let extra = previous.len().saturating_sub(LINES);
        previous.drain(..extra);
        recent.previous = previous;
    }
    let Ok(mut file) = File::create(&path) else {
        return;
    };
    let all: String = recent.lines.iter().map(Line::stored).collect();
    if file.write_all(all.as_bytes()).is_ok() {
        recent.written = all.len();
        recent.file = Some(file);
    }
}

/// Keep a warning (or an error) the host logged. Hosts call it from their
/// log sink: it takes one short lock and never logs.
pub fn note_log(error: bool, text: &str) {
    recent().push(if error { Level::Error } else { Level::Warn }, text);
}

/// Keep something worth knowing in a problem report that is no warning: the
/// host started, Android asked for memory, the service was restarted.
pub fn note_event(text: &str) {
    recent().push(Level::Note, text);
}

/// Note a clean stop, so the next run does not call this one killed.
pub fn note_stopped() {
    note_event(STOPPED);
}

/// Set what the host recorded about its own earlier stops (the TV app: since
/// when it runs and why Android ended it before), in the host's language.
pub fn set_host_stops(text: &str) {
    cut(text, STOPS_MAX).trim().clone_into(&mut recent().stops);
}

/// The host's stops text; empty on hosts that record none.
pub fn host_stops() -> String {
    recent().stops.clone()
}

/// This run's lines at `now` (Unix seconds), newest first, each with its
/// age; empty when there are none.
pub fn this_run(now: u64) -> String {
    let recent = recent();
    let mut out = String::new();
    for line in recent.lines.iter().rev() {
        line.shown(now, &mut out);
    }
    out.truncate(out.trim_end().len());
    out
}

/// The previous run's lines at `now`, newest first, under a first line that
/// says how it ended; empty when no previous run left any.
pub fn previous_run(now: u64) -> String {
    let recent = recent();
    let Some(last) = recent.previous.last() else {
        return String::new();
    };
    let mut out = if last.level == Level::Note && last.text == STOPPED {
        "ended with a clean stop\n".to_owned()
    } else {
        "ended without a clean stop (killed, crashed or power lost)\n".to_owned()
    };
    for line in recent.previous.iter().rev() {
        line.shown(now, &mut out);
    }
    out.truncate(out.trim_end().len());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test, as the lines are process-wide: they are kept newest first
    /// with their age, cut and capped, written to the file, and read back by
    /// the next run as the previous one, which knows how that run ended.
    #[test]
    fn lines_survive_into_the_next_run() {
        let dir = std::env::temp_dir().join(format!("seedpipe-recent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("events.log"),
            "100 NOTE started 1.0.0\ngarbage\n160 WARN peer port busy\n",
        )
        .unwrap();
        note_event("before the directory is known");
        keep_in(&dir);
        for n in 0..LINES + 5 {
            note_log(
                n % 2 == 1,
                &format!("line {n} <b>\nmore {}", "x".repeat(400)),
            );
        }
        let now = crate::auth::unix_seconds().unwrap() + 125;

        let shown = this_run(now);
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(lines.len(), LINES, "{shown}");
        assert!(
            lines[0].starts_with("-2m WARN line 44 <b> more xxx"),
            "{shown}"
        );
        assert!(lines[1].starts_with("-2m ERROR line 43"), "{shown}");
        assert!(
            lines.iter().all(|line| line.len() < LINE_MAX + 20),
            "{shown}"
        );

        // The previous run did not stop cleanly; its bad line is skipped.
        let previous = previous_run(220);
        assert_eq!(
            previous,
            "ended without a clean stop (killed, crashed or power lost)\n-1m WARN peer port busy\n-2m NOTE started 1.0.0"
        );

        // A second keep_in changes nothing; the file holds this run so far.
        keep_in(&dir);
        note_stopped();
        let stored = std::fs::read_to_string(dir.join("events.log")).unwrap();
        assert!(stored.len() <= FILE_MAX, "{}", stored.len());
        let last = stored.lines().last().and_then(Line::parse).unwrap();
        assert!(last.level == Level::Note && last.text == STOPPED);
        assert!(stored.contains(" ERROR line 43 "), "{stored}");

        set_host_stops("  21:14 · low memory  ");
        assert_eq!(host_stops(), "21:14 · low memory");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Sorting and cursor paging of the torrent list (API-8).
//!
//! A cursor names the last item of a page by its sort key and info hash, so
//! the next page starts right after it even when torrents were added or
//! removed in between: no item is skipped or repeated unless its own key
//! changed (an edited title, under `sort=name`).

use std::cmp::Ordering;

use axum::http::StatusCode;
use seedpipe_engine::{Engine, Entry};
use seedpipe_wire::Id20;

use crate::{api::fold, natural_cmp, problem::Problem};

/// Largest `limit`.
pub(crate) const MAX_LIMIT: usize = 500;

const INVALID_PAGE: Problem = Problem::new(
    StatusCode::BAD_REQUEST,
    "invalid-page",
    "sort is hash, name, added or size; order is asc or desc; limit is 1 to 500; cursor must come from X-Next-Cursor of the same sort and order",
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Hash,
    /// The display title (the user's title, else the torrent's name),
    /// [`fold`]ed (no case, accents or separators), in natural order, as the
    /// console and the TV app sort.
    Name,
    Added,
    Size,
}

impl Sort {
    fn as_str(self) -> &'static str {
        match self {
            Self::Hash => "hash",
            Self::Name => "name",
            Self::Added => "added",
            Self::Size => "size",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        [Self::Hash, Self::Name, Self::Added, Self::Size]
            .into_iter()
            .find(|sort| sort.as_str() == s)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Order {
    Asc,
    Desc,
}

/// The paging part of a list query, as sent.
pub(crate) struct Query<'a> {
    /// `hash` (the default), `name`, `added` or `size`.
    pub sort: Option<&'a str>,
    /// `asc` (the default) or `desc`.
    pub order: Option<&'a str>,
    /// 1 to [`MAX_LIMIT`]; everything when absent.
    pub limit: Option<&'a str>,
    /// `X-Next-Cursor` of the previous page.
    pub cursor: Option<&'a str>,
}

/// What one item sorts by.
#[derive(Clone, PartialEq, Eq)]
enum Key {
    None,
    Text(String),
    Number(u64),
}

impl Key {
    fn of(engine: &Engine, entry: &Entry, sort: Sort) -> Self {
        match sort {
            Sort::Hash => Self::None,
            Sort::Name => Self::Text(fold(
                entry
                    .details()
                    .title
                    .as_deref()
                    .unwrap_or_else(|| entry.name()),
            )),
            Sort::Added => Self::Number(engine.added_at(entry)),
            Sort::Size => Self::Number(entry.total_len()),
        }
    }

    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => natural_cmp(a, b).then_with(|| a.cmp(b)),
            (Self::Number(a), Self::Number(b)) => a.cmp(b),
            _ => Ordering::Equal,
        }
    }

    fn encode(&self) -> String {
        match self {
            Self::None => String::new(),
            Self::Text(text) => hex::encode(text),
            Self::Number(n) => n.to_string(),
        }
    }
}

/// Where a page starts: after this key and hash.
struct Cursor {
    key: Key,
    hash: Id20,
}

impl Cursor {
    fn encode(&self, sort: Sort, order: Order) -> String {
        let order = if order == Order::Desc { "d" } else { "a" };
        format!(
            "{}.{order}.{}.{}",
            sort.as_str(),
            self.key.encode(),
            self.hash.as_string()
        )
    }

    fn decode(cursor: &str, sort: Sort, order: Order) -> Option<Self> {
        let mut parts = cursor.split('.');
        let (Some(s), Some(o), Some(key), Some(hash), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return None;
        };
        let expected = if order == Order::Desc { "d" } else { "a" };
        if Sort::parse(s) != Some(sort) || o != expected {
            return None;
        }
        let key = match sort {
            Sort::Hash if key.is_empty() => Key::None,
            Sort::Hash => return None,
            Sort::Name => Key::Text(String::from_utf8(hex::decode(key).ok()?).ok()?),
            Sort::Added | Sort::Size => Key::Number(key.parse().ok()?),
        };
        Some(Self {
            key,
            hash: hash.parse().ok()?,
        })
    }
}

/// One page of a list.
pub(crate) struct Page {
    pub entries: Vec<Entry>,
    /// Matching entries in all pages.
    pub total: usize,
    /// The cursor for the next page, when there is one.
    pub next: Option<String>,
}

/// Sort `entries` by the query's key then info hash, in its order, and cut
/// the page that starts after its cursor, at most its limit long.
pub(crate) fn page(engine: &Engine, entries: Vec<Entry>, query: Query) -> Result<Page, Problem> {
    let sort = query
        .sort
        .map_or(Some(Sort::Hash), Sort::parse)
        .ok_or(INVALID_PAGE)?;
    let order = match query.order {
        None | Some("asc") => Order::Asc,
        Some("desc") => Order::Desc,
        Some(_) => return Err(INVALID_PAGE),
    };
    let limit = query
        .limit
        .map(|limit| {
            limit
                .parse::<usize>()
                .ok()
                .filter(|limit| (1..=MAX_LIMIT).contains(limit))
                .ok_or(INVALID_PAGE)
        })
        .transpose()?;
    let after = query
        .cursor
        .map(|cursor| Cursor::decode(cursor, sort, order).ok_or(INVALID_PAGE))
        .transpose()?;
    let total = entries.len();
    let mut keyed: Vec<(Key, Id20, Entry)> = entries
        .into_iter()
        .map(|entry| (Key::of(engine, &entry, sort), entry.info_hash(), entry))
        .collect();
    let compare = |a: (&Key, &Id20), b: (&Key, &Id20)| {
        let ascending = a.0.cmp(b.0).then_with(|| a.1.cmp(b.1));
        if order == Order::Desc {
            ascending.reverse()
        } else {
            ascending
        }
    };
    keyed.sort_by(|a, b| compare((&a.0, &a.1), (&b.0, &b.1)));
    if let Some(after) = &after {
        keyed.retain(|(key, hash, _)| compare((key, hash), (&after.key, &after.hash)).is_gt());
    }
    let more = limit.is_some_and(|limit| keyed.len() > limit);
    if let Some(limit) = limit {
        keyed.truncate(limit);
    }
    let next = more.then(|| keyed.last()).flatten().map(|(key, hash, _)| {
        Cursor {
            key: key.clone(),
            hash: *hash,
        }
        .encode(sort, order)
    });
    Ok(Page {
        entries: keyed.into_iter().map(|(_, _, entry)| entry).collect(),
        total,
        next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip_and_reject_other_orders() {
        let hash: Id20 = "0123456789abcdef0123456789abcdef01234567"
            .parse()
            .unwrap_or_else(|_| unreachable!());
        let name = Cursor {
            key: Key::Text(fold("Série.2 [Ёлки]")),
            hash,
        };
        let encoded = name.encode(Sort::Name, Order::Desc);
        assert!(!encoded.contains(' '), "{encoded}");
        let decoded = Cursor::decode(&encoded, Sort::Name, Order::Desc);
        assert!(decoded.is_some_and(|c| c.key == name.key && c.hash == hash));
        assert!(Cursor::decode(&encoded, Sort::Name, Order::Asc).is_none());
        assert!(Cursor::decode(&encoded, Sort::Size, Order::Desc).is_none());
        let size = Cursor {
            key: Key::Number(42),
            hash,
        }
        .encode(Sort::Size, Order::Asc);
        assert!(Cursor::decode(&size, Sort::Size, Order::Asc).is_some());
        for bad in ["", "size.a.x.y", "hash.a.00.0123", "size.a.1.2.3"] {
            assert!(
                Cursor::decode(bad, Sort::Size, Order::Asc).is_none(),
                "{bad}"
            );
        }
    }
}

//! The shared Nuvio collection folder-card presentation.
//!
//! A folder card is one of the app's ordinary `Art` variants (`Art::Folder`), so the shared card
//! composite, motion scope, focus pop, focus glow and accessibility naming all stay in one place.
//! This module owns only what a folder card adds: its shape geometry, art precedence, the emoji /
//! title fallback and the folder-page header title-logo overlay.

use std::os::raw::c_int;

use plx_machine::machine::Measure;

use crate::hero_logo::{self, HeroLogo, LogoRung};
use crate::icons::{self, Icon};
use crate::label::{HAlign, Label};
use crate::widgets::{LegacyMeasure, POSTER_RES, STILL_RES};
use crate::{theme, Painter, Rect};

/// How a folder card meets its shelf/grid slot. The slot stays fixed (a shelf of posters) and the
/// card is bottom-aligned inside it, so portrait, landscape and square folders sit on one baseline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FolderShape {
    Poster,
    Landscape,
    #[default]
    Square,
}

impl FolderShape {
    pub fn from_wire(raw: &str) -> Self {
        match raw.trim().to_ascii_uppercase().as_str() {
            "POSTER" => Self::Poster,
            "LANDSCAPE" | "WIDE" => Self::Landscape,
            _ => Self::Square,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Poster => "POSTER",
            Self::Landscape => "LANDSCAPE",
            Self::Square => "SQUARE",
        }
    }

    /// The card's resting rect inside its fixed slot, bottom-aligned.
    pub fn fit(self, slot: Rect) -> Rect {
        match self {
            Self::Poster => slot,
            Self::Landscape => {
                let h = (slot.w * 9.0 / 16.0).min(slot.h);
                Rect::new(slot.x, slot.y + slot.h - h, slot.w, h)
            }
            Self::Square => {
                let h = slot.w.min(slot.h);
                Rect::new(slot.x, slot.y + slot.h - h, slot.w, h)
            }
        }
    }

    /// The image-cache request box for this shape's art.
    pub fn art_res(self) -> (c_int, c_int) {
        match self {
            Self::Poster => POSTER_RES,
            Self::Landscape => STILL_RES,
            Self::Square => (300, 300),
        }
    }
}

/// Everything the shared folder-card draw reads of one folder. Borrowed from the catalog row; the
/// layer above fills it from `PmsMovie` / `FolderPage`.
#[derive(Clone, Copy, Debug, Default)]
pub struct FolderCardFacts<'a> {
    /// Stable identity of the row these facts were read from (its address, as `TileFacts::owner`).
    pub owner: usize,
    /// Server the shim artwork paths live on.
    pub src: u16,
    pub shape: FolderShape,
    /// Folder title (without the emoji prefix; `hide_title` hides it visibly only).
    pub title: &'a str,
    pub cover: &'a str,
    pub hero: &'a str,
    pub collection_backdrop: &'a str,
    pub logo: &'a str,
    pub emoji: &'a str,
    pub hide_title: bool,
    pub gif: &'a str,
    pub gif_enabled: bool,
    pub glow: bool,
    /// Header/hero use: hero backdrop wins over cover. Home folder cards use the card precedence.
    pub hero_precedence: bool,
}

fn nonempty(s: &str) -> Option<&str> {
    let s = s.trim();
    (!s.is_empty()).then_some(s)
}

impl<'a> FolderCardFacts<'a> {
    /// Home folder card art: cover, else the collection backdrop.
    pub fn card_art(&self) -> &'a str {
        nonempty(self.cover).or_else(|| nonempty(self.collection_backdrop)).unwrap_or("")
    }

    /// Hero / folder-page art: hero backdrop, else cover, else the collection backdrop.
    pub fn hero_art(&self) -> &'a str {
        nonempty(self.hero)
            .or_else(|| nonempty(self.cover))
            .or_else(|| nonempty(self.collection_backdrop))
            .unwrap_or("")
    }

    pub fn art(&self) -> &'a str {
        if self.hero_precedence { self.hero_art() } else { self.card_art() }
    }

    /// The visible title, with the emoji prefix; empty when `hideTitle` hides the visible name.
    pub fn visible_name(&self) -> String {
        if self.hide_title {
            return String::new();
        }
        let title = self.title.trim();
        match nonempty(self.emoji) {
            Some(emoji) if !title.is_empty() => format!("{emoji}  {title}"),
            Some(emoji) => emoji.to_string(),
            None => title.to_string(),
        }
    }
}

/// The absence tile a folder card without any artwork draws: the shared absence ground with the
/// emoji + title, or the collection mark when the name is hidden. Never an empty rectangle.
pub fn draw_fallback(p: Painter, rest: Rect, r: Rect, rad: f32, facts: &FolderCardFacts<'_>) {
    // placeholder-exempt: absence, a folder with no artwork; nothing will arrive
    p.rrect_sheened(r, rad, theme::CARD_ABSENT);
    let name = facts.visible_name();
    if name.is_empty() {
        let d = (rest.w * 0.30).clamp(32.0, 96.0);
        let glyph = Rect::new(rest.cx() - d * 0.5, rest.cy() - d * 0.5, d, d);
        crate::collection_tile::grown(p, rest, r, |p| {
            icons::draw(p, Icon::Collection, glyph, theme::TEXT_TERTIARY);
        });
        return;
    }
    let measure = LegacyMeasure;
    let run = measure.fit_line(&name, (rest.w - 2.0 * theme::space::MD).max(0.0), theme::size::HEADLINE, true);
    let width = measure.width(&run, theme::size::HEADLINE, true);
    let cy = rest.cy();
    let box_w = width.max(1.0);
    let box_h = theme::size::HEADLINE as f32 * 1.4;
    let box_rect = Rect::new(rest.cx() - box_w * 0.5, cy - box_h * 0.5, box_w, box_h);
    crate::collection_tile::grown(p, rest, r, |p| {
        Label::new(run.as_ptr(), theme::size::HEADLINE, theme::TEXT_SECONDARY)
            .bold()
            .h(HAlign::Center)
            .draw(p, box_rect);
    });
}

/// Draw the folder's title logo over its hero/header art. An unresolved or absent logo draws
/// nothing; the caption/fallback already carries the name. Home folder cards do not call this:
/// their cover/focus art already carries the branding, and overlaying `titleLogoUrl` there both
/// duplicates the logo on animated focus art and requests logo files some packs do not ship.
pub fn draw_logo(p: Painter, card: Rect, facts: &FolderCardFacts<'_>) {
    let logo = nonempty(facts.logo).unwrap_or("");
    if logo.is_empty() || !facts.hero_precedence {
        return;
    }
    let band_h = hero_logo::band_h(LogoRung::Card);
    let inset = 18.0;
    let band = Rect::new(
        card.x + inset,
        card.y + card.h - theme::logo::CARD_BOTTOM_INSET - band_h,
        (card.w - 2.0 * inset).max(0.0),
        band_h,
    );
    let measure = LegacyMeasure;
    HeroLogo::new(facts.src, logo, "", LogoRung::Card)
        .align(HAlign::Center)
        .draw(p, band, &measure);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_shapes_bottom_align_inside_the_shared_slot() {
        let slot = Rect::new(10.0, 20.0, 250.0, 375.0);
        assert_eq!(FolderShape::Poster.fit(slot), slot);
        let landscape = FolderShape::Landscape.fit(slot);
        assert_eq!(landscape.w, 250.0);
        assert!((landscape.h - 140.625).abs() < 0.01);
        assert!((landscape.y + landscape.h - slot.y - slot.h).abs() < 0.01);
        let square = FolderShape::Square.fit(slot);
        assert_eq!((square.w, square.h), (250.0, 250.0));
        assert!((square.y + square.h - slot.y - slot.h).abs() < 0.01);
        assert_eq!(FolderShape::from_wire("WIDE"), FolderShape::Landscape);
        assert_eq!(FolderShape::from_wire("nope"), FolderShape::Square);
    }

    #[test]
    fn folder_art_precedence_and_hidden_title() {
        let mut facts = FolderCardFacts {
            title: "Folder", cover: "/c", hero: "/h", collection_backdrop: "/b",
            emoji: "🔥", ..Default::default()
        };
        assert_eq!(facts.card_art(), "/c");
        assert_eq!(facts.hero_art(), "/h");
        assert_eq!(facts.art(), "/c");
        facts.hero_precedence = true;
        assert_eq!(facts.art(), "/h");
        assert_eq!(facts.visible_name(), "🔥  Folder");
        facts.cover = "";
        facts.hero = "";
        assert_eq!(facts.card_art(), "/b");
        assert_eq!(facts.hero_art(), "/b");
        facts.hide_title = true;
        assert_eq!(facts.visible_name(), "");
    }

    #[test]
    fn the_fallback_draws_the_emoji_title_until_hide_title_hides_it() {
        let _g = plx_base::testlock::serial();
        let rest = Rect::new(40.0, 60.0, 250.0, 375.0);
        let mut facts = FolderCardFacts {
            title: "Folder", emoji: "🔥", ..Default::default()
        };
        let runs = crate::draw_census::capture_runs(|| {
            draw_fallback(Painter::recording(), rest, rest, 14.0, &facts);
        });
        assert_eq!(runs.len(), 1, "the fallback is a named tile, never blank");
        assert_eq!(runs[0].text, "🔥  Folder");
        facts.hide_title = true;
        let hidden = crate::draw_census::capture_runs(|| {
            draw_fallback(Painter::recording(), rest, rest, 14.0, &facts);
        });
        assert!(hidden.is_empty(), "hideTitle hides the visible name and emoji");
    }
}

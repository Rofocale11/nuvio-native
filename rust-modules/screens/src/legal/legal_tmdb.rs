//! the TMDB attribution mark on the About page.
//!
//! TMDB's attribution terms require its logo in the app's About/Credits area, below the app's own
//! mark in prominence, together with the exact notice carried in `settings.about.body`. The SVG is
//! fork-owned and is drawn through the SHARED display-only picture slot (`Header::with_picture`),
//! so it adds no focus stop, no hit stop and no screen-local drawing primitive. Only `legal.rs`
//! opts in; this module owns the asset and its paint. Recorded in `docs/nuvio/MERGE-AUDIT-HISTORY.md`.

use plx_machine::machine::Measure;
use plx_ui::{
    follow_copy::PictureSlot,
    icons::{draw_svg_exact, Svg},
    theme, Painter, Rect,
};

const TMDB_MARK: &str = include_str!("../../../../assets/nuvio/tmdb_logo.svg");

/// The official TMDB wordmark's viewBox is 190.24 × 81.52; keep its aspect ratio in the slot.
const ASPECT: f32 = 190.24 / 81.52;

/// An attribution mark is a signature, not hero art: a modest width on the left edge of the
/// narrative column, at the TOP of the picture slot rather than floating in its middle.
const MARK_W: f32 = 300.0;

/// the mark, tinted with a theme token so it stays a role, never a raw colour.
pub(crate) struct TmdbMark;

pub(crate) const MARK: TmdbMark = TmdbMark;

impl PictureSlot for TmdbMark {
    fn draw(&self, p: Painter, slot: Rect, _measure: &dyn Measure) {
        let w = MARK_W.min(slot.w).min(slot.h * ASPECT);
        let h = w / ASPECT;
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        // Fork Rofocale11: `draw_svg` rasterizes a square mask, which squashes this 2.33:1
        // wordmark when mapped onto a wide rect. The shared rectangular path rasterizes at the
        // mark's own size, so the official proportions survive.
        draw_svg_exact(p, Svg::new(TMDB_MARK), Rect::new(slot.x, slot.y, w, h), theme::TEXT_SECONDARY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plx_machine::machine::BareMeasure;
    use plx_ui::draw_census;

    #[test]
    fn the_tmdb_mark_is_a_small_top_left_wordmark_at_its_own_aspect() {
        let slot = Rect::new(100.0, 440.0, 660.0, 586.0);
        let runs = draw_census::capture_svgs(|| MARK.draw(Painter::recording(), slot, &BareMeasure));
        assert_eq!(runs.len(), 1, "the mark draws exactly one SVG");
        let r = runs[0].1;
        assert!((r.w - MARK_W).abs() < 0.01, "the mark stays a modest width, not slot-wide");
        assert!((r.h - MARK_W / ASPECT).abs() < 0.01, "the wordmark keeps its official aspect");
        assert_eq!((r.x, r.y), (slot.x, slot.y), "it sits at the top left of the picture slot");
    }
}

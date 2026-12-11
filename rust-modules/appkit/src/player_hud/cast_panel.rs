//! **The cast row of a compiled HUD** — the people cards the Cast section
//! (`panel.cast`, a fork addition to the HUD format) shows inside the Info
//! panel's place while playback is paused on the HUD: the package puts the
//! strip where its Info panel stands (classic: inside the same filled rect),
//! and this file paints circular headshots
//! (the strip's radius is half the card) with the person's name and character
//! under each — the picture box is sized by the package so the reserved room
//! below it holds the full name and role lines clear of the circle. A
//! fork-owned sibling of [`super::strip`] (the chapters strip): the Shelf
//! machinery is upstream's and shared, the cards-source is this file's — from
//! the PLAYING leaf's `Role[]` (`chapters_panel::cast`, never `current()` —
//! the same identity rule the chapters strip obeys). A press on a card does
//! nothing in v1: there is no person page to open from inside playback
//! without leaving it.
//!
//! The package declares the strip with `"bind": "cast"` (fork addition to
//! `STRIP_BINDS`); the compiler stamps it `DrawOp::Strip { cast: true }`, and
//! `sections::strip` routes that op here (own Shelf, own element range
//! `ELEM_CAST_BASE`, own focus group `GROUP_CAST` in the screen).

use std::marker::PhantomData;

use plx_data::metadata::{Cast, MetadataView};
use plx_machine::machine::{Host, Measure};
use plx_ui::cards::{CardSource, Tile, TileLabel};
use plx_ui::geom::IndexElem;
use plx_ui::widgets::Art;
use plx_ui::{Painter, Rect};

use crate::hud_format::compile::{CompiledState, DrawOp};
use super::state::ELEM_CAST_BASE;
use super::strip::Geometry;

thread_local! {
    /// The focused headshot's marquee clock — its name AND role are one block on one
    /// clock and one cycle (the detail cast shelf's rule, `screens::detail::cast`).
    static LABEL_CLOCK: plx_ui::marquee::Clock = const { plx_ui::marquee::Clock::new() };
}

/// The resolution a cast headshot is asked for at: the detail Cast & Crew shelf's
/// person box (square), so a headshot the detail page already fetched is a disk hit.
const PERSON_RES: (std::os::raw::c_int, std::os::raw::c_int) = (300, 300);

/// **The cast a state places**: the geometry of its `cast` strip, `None` for a state
/// with no cast band (the sibling of `strip_of` for chapters).
pub fn cast_strip_of(state: &CompiledState) -> Option<Geometry> {
    state.ops.iter().find_map(|op| match op {
        DrawOp::Strip { cast: true, .. } => Geometry::of(op),
        _ => None,
    })
}

/// **The cards a cast strip shows**: the playing leaf's cast at `geo`, `None` for an
/// item with none (built the one way the draw and the screen both build it, mirroring
/// `strip::cards_for`).
pub fn cards_for_cast<'a, E>(
    geo: Geometry,
    meta: MetadataView<'a>,
    ps: &plx_media::route::PlaybackSession,
) -> Option<CastCards<'a, E>> {
    let cast = crate::chapters_panel::cast(meta);
    if cast.is_empty() {
        return None;
    }
    Some(CastCards {
        cast,
        sid: plx_media::route::item_sid(plx_media::route::cur_sid(ps)).raw(),
        geo,
        elem: PhantomData,
    })
}

/// The playing item's cast as the cast Shelf's cards. Generic over the host's
/// element, which only has to be an index (a credit is its position).
pub struct CastCards<'a, E> {
    cast: &'a [Cast],
    /// the server the headshots live on
    sid: u16,
    geo: Geometry,
    elem: PhantomData<fn() -> E>,
}

impl<'a, E> CastCards<'a, E> {
    /// The name a card shows: the person's name (always present on a credit).
    pub fn name(&self, i: usize) -> &str {
        &self.cast[i].tag
    }
}

impl<H: Host> CardSource<H> for CastCards<'_, H::Elem>
where
    H::Elem: IndexElem,
{
    fn len(&self) -> usize {
        self.cast.len()
    }
    fn elem(&self, i: usize) -> H::Elem {
        H::Elem::of_index(ELEM_CAST_BASE + i as u32)
    }
    fn index_of(&self, e: &H::Elem) -> Option<usize> {
        e.index()
            .and_then(|i| i.checked_sub(ELEM_CAST_BASE))
            .map(|i| i as usize)
            .filter(|&i| i < self.cast.len())
    }
    fn art(&self, i: usize) -> Art<'_> {
        Art::Thumb { sid: self.sid, key: &self.cast[i].thumb, res: PERSON_RES }
    }
    /// No Shelf label block: the overlay paints the credit label itself (the detail
    /// shelf's [`plx_ui::cards::draw_credit_label`] over the pitch-wide slot), so a
    /// focused long name or role stays centred in its slot and glides from there —
    /// never flush to the tile's edge as a within-tile block would put it.
    fn label(&self, _i: usize) -> TileLabel {
        TileLabel::default()
    }
    fn holdable(&self, _i: usize) -> bool {
        false
    }
    /// Every card's name and character through the shared credit label (see
    /// [`Self::label`]): centred in the pitch-wide slot under the circle, an
    /// ellipsis unfocused, a lockstep glide focused. The drop follows the focus
    /// pop's descent, so the focused label clears the grown headshot.
    fn overlay(&self, p: Painter, i: usize, tile: &Tile, measure: &dyn Measure) {
        let card = tile.rect.scaled(1.0 / tile.scale);
        let drop = (card.h * (tile.scale - 1.0) * 0.5).max(0.0);
        let at = Rect::new(
            card.cx() - self.geo.pitch * 0.5,
            card.y + card.h + self.geo.name_drop + drop,
            self.geo.pitch,
            plx_ui::cards::credit_role_dy(measure) + plx_ui::cards::CREDIT_ROLE_LEADING,
        );
        LABEL_CLOCK.with(|clock| {
            plx_ui::cards::draw_credit_label(p, clock, at, self.name(i), &self.cast[i].role, tile.focused, measure)
        });
    }
}


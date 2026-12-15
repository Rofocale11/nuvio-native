/// Why memory is being reserved.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum Admit {
    /// Ordinary readahead or prefetch: must fit under the cap.
    Normal,
    /// A block a player is waiting for right now. May use the emergency headroom
    /// (at most one piece over the cap), so a seek never deadlocks on a full cache.
    Critical,
}

/// The reservation did not fit.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct Full;

impl std::fmt::Display for Full {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("memory budget full")
    }
}

impl std::error::Error for Full {}

/// Memory budget counted in 64 KiB slabs. Implemented by the global slab pool in the
/// engine and by a plain counter in tests and the simulator.
///
/// The scheduler reserves before it sends the first request that touches a new slab
/// of a piece, and releases when a piece is reset or evicted. `reserved + held <= cap`
/// always holds for [`Admit::Normal`].
pub trait SlabBudget {
    fn try_reserve(&mut self, slabs: u32, admit: Admit) -> Result<(), Full>;
    fn release(&mut self, slabs: u32);
    /// Slabs still available for [`Admit::Normal`] reservations.
    fn headroom(&self) -> u32;
}

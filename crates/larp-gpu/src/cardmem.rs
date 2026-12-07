//! The card's memory as one budget for the whole layer: what the system
//! allows, what the layer aims to stay under, and what each pool may be
//! asked to give up for it.
//!
//! The system accounts a budget of the card's own memory to the process and
//! does not refuse what goes past it: it moves the excess to the PC's
//! memory, the card then reads it from there, and frames take seconds until
//! the device is removed (two release runs on a card with a budget of
//! 7.1 GB, as a Series S: 11.8 and 13.6 GB in use at the removal). Nothing
//! of the title's sizes itself by the host's card (its budgets are constants
//! by console), so the bound is the layer's to keep. `crate::hostmem` is
//! the account of what each pool holds; this module is what is done with it.
//!
//! **The figures.** The system's budget and use ([`figures`]) are asked once
//! a frame and held: every reader in a frame goes by the same figures, and
//! a copy made on a title thread costs no call into the system. The launch
//! may name a lower budget (`larp run --card-budget`, [`ask`]): for a
//! card other programs share, and for a run on a large card that is to
//! behave as a small one.
//!
//! **The target** is the budget less a margin ([`Figures::target`]): the
//! system's budget moves by hundreds of MB while a title runs, and what no
//! pool names (the runtime's and the driver's own) grows with it. The layer
//! aims to keep the use at or under the target.
//!
//! **The classes.** A pool is of one class ([`Class`]), which says what is
//! done with it when the use nears the target, in this order:
//! - a cache is dropped (the kept mip textures, `crate::mips` `Store::trim`;
//!   free space of the layer's heaps);
//! - what can be placed in the PC's memory instead is placed there
//!   ([`may_place`], asked when a copy is made);
//! - the title's own demand is left to the title, which bounds it by its
//!   stream budget: that budget stepped down while the world ran had the
//!   title retry refused loads tens of thousands of times a frame and shed
//!   slowly, so nothing here moves it; the player can ask for coarser
//!   streamed textures (the texture detail, [`ask_texture_drop`]), which the
//!   title then streams by its own level choice;
//! - the rest is required and is never refused.
//!
//! What was given up is counted in every build and said with the account's
//! line ([`line`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::hostmem::Pool;

/// What may be done with a pool's memory when the use nears the target
/// (module comment), in the order it is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Class {
    /// Held to save work, made again from what the title or the layer still
    /// has: dropped first.
    Cache = 0,
    /// On the card for speed, with a variant in the PC's memory.
    Placeable,
    /// What the title streams, bounded by its own stream budget.
    TitleDemand,
    /// What the title's frame cannot do without.
    Required,
}

/// Every class, in [`Class`]'s order, with its name in the line.
pub(crate) const CLASSES: [(Class, &str); 4] = [
    (Class::Cache, "cache"),
    (Class::Placeable, "placeable"),
    (Class::TitleDemand, "the title's streaming"),
    (Class::Required, "required"),
];

/// The class of `pool`'s memory on the card. The streamed textures are two
/// classes in one pool: the kept ones are a cache, counted apart by the
/// caller (`crate::mips::kept_bytes`).
pub(crate) fn class(pool: Pool) -> Class {
    match pool {
        Pool::Streamed | Pool::Geometry => Class::TitleDemand,
        Pool::Copies | Pool::Bind => Class::Placeable,
        Pool::Textures
        | Pool::FedHeap
        | Pool::RayTracing
        | Pool::FrameGen
        | Pool::Sharpen
        | Pool::Upload
        | Pool::ReadBack
        | Pool::Diagnostics
        | Pool::AliasPool => Class::Required,
    }
}

/// The budget the launch asked for, in bytes; 0: the system's.
static ASKED: AtomicU64 = AtomicU64::new(0);

/// The launch names a budget of the card's memory (`larp run
/// --card-budget`), in bytes: it takes the place of the system's where it
/// is lower. Call before the title runs.
pub fn ask(budget: Option<u64>) {
    ASKED.store(budget.unwrap_or(0), Relaxed);
    if let Some(b) = budget {
        tracing::info!("card memory: budget {} MB (--card-budget); the lower of it and the system's holds", b >> 20);
    }
}

/// The card's memory as the layer goes by it, in bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Figures {
    /// The budget: the system's, or the launch's where that is lower.
    pub(crate) budget: u64,
    /// The system's own budget.
    pub(crate) system: u64,
    /// The card's own memory in use, by the system's count.
    pub(crate) used: u64,
}

impl Figures {
    /// What the layer aims to stay under: the budget less a sixteenth of
    /// it, at least [`MARGIN_LEAST`].
    pub(crate) fn target(&self) -> u64 {
        self.budget.saturating_sub((self.budget / 16).max(MARGIN_LEAST))
    }

    /// The free space the streamed textures' heaps are held at while the
    /// use is near the target (`crate::mips` `Store::trim`): what the
    /// textures of the next frames take with no heap made. A sixteenth of
    /// the budget, between [`RESERVE_LEAST`] and [`RESERVE_MOST`].
    pub(crate) fn reserve(&self) -> u64 {
        (self.budget / 16).clamp(RESERVE_LEAST, RESERVE_MOST)
    }
}

/// The least margin between the budget and the target.
const MARGIN_LEAST: u64 = 256 << 20;
/// The bounds of [`Figures::reserve`].
const RESERVE_LEAST: u64 = 256 << 20;
const RESERVE_MOST: u64 = 1 << 30;

/// How long figures are held when no frame begins (a load).
const HELD: Duration = Duration::from_millis(50);

/// The last look at the system: the frame and the time of it, what it
/// gave, and the bytes of the streamed textures' heaps then.
struct Look {
    frame: u64,
    at: Option<Instant>,
    figures: Option<Figures>,
    heaps: u64,
}

static LOOK: Mutex<Look> = Mutex::new(Look { frame: 0, at: None, figures: None, heaps: 0 });

/// The figures of this frame and the streamed textures' heaps' bytes at the
/// look that gave them; the system is asked at the first call of a frame
/// (and after [`HELD`] where none begins). `None`: the system reports none,
/// or no host is made yet (the frame line's telemetry asks too, and must
/// not make one).
fn look() -> (Option<Figures>, u64) {
    // Before the look is kept: a later caller with a host gets its own.
    let Some(host) = crate::host::host_if_initialized() else {
        return (None, 0);
    };
    let frame = crate::frame::current();
    let mut l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if l.at.is_some_and(|at| l.frame == frame && at.elapsed() < HELD) {
        return (l.figures, l.heaps);
    }
    let asked = ASKED.load(Relaxed);
    l.figures = host.video_memory().map(|[system, used, ..]| Figures {
        budget: if asked == 0 { system } else { system.min(asked) },
        system,
        used,
    });
    // Publish a single pressure snapshot for heap releases, which can run
    // from COM destruction and must not re-enter the host or this lock.
    HEAP_PRESSURE.store(pressure_flags(l.figures), Relaxed);
    l.heaps = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps);
    PLACED_SINCE.store(0, Relaxed);
    (l.frame, l.at) = (frame, Some(Instant::now()));
    add(LOOKS, 1);
    if l.figures.is_some_and(|f| f.used > f.target()) {
        add(LOOKS_OVER, 1);
    }
    (l.figures, l.heaps)
}

/// The card's memory as the layer goes by it this frame; `None`: the
/// system reports no figures.
pub(crate) fn figures() -> Option<Figures> {
    look().0
}

/// The texture detail the player asked for (`larp_game` `settings.rs`
/// `Target::TextureDetail`): how many levels below the title's choice every
/// streamed texture is asked for, 0 to 2. The title's own band choice is
/// replaced whole by one that takes this many bands off its answer
/// (`apps/larp` `hooks.rs` `stream_band`); the title then drops the
/// levels through its own jobs and sets its own views. Textures loaded
/// whole with their resource have no bands and keep every level.
static TEXTURE_DROP: AtomicU64 = AtomicU64::new(0);

/// Whether the title's band choice is the layer's (`stream_band` placed).
static TEXTURE_DROP_PLACED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The player's texture detail: `levels` below the title's choice.
pub fn ask_texture_drop(levels: u32) {
    let levels = levels.min(MOST_TEXTURE_DROP);
    if TEXTURE_DROP.swap(u64::from(levels), Relaxed) != u64::from(levels) {
        tracing::info!("card memory: streamed textures {levels} levels below the title's choice");
    }
}

/// The most levels [`ask_texture_drop`] takes: the bands are four, and the
/// coarsest stays.
const MOST_TEXTURE_DROP: u32 = 2;

/// The levels below the title's choice; read at every band the title
/// chooses.
pub fn texture_drop() -> u32 {
    TEXTURE_DROP.load(Relaxed) as u32
}

/// The title's band choice is the layer's: [`ask_texture_drop`] reaches it.
pub fn texture_drop_placed() {
    TEXTURE_DROP_PLACED.store(true, Relaxed);
}

/// The texture detail's line for the menu: empty when it takes effect.
pub fn texture_drop_status() -> String {
    if TEXTURE_DROP_PLACED.load(Relaxed) {
        String::new()
    } else {
        larp_core::i18n::text("status.texture_drop_inactive").to_owned()
    }
}

/// Whether the streamed textures' heaps may grow by `bytes`: the use, with
/// what those heaps grew by since the frame's look, stays at or under the
/// target. With no figures, they may.
pub(crate) fn may_grow(bytes: u64) -> bool {
    let (Some(f), at_look) = look() else { return true };
    let grown = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps.saturating_sub(at_look));
    f.used + grown + bytes <= f.target()
}

/// Whether a copy of title memory of `bytes` may be made in the card's
/// memory instead of the PC's (`crate::shadow`): with it the use stays
/// under the selected allocation policy's share of the budget. Copies are
/// made as the world loads, before its textures and targets are on the card.
/// With no figures, it may. What was allowed since the frame's look is
/// counted with the use: a load makes many copies between two looks.
pub(crate) fn may_place(bytes: u64) -> bool {
    let Some(f) = figures() else { return true };
    let limit = allocation_policy_for(strategy(), Some(f)).place_limit(f.budget);
    let may = f.used + PLACED_SINCE.load(Relaxed) + bytes <= limit;
    if may {
        PLACED_SINCE.fetch_add(bytes, Relaxed);
    }
    may
}

/// Whether the host copies of the title's alias pool share memory as the
/// title's resources share pages (`crate::poolheap`): on a card whose
/// budget is under [`SHARE_UNDER`]. Sharing saves memory and nothing else,
/// so a card with room keeps a host copy of its own for each resource.
/// `LARP_ALIAS_SHARE=1` or `0` says it for the run, whatever the card.
pub(crate) fn share_pool() -> bool {
    static ASKED: std::sync::LazyLock<Option<bool>> =
        std::sync::LazyLock::new(|| match std::env::var("LARP_ALIAS_SHARE").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        });
    // By the first figures there are, and then for the run: the budget
    // moves while the title runs, and a pool laid out is not taken apart.
    static BY_BUDGET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    ASKED.unwrap_or_else(|| match BY_BUDGET.get() {
        Some(&share) => share,
        None => figures().is_some_and(|f| *BY_BUDGET.get_or_init(|| f.budget < strategy().share_under())),
    })
}

/// The budget under which the alias pool's host copies share memory
/// ([`share_pool`]): as a Series S, with a host copy each, the layer held
/// 9.4 to 9.7 GB on the card. (The system's budget is under the card's
/// size: a card of 10 GB has about 9.)
const SHARE_UNDER: u64 = 10 << 30;
const TIGHT_BUDGET: u64 = 8 << 30;
const DELUSION_BUDGET: u64 = 10 << 30;

/// Startup memory strategy. Texture-pool allocation remains independent:
/// texheap and D3D12MA always use the existing five-tier #1017 allocator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LowVramStrategy {
    Default,
    DelusionFix,
    MemOnly,
    Extreme,
}

impl LowVramStrategy {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "delusionfix" => Self::DelusionFix,
            "mem-only" => Self::MemOnly,
            "extreme" => Self::Extreme,
            _ => Self::Default,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::DelusionFix => "delusionfix",
            Self::MemOnly => "mem-only",
            Self::Extreme => "extreme",
        }
    }

    pub(crate) fn delusion_recovery(self) -> bool {
        matches!(self, Self::DelusionFix | Self::Extreme)
    }

    pub(crate) fn separates_card_tiles(self) -> bool {
        matches!(self, Self::MemOnly | Self::Extreme)
    }

    fn share_under(self) -> u64 {
        if self == Self::DelusionFix { 12 << 30 } else { SHARE_UNDER }
    }
}

fn default_for_adapter(physical: u64) -> LowVramStrategy {
    if physical != 0 && physical <= DELUSION_BUDGET {
        LowVramStrategy::DelusionFix
    } else {
        LowVramStrategy::Default
    }
}

static REQUESTED_STRATEGY: std::sync::LazyLock<Option<LowVramStrategy>> = std::sync::LazyLock::new(|| {
    std::env::var("LARP_LOW_VRAM_STRATEGY").ok().map(|raw| LowVramStrategy::parse(&raw))
});
static STRATEGY: std::sync::OnceLock<LowVramStrategy> = std::sync::OnceLock::new();

/// Resolve the strategy once the host has selected its actual D3D12 adapter.
pub(crate) fn initialize_strategy(physical: u64) {
    STRATEGY.get_or_init(|| {
        let selected = REQUESTED_STRATEGY.unwrap_or_else(|| default_for_adapter(physical));
        tracing::info!(strategy = selected.as_str(), vram_mb = physical >> 20, "VRAM allocation and reclamation strategy");
        selected
    });
}

/// The running strategy, also used by the settings menu. Before the host
/// exists, an explicit choice is available but the hardware default is not
/// latched until the adapter has been selected.
pub fn strategy() -> LowVramStrategy {
    STRATEGY.get().copied().unwrap_or_else(|| REQUESTED_STRATEGY.unwrap_or(LowVramStrategy::Default))
}

/// The allocation profiles, separate from reclamation so Extreme can use
/// #393 allocation with DelusionFix eviction timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AllocationPolicy {
    Default,
    DelusionFix,
    Tight,
}

impl AllocationPolicy {
    fn place_limit(self, budget: u64) -> u64 {
        match self {
            Self::Default => budget / 10 * 8,
            Self::DelusionFix => budget / 2,
            Self::Tight => budget / 10 * 6,
        }
    }
}

fn tight_budget(budget: Option<u64>, asked: u64) -> bool {
    budget.map_or(asked != 0 && asked <= TIGHT_BUDGET, |b| b <= TIGHT_BUDGET)
}

/// DelusionFix uses the first available effective budget for the run.
fn delusion_low(figures: Option<Figures>) -> bool {
    static LOW: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    match LOW.get() {
        Some(&low) => low,
        None => figures.is_some_and(|f| *LOW.get_or_init(|| f.budget < DELUSION_BUDGET)),
    }
}

fn select_allocation(strategy: LowVramStrategy, tight: bool, delusion_low: bool) -> AllocationPolicy {
    match strategy {
        LowVramStrategy::DelusionFix if delusion_low => AllocationPolicy::DelusionFix,
        LowVramStrategy::MemOnly | LowVramStrategy::Extreme if tight => AllocationPolicy::Tight,
        _ => AllocationPolicy::Default,
    }
}

fn allocation_policy_for(selected: LowVramStrategy, figures: Option<Figures>) -> AllocationPolicy {
    let tight = tight_budget(figures.map(|f| f.budget), ASKED.load(Relaxed));
    let low = selected == LowVramStrategy::DelusionFix && delusion_low(figures);
    select_allocation(selected, tight, low)
}

pub(crate) fn allocation_policy() -> AllocationPolicy {
    let selected = strategy();
    if selected == LowVramStrategy::Default {
        return AllocationPolicy::Default;
    }
    allocation_policy_for(selected, figures())
}

const PRESSURE_KNOWN: u64 = 1;
const PRESSURE_TIGHT: u64 = 2;
const PRESSURE_OVER: u64 = 4;
static HEAP_PRESSURE: AtomicU64 = AtomicU64::new(0);

fn pressure_flags(figures: Option<Figures>) -> u64 {
    figures.map_or(0, |f| {
        PRESSURE_KNOWN
            | if f.budget <= TIGHT_BUDGET { PRESSURE_TIGHT } else { 0 }
            | if f.used > f.target() { PRESSURE_OVER } else { 0 }
    })
}

fn releases_empty_card_heap(selected: LowVramStrategy, flags: u64, asked: u64) -> bool {
    let over = flags & PRESSURE_OVER != 0;
    let tight = if flags & PRESSURE_KNOWN != 0 {
        flags & PRESSURE_TIGHT != 0
    } else {
        tight_budget(None, asked)
    };
    match selected {
        LowVramStrategy::Default => false,
        LowVramStrategy::MemOnly => tight || over,
        LowVramStrategy::DelusionFix | LowVramStrategy::Extreme => over,
    }
}

pub(crate) fn release_empty_card_heap() -> bool {
    releases_empty_card_heap(strategy(), HEAP_PRESSURE.load(Relaxed), ASKED.load(Relaxed))
}

/// Idle limits for system-memory and card-backed loose windows, in ms.
fn window_idle_limits(selected: LowVramStrategy, figures: Option<Figures>, low: bool, ram_idle: u64) -> (u64, u64) {
    if selected.delusion_recovery() {
        let idle = if figures.is_some_and(|f| f.used > f.target()) {
            ram_idle.min(500)
        } else if low && figures.is_some_and(|f| f.used > f.budget * 3 / 4) {
            ram_idle.min(1_500)
        } else {
            ram_idle
        };
        (idle, idle)
    } else {
        let card_idle = if figures.is_some_and(|f| f.used.saturating_add(f.reserve()) >= f.target()) {
            ram_idle.min(2_000)
        } else {
            ram_idle
        };
        (ram_idle, card_idle)
    }
}

pub(crate) fn window_idle_ms(ram_idle: u64) -> (u64, u64) {
    let selected = strategy();
    let f = figures();
    let low = selected.delusion_recovery() && delusion_low(f);
    window_idle_limits(selected, f, low, ram_idle)
}

fn sparse_idle_limit(selected: LowVramStrategy, figures: Option<Figures>, low: bool, baseline: u64) -> u64 {
    if selected.delusion_recovery() && (low || figures.is_some_and(|f| f.used > f.target())) {
        250_000
    } else {
        baseline
    }
}

pub(crate) fn sparse_idle_us(baseline: u64) -> u64 {
    let selected = strategy();
    if !selected.delusion_recovery() {
        return baseline;
    }
    let f = figures();
    sparse_idle_limit(selected, f, delusion_low(f), baseline)
}

pub(crate) fn delusion_mip_cap(figures: Figures) -> Option<u64> {
    strategy().delusion_recovery().then(|| {
        if delusion_low(Some(figures)) { 512 << 20 } else { 1024 << 20 }
    })
}

#[cfg(test)]
mod low_vram_strategy_tests {
    use super::*;

    fn figures(budget: u64, used: u64) -> Figures {
        Figures { budget, system: budget, used }
    }

    #[test]
    fn hardware_default_uses_dedicated_memory_including_ten_gib() {
        use LowVramStrategy as S;
        assert_eq!(default_for_adapter(0), S::Default);
        assert_eq!(default_for_adapter(8 << 30), S::DelusionFix);
        assert_eq!(default_for_adapter(10 << 30), S::DelusionFix);
        assert_eq!(default_for_adapter((10 << 30) + 1), S::Default);
        assert_eq!(default_for_adapter(12 << 30), S::Default);
    }

    #[test]
    fn four_strategies_select_their_own_allocation_and_reclamation() {
        use AllocationPolicy as A;
        use LowVramStrategy as S;
        let budget = 7200 << 20;
        for (text, strategy, allocation, percent, separate, recovery, share) in [
            ("default", S::Default, A::Default, 80, false, false, 10),
            ("DelusionFix", S::DelusionFix, A::DelusionFix, 50, false, true, 12),
            ("mem-only", S::MemOnly, A::Tight, 60, true, false, 10),
            ("extreme", S::Extreme, A::Tight, 60, true, true, 10),
        ] {
            assert_eq!(S::parse(text), strategy);
            assert_eq!(S::parse(strategy.as_str()), strategy);
            assert_eq!(select_allocation(strategy, true, true), allocation);
            assert_eq!(allocation.place_limit(budget), budget / 100 * percent);
            assert_eq!(strategy.separates_card_tiles(), separate);
            assert_eq!(strategy.delusion_recovery(), recovery);
            assert_eq!(strategy.share_under(), share << 30);
        }
        assert_eq!(S::parse("invalid"), S::Default);
        assert_eq!(S::parse("  DELUSIONFIX  "), S::DelusionFix);
        assert_eq!(select_allocation(S::MemOnly, false, true), A::Default);
        assert_eq!(select_allocation(S::Extreme, false, true), A::Default);
        assert_eq!(select_allocation(S::DelusionFix, false, false), A::Default);
        assert!(tight_budget(Some(TIGHT_BUDGET), 0));
        assert!(!tight_budget(Some(TIGHT_BUDGET + 1), TIGHT_BUDGET));
        assert!(tight_budget(None, TIGHT_BUDGET));
        assert!(!tight_budget(None, 0));
    }

    #[test]
    fn eviction_timing_and_empty_heaps_follow_the_reclamation_profile() {
        use LowVramStrategy as S;
        let budget = 8 << 30;
        let normal = figures(budget, budget / 2);
        let busy = figures(budget, budget * 4 / 5);
        let over = figures(budget, budget);
        for selected in [S::Default, S::MemOnly] {
            assert_eq!(window_idle_limits(selected, Some(over), true, 10_000), (10_000, 2_000));
            assert_eq!(sparse_idle_limit(selected, Some(over), true, 2_000_000), 2_000_000);
        }
        for selected in [S::DelusionFix, S::Extreme] {
            assert_eq!(window_idle_limits(selected, Some(normal), true, 10_000), (10_000, 10_000));
            assert_eq!(window_idle_limits(selected, Some(busy), true, 10_000), (1_500, 1_500));
            assert_eq!(window_idle_limits(selected, Some(over), true, 10_000), (500, 500));
            assert_eq!(sparse_idle_limit(selected, Some(normal), true, 2_000_000), 250_000);
            assert_eq!(sparse_idle_limit(selected, Some(normal), false, 2_000_000), 2_000_000);
            assert_eq!(sparse_idle_limit(selected, Some(over), false, 2_000_000), 250_000);
            assert!(!releases_empty_card_heap(selected, pressure_flags(Some(normal)), 0));
            assert!(releases_empty_card_heap(selected, pressure_flags(Some(over)), 0));
        }
        assert!(releases_empty_card_heap(S::MemOnly, pressure_flags(Some(normal)), 0));
        assert!(releases_empty_card_heap(S::MemOnly, 0, TIGHT_BUDGET));
        assert!(!releases_empty_card_heap(S::Default, pressure_flags(Some(over)), 0));
    }
}

/// The bytes [`may_place`] allowed since the last look at the system.
static PLACED_SINCE: AtomicU64 = AtomicU64::new(0);

// What was given up and what went past the target, since the last line.
const LOOKS: usize = 0;
const LOOKS_OVER: usize = 1;
/// Kept textures dropped for the target, and their bytes.
pub(crate) const KEPT_DROPPED: usize = 2;
pub(crate) const KEPT_DROPPED_BYTES: usize = 3;
/// Textures placed in a heap made past the target (no room in the heaps
/// there were), and textures larger than a heap, given one of their own.
pub(crate) const PAST_TARGET: usize = 4;
pub(crate) const OWN_HEAP: usize = 5;
/// Streamed textures placed; those of them placed on 4 KiB, and the bytes
/// that took less than the default alignment would have
/// (`crate::texheap`).
pub(crate) const PLACED: usize = 6;
pub(crate) const PLACED_SMALL: usize = 7;
pub(crate) const PLACED_SMALL_SAVED: usize = 8;
const COUNTS: usize = 9;

static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

/// Counts `n` of `what` (one of the constants above).
pub(crate) fn add(what: usize, n: u64) {
    COUNT[what].fetch_add(n, Relaxed);
}

/// The budget's part of the account's line (`crate::hostmem` `line`), with
/// `kept` bytes of kept textures and the account `a`; the counts are since
/// the last call.
pub(crate) fn line(a: &crate::hostmem::Account, kept: u64) -> String {
    let c: [u64; COUNTS] = std::array::from_fn(|i| COUNT[i].swap(0, Relaxed));
    let mb = |b: u64| b >> 20;
    let Some(f) = figures() else {
        return "; the card's budget: the system reports no figures, so nothing is bounded".to_owned();
    };
    let mut by = [0u64; CLASSES.len()];
    for (pool, bytes) in a.largest(crate::hostmem::Place::Card) {
        by[class(pool) as usize] += bytes;
    }
    // The kept textures are the streamed pool's cache; the heaps' free
    // space is nobody's.
    let kept = kept.min(by[Class::TitleDemand as usize]);
    by[Class::TitleDemand as usize] -= kept;
    by[Class::Cache as usize] += kept + a.free[crate::hostmem::Place::Card as usize];
    let named: u64 = by.iter().sum();
    by[Class::Required as usize] += f.used.saturating_sub(named);
    let classes = CLASSES.iter().map(|&(class, name)| format!("{name} {}", mb(by[class as usize]))).collect::<Vec<_>>().join(", ");
    let heaps = crate::texheap::blocks().map_or(String::new(), |[blocks, pooled, all]| {
        format!(
            "; the streamed textures' heaps: {blocks} blocks ({} MB pooled), {} MB in heaps of one texture",
            mb(pooled),
            mb(all.saturating_sub(pooled))
        )
    });
    format!(
        "; the card's budget: target {} of a budget of {}{}, the use {} it by {}; by class: {classes} (what no pool names \
         is with the required){heaps}; since the last line: {} of {} looks over the target, {} kept textures dropped for \
         it ({} MB), {} textures placed in a heap made past it, {} given a heap of their own; of {} streamed textures \
         placed {} on 4 KiB, {} MB less than at 64 KiB",
        mb(f.target()),
        mb(f.budget),
        if f.budget < f.system { " (--card-budget)" } else { "" },
        if f.used > f.target() { "over" } else { "under" },
        mb(f.used.abs_diff(f.target())),
        c[LOOKS_OVER],
        c[LOOKS],
        c[KEPT_DROPPED],
        mb(c[KEPT_DROPPED_BYTES]),
        c[PAST_TARGET],
        c[OWN_HEAP],
        c[PLACED],
        c[PLACED_SMALL],
        mb(c[PLACED_SMALL_SAVED]),
    )
}

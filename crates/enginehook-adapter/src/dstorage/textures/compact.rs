//! Streamed textures moved out of sparse heap blocks, so that the blocks
//! empty and go back to Windows.
//!
//! What the title evicts leaves a hole in a heap, not a heap less: after
//! changes of scene the texture heaps hold hundreds of MiB free inside
//! sparse blocks, each kept alive by a few surviving textures. Those are moved
//! here to fuller blocks via GPU-to-GPU copy and exchanged atomically on the
//! slot's next drain.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, PoisonError};

use enginehook_core::budget::GAUGE;
use enginehook_core::resources::{Key, Listed, Replacement, Shrink};
use enginehook_d3d12::machine::memory::{held, memory_watch};
use enginehook_d3d12::resource::HostResource;
use enginehook_d3d12::resource::alloc::{BlockUse, HeapCategory};

use super::residency::{self, tail_mask};
use crate::device::DeviceOwner;

/// Between two rounds in play, and while the process holds more of the card
/// than Windows gives it.
const PLAY_MS: u64 = 5_000;
const OVER_MS: u64 = 1_000;
/// How long a texture whose copy found no fuller block is left alone: the
/// holes do not fit it for now.
pub(super) const COOL_MS: u64 = 60_000;
/// Between two lines of the log.
const LINE_MS: u64 = 60_000;

static NEXT_MS: AtomicU64 = AtomicU64::new(0);
/// The textures left alone (by their book and key), and until when.
static COOL: Mutex<Option<HashMap<(usize, Key), u64>>> = Mutex::new(None);

/// What names a book among all of the process.
fn book_of(owner: &DeviceOwner) -> usize {
    std::ptr::from_ref(owner) as usize
}
static LINE_AT_MS: AtomicU64 = AtomicU64::new(0);
/// Since the last line: moves exchanged and their bytes, copies that found no
/// fuller block, and the blocks of the last round (sparse, and of those the
/// ones a round moves textures out of).
static MOVED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static NO_PLACE: AtomicU64 = AtomicU64::new(0);
static BLOCKS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The block the texture `key` lies in; `None` for one with a heap of its own
/// or gone.
pub(super) fn block_of(owner: &DeviceOwner, key: Key) -> Option<BlockUse> {
    let allocator = owner.book().backend().allocator();
    owner
        .book()
        .with(key, |host, _| match host {
            HostResource::Texture(t) => allocator.block_use(t.allocation()?),
            _ => None,
        })
        .ok()
        .flatten()
}

/// The block of a filed texture that is at rest: every level its slot names
/// was written, and no raise of its slot is still on its way.
fn at_rest(owner: &DeviceOwner, listed: &Listed) -> Option<BlockUse> {
    let allocator = owner.book().backend().allocator();
    let named = tail_mask(listed.want, u32::from(listed.mips));
    owner
        .book()
        .with(listed.key, |host, _| match host {
            HostResource::Texture(t) if t.resident().before().is_none() && t.resident().covers(named).is_some() => {
                allocator.block_use(t.allocation()?)
            }
            _ => None,
        })
        .ok()
        .flatten()
}

/// What a round found.
#[derive(Debug, Default, PartialEq, Eq)]
struct Round {
    /// The candidates to choose, by their place in the list, the emptiest
    /// block's first.
    order: Vec<usize>,
    /// Blocks at most half full with a candidate in them, and those of them
    /// a round moves the candidates out of.
    sparse: u64,
    can_empty: u64,
}

/// Which of the `candidates` (place in the list, block) are moved: those of
/// the blocks at most half full that can empty. A block of the movable
/// textures' own can: what else lies in it is another slot's texture, at rest
/// some other time or on its way out. Any other block only when nothing but
/// candidates lies in it. Pure.
fn round(candidates: &[(usize, BlockUse)]) -> Round {
    let mut blocks: HashMap<(u8, u32, u32), (BlockUse, u64, Vec<usize>)> = HashMap::new();
    for (at, block) in candidates {
        let entry = blocks.entry(block.block).or_insert((*block, 0, Vec::new()));
        entry.1 += block.own;
        entry.2.push(*at);
    }
    let mut sparse: Vec<_> = blocks.into_values().filter(|(block, ..)| block.used * 2 <= block.size).collect();
    let all = sparse.len() as u64;
    sparse.retain(|(block, movable, _)| block.movable || *movable == block.used);
    // The emptiest first; the name decides between equals, so a round is deterministic.
    sparse.sort_by_key(|(block, ..)| (block.used, block.block));
    Round {
        can_empty: sparse.len() as u64,
        sparse: all,
        order: sparse.into_iter().flat_map(|(.., textures)| textures).collect(),
    }
}

/// One look, after each collect: starts a round when one is due.
pub(in crate::dstorage) fn tend(owner: &DeviceOwner) {
    let now = enginehook_contract::progress::now_ms();
    line(now);
    if now < NEXT_MS.load(Relaxed) {
        return;
    }
    NEXT_MS.store(now + if memory_watch::over_budget() { OVER_MS } else { PLAY_MS }, Relaxed);
    // In play, and only on a full card: a move takes a copy and a place in a
    // block's exchange, and while the title loads its textures still come.
    if enginehook_d3d12::present::pacer::in_play() && GAUGE.left() == 0 {
        start(owner, now);
    }
}

/// Starts a round at the time `now`: answers how many textures it chose.
pub(super) fn start(owner: &DeviceOwner, now: u64) -> usize {
    let book = owner.book();
    // The last round's replacements wait for their exchange.
    if book.given_up_len().1 != 0 || book.made_len() != 0 {
        return 0;
    }
    let listed = book.listed();
    let cool = {
        let mut cool = COOL.lock().unwrap_or_else(PoisonError::into_inner);
        let cool = cool.get_or_insert_with(HashMap::new);
        cool.retain(|_, until| *until > now);
        cool.clone()
    };
    let rests = |l: &Listed| if cool.contains_key(&(book_of(owner), l.key)) { None } else { at_rest(owner, l) };
    let candidates: Vec<(usize, BlockUse)> = listed.iter().enumerate().filter_map(|(at, l)| Some((at, rests(l)?))).collect();
    let found = round(&candidates);
    BLOCKS[0].store(found.sparse, Relaxed);
    BLOCKS[1].store(found.can_empty, Relaxed);
    let mut chosen = 0;
    for at in found.order {
        if book.choose_listed(&listed[at]) {
            chosen += 1;
        } else if chosen != 0 {
            // The room for replacements is taken: the rest is the next round's.
            break;
        }
    }
    if chosen != 0 {
        super::given_up::post(owner);
    }
    chosen
}

/// The copy of a texture that gave up nothing, where it came to lie in a
/// fuller block; `None`: there is no such place now, or the texture went away
/// or is not at rest any more. Never a stop: the texture stays where it is.
pub(super) fn make(owner: &DeviceOwner, shrink: &Shrink) -> Option<Replacement> {
    let up = &shrink.up;
    let from = block_of(owner, shrink.key)?;
    let allocator = owner.book().backend().allocator();
    let room = owner.book().with(shrink.key, |host, _| match host {
        HostResource::Texture(t) => t.allocation().is_some_and(|a| allocator.has_room_like(a)),
        _ => false,
    });
    if room != Ok(true) {
        return no_place(owner, shrink.key);
    }
    let Ok((key, raw)) = residency::book_chain(owner, &up.plan, up.top) else { return no_place(owner, shrink.key) };
    let placed = block_of(owner, key).is_some_and(|to| to.denser_than(&from));
    if placed && super::given_up::copy_levels(owner, shrink, key).is_ok() {
        return Some(Replacement { key, raw });
    }
    residency::unbook(owner, key, raw);
    no_place(owner, shrink.key)
}

/// No fuller block has a hole for the copy of `key`, or its levels could not
/// be copied now: it is left alone for a while.
fn no_place(owner: &DeviceOwner, key: Key) -> Option<Replacement> {
    NO_PLACE.fetch_add(1, Relaxed);
    let until = enginehook_contract::progress::now_ms() + COOL_MS;
    COOL.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert_with(HashMap::new).insert((book_of(owner), key), until);
    None
}

/// A move's exchange: the slot names the copy now.
pub(super) fn moved(bytes: u64) {
    MOVED[0].fetch_add(1, Relaxed);
    MOVED[1].fetch_add(bytes, Relaxed);
}

/// The minute's line, when anything was moved or found no place.
fn line(now: u64) {
    if now < LINE_AT_MS.load(Relaxed) {
        return;
    }
    LINE_AT_MS.store(now + LINE_MS, Relaxed);
    let [moved, bytes] = [&MOVED[0], &MOVED[1]].map(|v| v.swap(0, Relaxed));
    let no_place = NO_PLACE.swap(0, Relaxed);
    if moved != 0 || no_place != 0 {
        let figures = Figures {
            moved,
            bytes,
            no_place,
            sparse: BLOCKS[0].load(Relaxed),
            can_empty: BLOCKS[1].load(Relaxed),
            own: held::bytes(HeapCategory::Movable),
            others: held::bytes(HeapCategory::Textures),
        };
        enginehook_contract::elog!(perf, info, "{}", text(&figures));
    }
}

struct Figures {
    moved: u64,
    bytes: u64,
    no_place: u64,
    sparse: u64,
    can_empty: u64,
    /// The heaps of the movable textures' own blocks, and of the other
    /// sampled textures'.
    own: u64,
    others: u64,
}

/// The line from its figures (pure: tested without a device).
fn text(f: &Figures) -> String {
    format!(
        "compaction: {} streamed textures of {} MiB moved to fuller blocks since the last line, {} copies found no fuller block; \
         at the last look {} blocks with such textures were at most half full and {} of them can empty; \
         their own heaps {} MiB, the other texture heaps {} MiB",
        f.moved,
        f.bytes >> 20,
        f.no_place,
        f.sparse,
        f.can_empty,
        f.own >> 20,
        f.others >> 20
    )
}

#[cfg(test)]
#[path = "tests_compact.rs"]
mod tests;

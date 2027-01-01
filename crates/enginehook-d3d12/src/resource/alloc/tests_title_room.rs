//! The title's streaming at a full card, on the real range allocator and the
//! real gauge, without a device: what it is told it may load when other
//! memory carried the process past the title's limit.

use std::cell::Cell;
use std::collections::VecDeque;

use enginehook_contract::refusal::Refusal;
use enginehook_core::budget::{Gauge, HOLE_ROOM, LiveMark, SPARE_MOST, content_fit, engine_budget};

use super::pool::{self, BlockSource, Pool, PoolAlloc};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const BLOCK: u64 = 64 * MIB;
/// The title admits in units of 64 KiB.
const UNIT: u64 = 64 << 10;
/// Frames between an admission and the texture's place in a block.
const LATE: u64 = 3;
/// Frames between two readings of the free room (once a second).
const SECOND: u64 = 100;

#[derive(Default)]
struct Blocks {
    live: Cell<u64>,
}

impl BlockSource for Blocks {
    type Block = ();
    fn create(&self) -> Result<(), Refusal> {
        self.live.set(self.live.get() + 1);
        Ok(())
    }
    fn destroyed(&self, _: &()) {
        self.live.set(self.live.get() - 1);
    }
}

/// Texture sizes as streamed: many small, few of a whole top level.
const SIZES: [u64; 8] = [320 << 10, 384 << 10, 704 << 10, 1408 << 10, 1408 << 10, 2816 << 10, 5504 << 10, 11008 << 10];

/// What the title was told before the room past the limit existed.
fn before(g: &Gauge) -> u64 {
    g.used().saturating_sub(g.spare().min(SPARE_MOST))
}

struct Card {
    told: fn(&Gauge) -> u64,
    os_budget: u64,
    /// Memory the title's check does not see.
    outside: u64,
    gauge: Gauge,
    /// The most the title held while the budget had room, for the room to load
    /// back what it evicted; `None`: the title is told as before that room existed.
    holes: Option<LiveMark>,
    blocks: Blocks,
    pool: crate::locks::NativeMutex<Pool<()>>,
    textures: Vec<PoolAlloc>,
    wanted: VecDeque<u64>,
    coming: VecDeque<(u64, u64)>,
    frame: u64,
    seed: u64,
    loaded: u64,
    most_used: u64,
}

impl Card {
    fn new(told: fn(&Gauge) -> u64, os_budget: u64) -> Self {
        Self {
            told,
            os_budget,
            outside: 0,
            gauge: Gauge::new(),
            holes: None,
            blocks: Blocks::default(),
            pool: crate::locks::NativeMutex::new(&crate::locks::HEAP_POOL, Pool::new(BLOCK, UNIT, BLOCK / 4)),
            textures: Vec::new(),
            wanted: VecDeque::new(),
            coming: VecDeque::new(),
            frame: 0,
            seed: 0x9E37_79B9_7F4A_7C15,
            loaded: 0,
            most_used: 0,
        }
    }

    fn random(&mut self, below: usize) -> usize {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        (self.seed % below as u64) as usize
    }

    fn used(&self) -> u64 {
        self.outside + self.blocks.live.get() * BLOCK
    }

    fn free_room(&self) -> u64 {
        self.pool.lock().unwrap().free_bytes()
    }

    /// The content in the blocks.
    fn live(&self) -> u64 {
        self.blocks.live.get() * BLOCK - self.free_room()
    }

    /// What fits of it beside the memory outside.
    fn fit(&self) -> u64 {
        content_fit(self.os_budget, self.used(), self.blocks.live.get() * BLOCK)
    }

    fn place(&mut self, size: u64) {
        let (a, ()) = pool::alloc(&self.pool, &self.blocks, size, UNIT).expect("a texture's place");
        self.textures.push(a);
    }

    /// Drops one texture the title no longer asks for; its bytes.
    fn evict(&mut self) -> u64 {
        let at = self.random(self.textures.len());
        let a = self.textures.swap_remove(at);
        pool::free(&self.pool, &self.blocks, &a).expect("its range");
        a.size
    }

    /// One frame: what is told, the admission (one pass, stops at the first
    /// texture without room), and the textures admitted [`LATE`] frames ago.
    fn step(&mut self) {
        self.gauge.publish_query(self.os_budget, self.used(), 0);
        if self.frame % SECOND == 0 {
            self.gauge.publish_spare(self.free_room());
        }
        // The room in the holes is read five times a second.
        if self.frame.is_multiple_of(SECOND / 5) {
            let usable = self.pool.lock().unwrap().largest_holes();
            let (live, fit) = (self.live(), self.fit());
            if let Some(mark) = &mut self.holes {
                self.gauge.publish_holes(mark.read(self.gauge.left(), usable, live, fit));
            }
        }
        let mut units = self.gauge.budget().saturating_sub((self.told)(&self.gauge)) / UNIT;
        while let Some(size) = self.wanted.front().copied() {
            let Some(left) = units.checked_sub(size.div_ceil(UNIT)) else { break };
            units = left;
            self.wanted.pop_front();
            self.coming.push_back((self.frame + LATE, size));
        }
        while self.coming.front().is_some_and(|(due, _)| *due <= self.frame) {
            let (_, size) = self.coming.pop_front().unwrap();
            self.place(size);
            self.loaded += size;
        }
        self.most_used = self.most_used.max(self.used());
        self.frame += 1;
    }
}

/// Two states of a full 16 GB card, as held, texture blocks and free in them, with
/// 12.7 GiB from Windows: memory outside the title's check grew past its limit.
const HELD: [[u64; 3]; 2] = [
    [12 * GIB + 300 * MIB, 2600 * MIB, 700 * MIB],
    [12 * GIB + 100 * MIB, 1900 * MIB, 400 * MIB],
];

fn full_card(told: fn(&Gauge) -> u64, [held, blocks, free]: [u64; 3]) -> Card {
    let mut card = Card::new(told, 12 * GIB + 700 * MIB);
    while card.blocks.live.get() * BLOCK < blocks {
        let size = SIZES[card.random(SIZES.len())];
        card.place(size);
    }
    while card.free_room() < free {
        card.evict();
    }
    card.outside = held - card.blocks.live.get() * BLOCK;
    card.holes = Some(LiveMark::new());
    // The world is loaded: one reading says what the title holds, as the game's
    // readings do while it loads.
    card.step();
    assert!(held - card.free_room().min(SPARE_MOST) > engine_budget(card.os_budget), "past the limit by more than the free room counts");
    card
}

/// 60 seconds in which the scene moves on: the title drops a texture and
/// wants another one twice a frame. Answers what it dropped.
fn move_on(card: &mut Card) -> u64 {
    let mut dropped = 0;
    for _ in 0..60 * SECOND {
        for _ in 0..2 {
            if card.wanted.len() < 400 && card.textures.len() > 100 {
                dropped += card.evict();
                let size = SIZES[card.random(SIZES.len())];
                card.wanted.push_back(size);
            }
        }
        card.step();
    }
    dropped
}

#[test]
fn past_the_limit_the_title_loads_into_the_room_it_frees() {
    // The first seconds, with 50 textures dropped and as many wanted.
    let seconds = |told, state| {
        let mut card = full_card(told, state);
        for _ in 0..50 {
            card.evict();
            card.wanted.push_back(SIZES[2]);
        }
        for _ in 0..3 * SECOND {
            card.step();
        }
        card
    };
    for state in HELD {
        let old = seconds(before, state);
        assert_eq!(old.loaded, 0, "50 textures dropped and not one loaded");
        assert!(old.free_room() > state[2], "with more free room in the blocks than at the start");
        let card = seconds(Gauge::title_used, state);
        assert_eq!((card.loaded, card.wanted.len()), (50 * SIZES[2], 0), "all of them loaded");
    }
}

#[test]
fn a_minute_at_a_full_card_loads_what_it_drops_and_stays_under_the_os_budget() {
    for state in HELD {
        let mut card = full_card(Gauge::title_used, state);
        let dropped = move_on(&mut card);
        assert!(card.loaded * 10 >= dropped * 9, "loaded {} of {} MiB", card.loaded / MIB, dropped / MIB);
        let over = card.most_used.saturating_sub(card.os_budget);
        assert_eq!(over, 0, "{} MiB over the OS budget", over / MIB);
    }
}

/// The play log this room was made for: Windows moved some of the game's memory
/// out, the budget the title is told went under what the process holds, and
/// from then on the title was told of no room at all.
fn lowered(told_holes: bool, state: [u64; 3]) -> Card {
    let mut card = full_card(Gauge::title_used, state);
    card.os_budget = state[0] - 300 * MIB;
    if !told_holes {
        card.holes = None;
    }
    card
}

/// A full card where the content in the blocks is what fits beside the rest
/// ([`content_fit`]) and a block more: nothing is left under the budget, and
/// what the title evicts it may load again.
fn fitting(state: [u64; 3]) -> Card {
    let mut card = full_card(Gauge::title_used, state);
    card.os_budget = card.outside + card.live() / 3 * 4 + BLOCK;
    assert!(card.os_budget < card.used() + enginehook_core::budget::REUSE_KEEP, "no room but the holes");
    card
}

#[test]
fn over_the_budget_the_title_s_content_comes_down_to_what_fits_and_stays() {
    for state in HELD {
        let mut card = lowered(true, state);
        let (held, fit) = (card.live(), card.fit());
        assert!(fit + 2 * BLOCK < held, "the card holds {} MiB of content and {} fit", held / MIB, fit / MIB);
        move_on(&mut card);
        for _ in 0..SECOND {
            card.step();
        }
        let live = card.live();
        assert!(live <= fit + 2 * BLOCK, "{} MiB of content where {} fit", live / MIB, fit / MIB);
        assert!(live * 10 >= fit * 9, "{} MiB of content where {} fit", live / MIB, fit / MIB);
        assert!(card.loaded > 0, "and the scene still moves on");
    }
}

#[test]
fn under_a_lowered_budget_the_title_still_loads_into_the_holes_it_leaves() {
    for state in HELD {
        let mut old = lowered(false, state);
        let dropped = move_on(&mut old);
        assert!(dropped > 0 && old.loaded == 0, "loaded {} of {} MiB", old.loaded / MIB, dropped / MIB);
        assert!(old.free_room() > state[2] + dropped / 2, "what it dropped is free room in blocks the process still holds");

        let mut card = lowered(true, state);
        let dropped = move_on(&mut card);
        assert!(card.loaded * 10 >= dropped * 9, "loaded {} of {} MiB", card.loaded / MIB, dropped / MIB);
        let grown = card.most_used.saturating_sub(state[0]);
        assert!(grown <= BLOCK, "{} MiB of new blocks", grown / MIB);
    }
}

#[test]
fn a_change_of_scene_under_a_lowered_budget_comes_back() {
    for state in HELD {
        let mut card = lowered(true, state);
        let mut dropped = 0;
        for _ in 0..card.textures.len() / 3 {
            dropped += card.evict();
        }
        let mut wanted = 0;
        while wanted < dropped {
            let size = SIZES[card.random(SIZES.len())];
            card.wanted.push_back(size);
            wanted += size;
        }
        for _ in 0..30 * SECOND {
            card.step();
        }
        assert!(card.loaded * 10 >= dropped * 9, "loaded {} of {} MiB", card.loaded / MIB, dropped / MIB);
        let grown = card.most_used.saturating_sub(state[0]);
        assert!(grown <= BLOCK, "{} MiB of new blocks", grown / MIB);
    }
}

fn small_holes_large_asks(card: &mut Card) -> u64 {
    let small: Vec<usize> = (0..card.textures.len()).filter(|&i| card.textures[i].size <= SIZES[1]).collect();
    let mut gone = 0;
    for at in small.into_iter().rev() {
        let a = card.textures.swap_remove(at);
        pool::free(&card.pool, &card.blocks, &a).expect("its range");
        gone += a.size;
    }
    for _ in 0..2000 {
        card.wanted.push_back(SIZES[7]);
    }
    gone
}

const OVER: u64 = (LATE + SECOND / 5) * HOLE_ROOM;

#[test]
fn loads_that_fit_no_hole_come_back_as_far_as_what_went_and_no_further() {
    for state in HELD {
        let mut card = fitting(state);
        let held = card.used();
        let gone = small_holes_large_asks(&mut card);
        let mut after_a_minute = 0;
        for minute in 1..=5 {
            for _ in 0..60 * SECOND {
                card.step();
            }
            if minute == 1 {
                after_a_minute = card.loaded;
            }
        }
        assert!(card.loaded * 10 >= gone * 9, "loaded {} of the {} MiB that went", card.loaded / MIB, gone / MIB);
        assert!(card.loaded <= gone + OVER, "loaded {} MiB for {} that went", card.loaded / MIB, gone / MIB);
        assert_eq!(card.loaded, after_a_minute, "and nothing after the first minute");
        assert!(!card.wanted.is_empty(), "the test asks for more than fits");
        let grown = card.most_used.saturating_sub(held);
        assert!(grown <= card.loaded + BLOCK, "{} MiB of new blocks for {} MiB loaded", grown / MIB, card.loaded / MIB);
    }
}

#[test]
fn a_scene_that_goes_after_the_heaps_grew_comes_back_too() {
    for state in HELD {
        let mut card = fitting(state);
        small_holes_large_asks(&mut card);
        for _ in 0..60 * SECOND {
            card.step();
        }
        card.wanted.clear();
        let (before, held) = (card.loaded, card.used());
        let mut dropped = 0;
        for _ in 0..card.textures.len() / 3 {
            dropped += card.evict();
        }
        let mut wanted = 0;
        while wanted < dropped {
            let size = SIZES[card.random(SIZES.len())];
            card.wanted.push_back(size);
            wanted += size;
        }
        for _ in 0..30 * SECOND {
            card.step();
        }
        let loaded = card.loaded - before;
        assert!(loaded * 10 >= dropped * 9, "loaded {} of {} MiB", loaded / MIB, dropped / MIB);
        let grown = card.most_used.saturating_sub(held);
        assert!(grown <= 2 * BLOCK, "{} MiB of new blocks", grown / MIB);
    }
}

#[test]
fn the_largest_holes_are_one_hole_of_each_block_and_never_more_than_is_free() {
    let blocks = Blocks::default();
    let pool = crate::locks::NativeMutex::new(&crate::locks::HEAP_POOL, Pool::new(BLOCK, UNIT, BLOCK / 4));
    let holes = || pool.lock().unwrap().largest_holes();
    assert_eq!(holes(), 0, "no block, no hole");
    let full: Vec<PoolAlloc> = (0..16).map(|_| pool::alloc(&pool, &blocks, 4 * MIB, UNIT).expect("a place").0).collect();
    assert_eq!((blocks.live.get(), holes()), (1, 0));
    let (_one, ()) = pool::alloc(&pool, &blocks, 4 * MIB, UNIT).expect("a place");
    assert_eq!((blocks.live.get(), holes()), (2, 60 * MIB));
    for a in full.iter().step_by(2) {
        pool::free(&pool, &blocks, a).expect("its range");
    }
    assert_eq!(pool.lock().unwrap().free_bytes(), 92 * MIB);
    let one = holes() - 60 * MIB;
    assert!((4 * MIB..4 * MIB + MIB / 2).contains(&one), "{} KiB", one >> 10);
}

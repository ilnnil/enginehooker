//! Which textures a round moves (module `compact`), and its line: no device.

use super::*;

const MIB: u64 = 1 << 20;

/// A texture of `own` MiB in block `block`, which has `used` MiB in use; a
/// block from 100 on is one of the movable textures' own.
fn in_block(block: u32, used: u64, own: u64) -> BlockUse {
    BlockUse { block: (2, block, 1), movable: block >= 100, used: used * MIB, size: 64 * MIB, own: own * MIB }
}

#[test]
fn a_round_takes_the_blocks_that_can_empty_the_emptiest_first() {
    let candidates = [
        (0, in_block(1, 12, 8)),
        (1, in_block(1, 12, 4)),
        (2, in_block(2, 6, 6)),
        (3, in_block(3, 20, 5)),
        (4, in_block(4, 40, 40)),
        (5, in_block(5, 32, 32)),
    ];
    let found = round(&candidates);
    assert_eq!(found.order, [2, 0, 1, 5]);
    assert_eq!((found.sparse, found.can_empty), (4, 3));
    assert_eq!(round(&[]), Round::default());
}

#[test]
fn a_block_of_their_own_empties_whatever_else_lies_in_it() {
    let candidates = [
        (0, in_block(100, 20, 5)),
        (1, in_block(3, 20, 5)),
        (2, in_block(101, 40, 5)),
        (3, in_block(102, 10, 3)),
        (4, in_block(102, 10, 3)),
    ];
    let found = round(&candidates);
    assert_eq!(found.order, [3, 4, 0]);
    assert_eq!((found.sparse, found.can_empty), (3, 2));
}

#[test]
fn the_line_says_what_was_moved_and_what_could_be() {
    let figures = Figures { moved: 310, bytes: 96 * MIB, no_place: 4, sparse: 41, can_empty: 39, own: 840 * MIB, others: 520 * MIB };
    assert_eq!(
        text(&figures),
        "compaction: 310 streamed textures of 96 MiB moved to fuller blocks since the last line, 4 copies found no fuller block; \
         at the last look 41 blocks with such textures were at most half full and 39 of them can empty; \
         their own heaps 840 MiB, the other texture heaps 520 MiB"
    );
}

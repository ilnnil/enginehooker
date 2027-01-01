//! The card's memory by what holds it, for the minute's line: the heaps of
//! each kind, the bytes free inside their blocks, and what the process holds
//! outside the allocator's heaps.

use std::fmt::Write as _;

use super::held;
use crate::heap::HeapKind;
use crate::resource::alloc::{Allocator, CategoryStats, HeapCategory};

/// The kinds, as the performance panel names them, and their categories.
const KINDS: [(&str, &[HeapCategory]); 4] = [
    ("textures", &[HeapCategory::Textures, HeapCategory::Movable]),
    ("buffers", &[HeapCategory::Buffers]),
    ("targets", &[HeapCategory::Written, HeapCategory::RtDs, HeapCategory::Msaa]),
    ("ray tracing", &[HeapCategory::Accel, HeapCategory::Build]),
];

/// The title's streamed content: the bytes in use, the most it held while the
/// budget had room ([`enginehook_core::budget::LiveMark`]), how much of that
/// it may hold again beside the rest of the card
/// ([`enginehook_core::budget::content_fit`]), and the room it has now to
/// load back what it evicted ([`enginehook_core::budget::hole_room`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Streamed {
    pub live: u64,
    pub mark: u64,
    pub most: u64,
    pub room: u64,
}

/// The line: `usage` is what Windows counts for the process on the card.
pub(crate) fn line(allocator: &Allocator, usage: u64, streamed: Streamed) -> String {
    use enginehook_core::budget::MemoryUsage as _;
    let (rows, _) = allocator.stats();
    let kinds = KINDS.map(|(name, categories)| (name, categories.iter().map(|&c| held::bytes(c)).sum(), free(&rows, categories)));
    let here = allocator.local_bytes();
    text(&super::shared_ledger::outside_text(usage, here), &kinds, streamed)
}

/// The bytes free inside the card-local pool blocks of `categories`.
fn free(rows: &[CategoryStats], categories: &[HeapCategory]) -> u64 {
    rows.iter()
        .filter(|row| matches!(row.class, Some(HeapKind::Default | HeapKind::GpuUpload)))
        .filter(|row| row.category.is_some_and(|c| categories.contains(&c)))
        .map(|row| row.heap_bytes.saturating_sub(row.used_bytes))
        .sum()
}

/// The line from its figures (pure: tested without a device).
fn text(outside: &str, kinds: &[(&str, u64, u64)], streamed: Streamed) -> String {
    let mib = |bytes: u64| bytes >> 20;
    let mut out = String::from("card memory by kind, MiB held (free inside):");
    for (name, held, free) in kinds {
        let _ = write!(out, " {name} {} ({}),", mib(*held), mib(*free));
    }
    let _ = write!(
        out,
        " {outside}; streamed content in use {} of the {} held when the card filled, {} of it fit beside the rest, room to load back {}",
        mib(streamed.live),
        mib(streamed.mark),
        mib(streamed.most),
        mib(streamed.room)
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    #[test]
    fn the_line_names_each_kind_its_free_room_and_the_rest() {
        let kinds = [("textures", 3904 * MIB, 812 * MIB), ("buffers", 1312 * MIB, 240 * MIB)];
        let streamed = Streamed { live: 1410 * MIB, mark: 2500 * MIB, most: 2076 * MIB, room: 64 * MIB };
        assert_eq!(
            text("outside the heaps 1500 = the driver and the rest 1500", &kinds, streamed),
            "card memory by kind, MiB held (free inside): textures 3904 (812), buffers 1312 (240), \
             outside the heaps 1500 = the driver and the rest 1500; \
             streamed content in use 1410 of the 2500 held when the card filled, 2076 of it fit beside the rest, room to load back 64"
        );
    }

    #[test]
    fn free_room_counts_the_card_s_own_pools_of_the_kind() {
        let row = |class, category, heap: u64, used: u64| CategoryStats {
            class: Some(class),
            category: Some(category),
            heap_bytes: heap * MIB,
            used_bytes: used * MIB,
            ..Default::default()
        };
        let rows = [
            row(HeapKind::Default, HeapCategory::Buffers, 640, 500),
            row(HeapKind::GpuUpload, HeapCategory::Buffers, 96, 80),
            row(HeapKind::Upload, HeapCategory::Buffers, 64, 8),
            row(HeapKind::Default, HeapCategory::Written, 512, 500),
            row(HeapKind::Default, HeapCategory::Msaa, 16, 10),
        ];
        assert_eq!(free(&rows, &[HeapCategory::Buffers]), 156 * MIB, "system memory is not the card's");
        assert_eq!(free(&rows, KINDS[2].1), 18 * MIB);
        assert_eq!(free(&rows, &[HeapCategory::Textures]), 0);
    }
}

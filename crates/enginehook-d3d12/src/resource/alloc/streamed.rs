//! The pools the title's streamed content goes to, read for the room the
//! title has for loading back what it evicted
//! ([`enginehook_core::budget::LiveMark`]).

use enginehook_contract::refusal::Refusal;
use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC;

use super::heaps::{Allocation, Allocator, HeapCategory, Kind, SizeClass, pool_block_bytes, pool_index};
use super::pool::PoolAlloc;
use crate::heap::HeapKind;

/// The categories the title's streamed content goes to: sampled textures,
/// those of streamed slots apart, and the buffers the GPU only reads
/// (geometry). An eviction leaves its hole in one of their blocks.
pub(crate) const STREAMED: [HeapCategory; 3] = [HeapCategory::Textures, HeapCategory::Movable, HeapCategory::Buffers];

/// The pool range of `a` and its size class; `None` for a heap of its own.
fn pooled(a: &Allocation) -> Option<(&PoolAlloc, SizeClass)> {
    if let Kind::Pooled(range, size) = &a.kind { Some((range, *size)) } else { None }
}

/// The default-memory pool blocks of [`STREAMED`], as one reading.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Holes {
    /// The bytes of each block's largest hole, together: what a load finds
    /// without a new block.
    pub usable: u64,
    /// All the bytes free inside the blocks.
    pub free: u64,
}

impl Allocator {
    /// What the title evicts leaves its holes here, and what it loads next
    /// looks for one here. Short pool locks: the memory reader, several
    /// times a second.
    pub fn streamed_holes(&self) -> Holes {
        STREAMED
            .iter()
            .flat_map(|&category| [SizeClass::Small, SizeClass::Medium].map(|size| pool_index(HeapKind::Default, category, size)))
            .fold(Holes::default(), |holes, i| {
                let pool = self.pool(i);
                Holes { usable: holes.usable + pool.largest_holes(), free: holes.free + pool.free_bytes() }
            })
    }
}

/// The pool block a range lies in, for moving what is alone in a sparse block
/// to a fuller one so that the sparse one empties and goes back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockUse {
    /// Names the block among all pools; nothing else.
    pub block: (u8, u32, u32),
    /// The block is one of the movable textures' own ([`HeapCategory::Movable`]):
    /// whatever else lies in it can be moved too, or goes by itself.
    pub movable: bool,
    /// The bytes in use in the block, this range's among them, and its size.
    pub used: u64,
    pub size: u64,
    /// The range's own bytes.
    pub own: u64,
}

impl BlockUse {
    /// The bytes others have in the block.
    pub fn others(&self) -> u64 {
        self.used.saturating_sub(self.own)
    }

    /// Whether a copy placed as `self` leaves the range of `from` in a fuller
    /// block than it was: another block, with more of others' bytes in it. A
    /// block made for the copy has none, and a move between two blocks goes one
    /// way only.
    pub fn denser_than(&self, from: &BlockUse) -> bool {
        self.block != from.block && self.others() > from.others()
    }
}

impl Allocator {
    /// Whether a block of `a`'s pool may take a range like it without a new
    /// block. One short pool lock.
    pub fn has_room_like(&self, a: &Allocation) -> bool {
        pooled(a).is_some_and(|(_, size)| self.pool(pool_index(a.class(), a.category(), size)).has_room(a.size()))
    }

    /// The block `a` lies in; `None` for a heap of its own, or a range
    /// already returned. One short pool lock.
    pub fn block_use(&self, a: &Allocation) -> Option<BlockUse> {
        let (range, size) = pooled(a)?;
        let pool = pool_index(a.class(), a.category(), size);
        let used = self.pool(pool).block_used(range)?;
        let size = pool_block_bytes(self.block_bytes(), (a.class(), a.category(), size));
        let movable = a.category() == HeapCategory::Movable;
        Some(BlockUse { block: (pool as u8, range.block, range.block_epoch), movable, used, size, own: a.size() })
    }

    /// The category of a sampled texture of `desc`: the movable textures' own
    /// for one whose maker says it can be exchanged for a copy (`movable`), as
    /// [`Allocator::category_for`] otherwise. What the card writes stays where
    /// that puts it.
    pub(super) fn texture_category(&self, desc: &D3D12_RESOURCE_DESC, movable: bool) -> Result<HeapCategory, Refusal> {
        let category = self.category_for(HeapKind::Default, desc)?;
        Ok(if movable && category == HeapCategory::Textures { HeapCategory::Movable } else { category })
    }
}

#[cfg(test)]
mod tests {
    use super::BlockUse;

    const MIB: u64 = 1 << 20;

    #[test]
    fn a_copy_goes_to_a_fuller_block_or_stays() {
        let of = |block: u32, used: u64, own: u64| BlockUse { block: (2, block, 1), movable: false, used: used * MIB, size: 64 * MIB, own: own * MIB };
        let from = of(1, 9, 4);
        assert!(of(2, 40, 4).denser_than(&from));
        assert!(!of(1, 13, 4).denser_than(&from), "a hole of its own block");
        assert!(!of(3, 4, 4).denser_than(&from), "a block made for it");
        assert!(!of(3, 9, 4).denser_than(&from), "no fuller: two such blocks would exchange for ever");
        assert!(of(3, 10, 4).denser_than(&from) && !from.denser_than(&of(3, 10, 4)), "one way only");
    }
}

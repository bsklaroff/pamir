//! The blocks of 128 pairs. A namespace's pods take their addresses from the
//! blocks it holds.
//! A namespace takes a block when its pod finds no free pair in the blocks
//! it holds, and gives a block up once no pod holds a pair in it, after the
//! tables are loaded without the block's entries. An opening for a
//! namespace's `internet` pods is then one entry for each of its blocks.

use std::collections::{BTreeMap, BTreeSet};

use pamir_identifiers::Namespace;

use crate::{BlockNumber, PairNumber};

/// A block a namespace holds, and the pairs held in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// The namespace that holds it.
    pub namespace: Namespace,
    /// The pair after which the next is given.
    pub last_pair: Option<PairNumber>,
    /// The pairs that pods hold.
    pub held: BTreeSet<PairNumber>,
    /// When the namespace took the block, counted in blocks taken on the
    /// node, so that its oldest block fills first.
    pub taken: u64,
    /// Whether the block is being given up: it emptied, and the caller is
    /// loading the tables without its entries. No pair is given from it.
    pub releasing: bool,
}

/// Every block held on the node, and the counter for blocks. The worker role's
/// store keeps it, each change committed before it is used.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Blocks {
    /// Each held block.
    pub blocks: BTreeMap<BlockNumber, Block>,
    /// The block after which the next is given.
    pub last_block: Option<BlockNumber>,
    /// How many blocks have been taken on the node.
    pub blocks_taken: u64,
}

/// A pair given to a pod.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Taken {
    /// The block that holds it.
    pub block: BlockNumber,
    /// The pair.
    pub pair: PairNumber,
    /// Whether the namespace took the block for it. A new block changes the
    /// tables where an opening covers the namespace.
    pub new_block: bool,
}

impl Blocks {
    /// Gives a pod of `namespace` a pair: the next free pair after the last
    /// given in the namespace's oldest block that has one, so that its last
    /// blocks empty first when it shrinks. Where every block it holds is
    /// full it takes the next free block after the last given, wrapping
    /// round, so that a block returns to another namespace as late as it
    /// can. None where every block is held and full.
    pub fn take(&mut self, namespace: &Namespace) -> Option<Taken> {
        let mut oldest_first: Vec<(&BlockNumber, &mut Block)> = self.blocks.iter_mut().collect();
        oldest_first.sort_by_key(|(_, block)| block.taken);
        for (number, block) in oldest_first {
            if &block.namespace == namespace
                && !block.releasing
                && let Some(pair) = next_free(block.last_pair, &block.held)
            {
                block.held.insert(pair);
                block.last_pair = Some(pair);
                return Some(Taken {
                    block: *number,
                    pair,
                    new_block: false,
                });
            }
        }
        let start = self.last_block.map_or(0, BlockNumber::get);
        let number = (1..=255_u16)
            .filter_map(|offset| u8::try_from((u16::from(start) + offset - 1) % 255 + 1).ok())
            .filter_map(BlockNumber::new)
            .find(|number| !self.blocks.contains_key(number))?;
        let pair = PairNumber::new(0)?;
        self.blocks.insert(
            number,
            Block {
                namespace: namespace.clone(),
                last_pair: Some(pair),
                held: BTreeSet::from([pair]),
                taken: self.blocks_taken,
                releasing: false,
            },
        );
        self.blocks_taken += 1;
        self.last_block = Some(number);
        Some(Taken {
            block: number,
            pair,
            new_block: true,
        })
    }

    /// Frees a pod's pair, once its records are deleted and the tables are
    /// loaded without its entries. Returns the block if no pod holds a pair
    /// in it now: the block is then being given up, and gives no pair. The
    /// caller loads the tables without the block's entries, and then calls
    /// [`Blocks::release`].
    pub fn free(
        &mut self,
        namespace: &Namespace,
        block: BlockNumber,
        pair: PairNumber,
    ) -> Option<BlockNumber> {
        let held = self
            .blocks
            .get_mut(&block)
            .filter(|held| &held.namespace == namespace)?;
        held.held.remove(&pair);
        held.releasing = held.held.is_empty();
        held.releasing.then_some(block)
    }

    /// Gives up a block that is being given up, so another namespace may
    /// take it.
    pub fn release(&mut self, block: BlockNumber) {
        if self.blocks.get(&block).is_some_and(|held| held.releasing) {
            self.blocks.remove(&block);
        }
    }

    /// The blocks `namespace` holds and is not giving up: the blocks whose
    /// entries the next load holds.
    pub fn of(&self, namespace: &Namespace) -> Vec<BlockNumber> {
        self.blocks
            .iter()
            .filter(|(_, block)| &block.namespace == namespace && !block.releasing)
            .map(|(number, _)| *number)
            .collect()
    }
}

/// The next free pair after `last`, wrapping round, if one is free.
fn next_free(last: Option<PairNumber>, held: &BTreeSet<PairNumber>) -> Option<PairNumber> {
    let start = last.map_or(127, PairNumber::get);
    (1..=128_u16)
        .filter_map(|offset| u8::try_from((u16::from(start) + offset) % 128).ok())
        .filter_map(PairNumber::new)
        .find(|pair| !held.contains(pair))
}

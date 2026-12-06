use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netwall::{Block, BlockNumber, Blocks, PairNumber, Range};
use pamir_wire_format::name::Namespace;

/// A namespace's pods fill its oldest block first, and the namespace takes the
/// next free block when every block it holds is full. Another namespace takes a
/// block of its own. A block whose last pod ends is given up once the caller
/// has loaded the tables, and returns to another namespace as late as it can.
#[test]
fn gives_pairs_from_blocks() -> Result<(), Box<dyn Error>> {
    let range = Range::DEFAULT;
    let web = "web".parse()?;
    let ci = "ci".parse()?;
    let mut blocks = Blocks::default();
    let mut outcomes = String::new();
    let mut taken = Vec::new();
    for _ in 0..129 {
        taken.push(blocks.take(&web).ok_or("no pair")?);
    }
    let first = taken[0];
    let last = taken[128];
    writeln!(
        outcomes,
        "web's first: {first:?}, pod {}",
        range.pair(first.block, first.pair).pod
    )?;
    writeln!(
        outcomes,
        "web's 129th: {last:?}, pod {}",
        range.pair(last.block, last.pair).pod
    )?;
    let other = blocks.take(&ci).ok_or("no pair")?;
    writeln!(outcomes, "ci's first: {other:?}")?;
    writeln!(
        outcomes,
        "freed, not the last of its block: {:?}",
        blocks.free(&web, first.block, first.pair)
    )?;
    let again = blocks.take(&web).ok_or("no pair")?;
    writeln!(outcomes, "web's next, in its oldest block: {again:?}")?;
    let emptied = blocks.free(&web, last.block, last.pair);
    writeln!(outcomes, "freed, the last of its block: {emptied:?}")?;
    if let Some(block) = emptied {
        blocks.release(block);
    }
    writeln!(outcomes, "web's blocks: {:?}", blocks.of(&web))?;
    let later = blocks.take(&ci);
    let newcomer = blocks.take(&"batch".parse()?).ok_or("no pair")?;
    writeln!(
        outcomes,
        "ci's next: {later:?}; a new namespace's: {newcomer:?}"
    )?;
    assert_snapshot!(outcomes, @"
    web's first: Taken { block: BlockNumber(1), pair: PairNumber(0), new_block: true }, pod 10.250.1.1
    web's 129th: Taken { block: BlockNumber(2), pair: PairNumber(0), new_block: true }, pod 10.250.2.1
    ci's first: Taken { block: BlockNumber(3), pair: PairNumber(0), new_block: true }
    freed, not the last of its block: None
    web's next, in its oldest block: Taken { block: BlockNumber(1), pair: PairNumber(0), new_block: false }
    freed, the last of its block: Some(BlockNumber(2))
    web's blocks: [BlockNumber(1)]
    ci's next: Some(Taken { block: BlockNumber(3), pair: PairNumber(1), new_block: false }); a new namespace's: Taken { block: BlockNumber(4), pair: PairNumber(0), new_block: true }
    ");
    Ok(())
}

/// A pair just freed is given again only after the pairs after it, so a
/// late packet to it finds no new pod.
#[test]
fn gives_a_freed_pair_after_the_pairs_after_it() -> Result<(), Box<dyn Error>> {
    let web = "web".parse()?;
    let mut blocks = Blocks::default();
    let first = blocks.take(&web).ok_or("no pair")?;
    blocks.take(&web).ok_or("no pair")?;
    blocks.free(&web, first.block, first.pair);
    assert_snapshot!(format!("{:?}", blocks.take(&web).map(|taken| taken.pair)), @"Some(PairNumber(2))");
    Ok(())
}

/// A block that emptied gives no pair while the caller gives it up, and is
/// no longer among the blocks whose entries the next load holds, so a pod
/// started meanwhile takes a new block, whose entries the next load holds.
#[test]
fn gives_no_pair_from_a_block_while_it_is_given_up() -> Result<(), Box<dyn Error>> {
    let web = "web".parse()?;
    let mut blocks = Blocks::default();
    let only = blocks.take(&web).ok_or("no pair")?;
    let emptied = blocks.free(&web, only.block, only.pair);
    assert_snapshot!(
        format!(
            "emptied {emptied:?}, web's blocks {:?}, a pod before the release: {:?}",
            blocks.of(&web),
            blocks.take(&web)
        ),
        @"emptied Some(BlockNumber(1)), web's blocks [], a pod before the release: Some(Taken { block: BlockNumber(2), pair: PairNumber(0), new_block: true })"
    );
    Ok(())
}

/// A pair is freed only by the namespace that holds it.
#[test]
fn frees_a_pair_only_for_its_namespace() -> Result<(), Box<dyn Error>> {
    let web = "web".parse()?;
    let ci = "ci".parse()?;
    let mut blocks = Blocks::default();
    let held = blocks.take(&web).ok_or("no pair")?;
    assert_snapshot!(
        format!(
            "freed as ci's: {:?}, web's blocks {:?}",
            blocks.free(&ci, held.block, held.pair),
            blocks.of(&web)
        ),
        @"freed as ci's: None, web's blocks [BlockNumber(1)]"
    );
    Ok(())
}

/// Where every block is held and full, a pair freed goes only to its
/// block's namespace, and then no pod gets one.
#[test]
fn gives_a_freed_pair_only_to_its_namespace_where_every_block_is_full() -> Result<(), Box<dyn Error>>
{
    let web = "web".parse()?;
    let ci: Namespace = "ci".parse()?;
    let mut blocks = Blocks {
        blocks: (1..=255)
            .filter_map(BlockNumber::new)
            .map(|number| {
                let block = Block {
                    namespace: ci.clone(),
                    last_pair: PairNumber::new(127),
                    held: (0..=127).filter_map(PairNumber::new).collect(),
                    taken: u64::from(number.get()),
                    releasing: false,
                };
                (number, block)
            })
            .collect(),
        last_block: BlockNumber::new(255),
        blocks_taken: 256,
    };
    let seventh = BlockNumber::new(7).ok_or("no block")?;
    blocks.free(&ci, seventh, PairNumber::new(5).ok_or("no pair")?);
    assert_snapshot!(
        format!(
            "web's {:?}; ci's {:?}, then {:?}",
            blocks.take(&web),
            blocks.take(&ci),
            blocks.take(&ci)
        ),
        @"web's None; ci's Some(Taken { block: BlockNumber(7), pair: PairNumber(5), new_block: false }), then None"
    );
    Ok(())
}

/// A namespace that wrapped from block 255 to block 1 fills block 255
/// first, being the older.
#[test]
fn fills_the_older_block_after_a_wrap() -> Result<(), Box<dyn Error>> {
    let web = "web".parse()?;
    let mut blocks = Blocks {
        last_block: BlockNumber::new(254),
        ..Blocks::default()
    };
    let mut in_last = None;
    for _ in 0..129 {
        let taken = blocks.take(&web).ok_or("no pair")?;
        in_last.get_or_insert(taken);
    }
    let in_last = in_last.ok_or("no pair")?;
    blocks.free(&web, in_last.block, in_last.pair);
    assert_snapshot!(format!("{:?}", blocks.take(&web)), @"Some(Taken { block: BlockNumber(255), pair: PairNumber(0), new_block: false })");
    Ok(())
}

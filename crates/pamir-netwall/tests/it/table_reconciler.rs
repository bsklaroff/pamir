use std::{
    collections::VecDeque,
    error::Error,
    fmt::{Debug, Write},
    time::Duration,
};

use crate::recorded;
use insta::assert_snapshot;
use pamir_netlink_messages::{
    kernel::{NFPROTO_INET, NFPROTO_IPV4},
    messages,
    nftables::{Event, Generation, read_event},
};

use pamir_netwall::{
    OwnLoad, Side, TableAction, TableReconciler, TableReport, Transaction, Transactions,
};

/// pamird's own `nft`, as the events number it.
const OWN: u32 = 7;

/// Another program's `nft`.
const OTHER: u32 = 42;

/// A transaction that made `generation`, naming the reconciled table or not,
/// committed by `process`.
fn transaction(generation: u32, names_table: bool, process: u32) -> Transaction {
    Transaction {
        generation,
        names_table,
        process: Some((process, "nft".to_owned())),
    }
}

/// A load of pamird's own, by `nft` numbered [`OWN`].
fn load(before: u32, after: u32, committed: u32) -> OwnLoad {
    OwnLoad {
        before,
        after,
        committed,
        own: vec![OWN],
    }
}

/// The time `seconds` after the reconciler's clock began.
fn at(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

/// A reconciler whose table is its own at generation 9.
fn settled() -> TableReconciler {
    let mut reconciler = TableReconciler::new();
    reconciler.loading(7);
    reconciler.loaded(load(7, 9, 2), at(0));
    reconciler
}

/// The actions, the generation the table is known to be pamird's at, and
/// the reports, in a line.
fn noted(actions: impl Debug, reconciler: &mut TableReconciler) -> String {
    format!(
        "{actions:?}, ok {:?}, {:?}",
        reconciler.ok(),
        reconciler.take_reports()
    )
}

/// pamird's own loads are known by the generation, whether their events
/// arrive while they run or after, and whatever another table does
/// meanwhile: two loads back to back, each with Docker's transaction in its
/// span, wait for their events, settle in order as those arrive, and load
/// nothing. A load of one transaction, with nothing to
/// delete, settles by its events. A run that commits nothing changes
/// nothing, even where `nft` exited as if both its transactions committed.
/// The first run, where it commits nothing, leaves the table unproven and
/// loads again, since no event of its own will come.
#[test]
fn knows_its_own_loads() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    let mut reconciler = settled();
    reconciler.loading(9);
    reconciler.transaction(transaction(10, true, OWN), at(1));
    let action = reconciler.transaction(transaction(11, true, OWN), at(1));
    writeln!(
        outcomes,
        "its events while it loads: {}",
        noted(action, &mut reconciler)
    )?;
    let action = reconciler.loaded(load(9, 11, 2), at(1));
    writeln!(outcomes, "the load: {}", noted(action, &mut reconciler))?;

    let mut acted = Vec::new();
    for generation in 12..312 {
        let action = reconciler.transaction(transaction(generation, false, OTHER), at(2));
        if action != TableAction::Nothing {
            acted.push(action);
        }
    }
    writeln!(
        outcomes,
        "300 transactions on another table, each action but nothing: {}",
        noted(acted, &mut reconciler)
    )?;

    reconciler.loading(311);
    let first = reconciler.loaded(load(311, 314, 2), at(3));
    reconciler.loading(314);
    let second = reconciler.loaded(load(314, 317, 2), at(3));
    writeln!(
        outcomes,
        "two loads back to back, before their events: {first:?}, {second:?}, ok {:?}",
        reconciler.ok()
    )?;
    for (generation, names_table, process) in [
        (312, true, OWN),
        (313, false, OTHER),
        (314, true, OWN),
        (315, true, OWN),
        (316, false, OTHER),
        (317, true, OWN),
    ] {
        let action = reconciler.transaction(transaction(generation, names_table, process), at(3));
        writeln!(
            outcomes,
            "  their event {generation}: {}",
            noted(action, &mut reconciler)
        )?;
    }

    reconciler.loading(317);
    let one = reconciler.loaded(load(317, 319, 1), at(4));
    let other = reconciler.transaction(transaction(318, false, OTHER), at(4));
    let own = reconciler.transaction(transaction(319, true, OWN), at(4));
    writeln!(
        outcomes,
        "a load of one transaction beside another table's: {one:?}, {other:?}, then {}",
        noted(own, &mut reconciler)
    )?;

    reconciler.loading(319);
    let action = reconciler.loaded(load(319, 319, 2), at(4));
    let next = reconciler.transaction(transaction(320, false, OTHER), at(4));
    writeln!(
        outcomes,
        "a run that committed nothing: {action:?}, then {}",
        noted(next, &mut reconciler)
    )?;
    let mut fresh = TableReconciler::new();
    fresh.loading(7);
    let action = fresh.loaded(load(7, 7, 2), at(0));
    writeln!(
        outcomes,
        "a first run that committed nothing: {}",
        noted(action, &mut fresh)
    )?;
    assert_snapshot!(outcomes, @"
    its events while it loads: Nothing, ok Some(9), []
    the load: Nothing, ok Some(11), []
    300 transactions on another table, each action but nothing: [], ok Some(11), []
    two loads back to back, before their events: Nothing, Nothing, ok Some(11)
      their event 312: Nothing, ok Some(11), []
      their event 313: Nothing, ok Some(11), []
      their event 314: Nothing, ok Some(314), []
      their event 315: Nothing, ok Some(314), []
      their event 316: Nothing, ok Some(314), []
      their event 317: Nothing, ok Some(317), []
    a load of one transaction beside another table's: Nothing, Nothing, then Nothing, ok Some(319), []
    a run that committed nothing: Nothing, then Nothing, ok Some(319), []
    a first run that committed nothing: Load, ok None, []
    ");
    Ok(())
}

/// Another program's change with no load running loads the table again at
/// once, and is reported. A late event at or below `ok` loads nothing.
#[test]
fn reloads_at_once_after_another_programs_change() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    let changed = reconciler.transaction(transaction(10, true, OTHER), at(1));
    let late = reconciler.transaction(transaction(8, true, OWN), at(1));
    assert_snapshot!(noted([changed, late], &mut reconciler), @r#"[Load, Nothing], ok Some(9), [Changed { processes: [(42, "nft")] }]"#);
    Ok(())
}

/// Another program's change before a load that `nft` refused loads the
/// table again once the load's outcome is known.
#[test]
fn reloads_after_a_change_before_a_refused_load() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(10);
    let changed = reconciler.transaction(transaction(10, true, OTHER), at(1));
    let refused = reconciler.loaded(load(10, 10, 0), at(1));
    assert_snapshot!(noted([changed, refused], &mut reconciler), @r#"[Nothing, Load], ok Some(9), [Changed { processes: [(42, "nft")] }]"#);
    Ok(())
}

/// Another program's change inside the span of a load that `nft` refused
/// loads the table again, also where the reconciler did not ask for the
/// load, as for a pod's start.
#[test]
fn reloads_after_a_change_inside_an_unasked_refused_load() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    let changed = reconciler.transaction(transaction(10, true, OTHER), at(1));
    let refused = reconciler.loaded(load(9, 10, 0), at(1));
    assert_snapshot!(noted([changed, refused], &mut reconciler), @r#"[Nothing, Load], ok Some(9), [Changed { processes: [(42, "nft")] }]"#);
    Ok(())
}

/// A proven load's own transactions are not reported as another program's
/// where the events number pamird's `nft` otherwise, as where pamird runs in
/// a process namespace of its own, for a proof by the generation and for a
/// proof by the count.
#[test]
fn reports_no_change_for_a_proven_loads_own_transactions() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    reconciler.transaction(transaction(10, true, 9005), at(1));
    reconciler.transaction(transaction(11, true, 9006), at(1));
    let alone = reconciler.loaded(load(9, 11, 2), at(1));
    reconciler.loading(11);
    reconciler.transaction(transaction(12, true, 9007), at(1));
    reconciler.transaction(transaction(13, false, OTHER), at(1));
    reconciler.transaction(transaction(14, true, 9008), at(1));
    let counted = reconciler.loaded(load(11, 14, 2), at(1));
    assert_snapshot!(noted([alone, counted], &mut reconciler), @"[Nothing, Nothing], ok Some(14), []");
    Ok(())
}

/// Another program's change made before a load's first reading is covered
/// by the load, which replaces the table whole, and loads nothing more,
/// though Docker's transaction on another table falls inside the load. It
/// is reported as another program's change.
#[test]
fn covers_a_change_made_before_a_load() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(10);
    let actions = [
        reconciler.transaction(transaction(10, true, OTHER), at(1)),
        reconciler.transaction(transaction(11, true, OWN), at(1)),
        reconciler.transaction(transaction(12, false, OTHER), at(1)),
        reconciler.transaction(transaction(13, true, OWN), at(1)),
        reconciler.loaded(load(10, 13, 2), at(1)),
    ];
    assert_snapshot!(noted(actions, &mut reconciler), @r#"[Nothing, Nothing, Nothing, Nothing, Nothing], ok Some(13), [Changed { processes: [(42, "nft")] }]"#);
    Ok(())
}

/// Another program's change made before a load, whose event arrives only
/// after the load has settled, is late: it loads nothing, and is not
/// reported.
#[test]
fn covers_a_change_whose_event_arrives_after_the_load() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(10);
    let actions = [
        reconciler.loaded(load(10, 12, 2), at(1)),
        reconciler.transaction(transaction(10, true, OTHER), at(1)),
    ];
    assert_snapshot!(noted(actions, &mut reconciler), @"[Nothing, Nothing], ok Some(12), []");
    Ok(())
}

/// Another program's change just after a load's second reading loads the
/// table again, though the load itself settles.
#[test]
fn reloads_after_a_change_just_after_a_load() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    reconciler.transaction(transaction(10, true, OWN), at(1));
    reconciler.transaction(transaction(11, true, OWN), at(1));
    reconciler.transaction(transaction(12, true, OTHER), at(1));
    let action = reconciler.loaded(load(9, 11, 2), at(1));
    assert_snapshot!(noted(action, &mut reconciler), @r#"Load, ok Some(11), [Changed { processes: [(42, "nft")] }]"#);
    Ok(())
}

/// Another program's change between a load's commit and `nft`'s exit
/// loads the table again, and the load does not settle.
#[test]
fn reloads_after_a_change_between_commit_and_exit() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    reconciler.transaction(transaction(10, true, OWN), at(1));
    reconciler.transaction(transaction(11, true, OTHER), at(1));
    reconciler.transaction(transaction(12, true, OWN), at(1));
    let action = reconciler.loaded(load(9, 12, 2), at(1));
    assert_snapshot!(noted(action, &mut reconciler), @r#"Load, ok Some(9), [Changed { processes: [(42, "nft")] }]"#);
    Ok(())
}

/// Fewer transactions naming the table than the load committed, none here,
/// load it again, since the events cannot account for the load, and its
/// commits left the table unknown. Nothing is reported, since no event named
/// another program's change.
#[test]
fn reloads_where_fewer_transactions_named_the_table_than_committed() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    reconciler.transaction(transaction(10, false, OTHER), at(1));
    reconciler.transaction(transaction(11, false, OTHER), at(1));
    reconciler.transaction(transaction(12, false, OTHER), at(1));
    let action = reconciler.loaded(load(9, 12, 2), at(1));
    assert_snapshot!(noted(action, &mut reconciler), @"Load, ok Some(9), []");
    Ok(())
}

/// Another program's change, held while a second load was refused, loads
/// the table again once its event arrives.
#[test]
fn reloads_after_a_change_held_while_a_second_load_was_refused() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    reconciler.loaded(load(9, 12, 2), at(1));
    reconciler.loading(12);
    let refused = reconciler.loaded(load(12, 12, 0), at(1));
    let events = [
        reconciler.transaction(transaction(10, true, OWN), at(1)),
        reconciler.transaction(transaction(11, true, OWN), at(1)),
        reconciler.transaction(transaction(12, true, OTHER), at(1)),
    ];
    assert_snapshot!(noted((refused, events), &mut reconciler), @r#"(Nothing, [Nothing, Nothing, Load]), ok Some(9), [Changed { processes: [(42, "nft")] }]"#);
    Ok(())
}

/// A reload refused after another program's change is followed by another,
/// since the change may have deleted the table, and the netwall would then
/// let everything through.
#[test]
fn reloads_again_after_a_refused_reload() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    let changed = reconciler.transaction(transaction(10, true, OTHER), at(40));
    reconciler.loading(10);
    let refused = reconciler.loaded(load(10, 10, 0), at(40));
    reconciler.loading(10);
    let committed = reconciler.loaded(load(10, 12, 2), at(41));
    assert_snapshot!(noted([changed, refused, committed], &mut reconciler), @r#"[Load, LoadAt(41s), Nothing], ok Some(12), [Changed { processes: [(42, "nft")] }]"#);
    Ok(())
}

/// A reload refused after a load that ran beside another program's change
/// is followed by another too: the load that the count of its transactions
/// gave away covers nothing.
#[test]
fn reloads_again_after_a_refused_reload_that_followed_a_mismatch() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    reconciler.transaction(transaction(10, true, OWN), at(1));
    reconciler.transaction(transaction(11, true, OTHER), at(1));
    reconciler.transaction(transaction(12, true, OWN), at(1));
    let mismatched = reconciler.loaded(load(9, 12, 2), at(1));
    reconciler.loading(12);
    let refused = reconciler.loaded(load(12, 12, 0), at(1));
    assert_snapshot!(noted([mismatched, refused], &mut reconciler), @r#"[Load, LoadAt(2s)], ok Some(9), [Changed { processes: [(42, "nft")] }]"#);
    Ok(())
}

/// A run killed at its deadline may have committed, and its events tell
/// what it did: the first loads the table again, and the second loads
/// nothing more. An event that arrived before the kill tells the same.
#[test]
fn reloads_once_after_a_kill() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    let mut reconciler = settled();
    reconciler.loading(9);
    let actions = [
        reconciler.killed(vec![OWN], at(20)),
        reconciler.transaction(transaction(10, true, OWN), at(20)),
        reconciler.transaction(transaction(11, true, OWN), at(20)),
    ];
    writeln!(
        outcomes,
        "its events after the kill: {}",
        noted(actions, &mut reconciler)
    )?;
    let mut before = settled();
    before.loading(9);
    let actions = [
        before.transaction(transaction(10, true, OWN), at(20)),
        before.killed(vec![OWN], at(20)),
    ];
    writeln!(
        outcomes,
        "its event before the kill: {}",
        noted(actions, &mut before)
    )?;
    assert_snapshot!(outcomes, @"
    its events after the kill: [Nothing, Load, Nothing], ok Some(9), []
    its event before the kill: [Nothing, Load], ok Some(9), []
    ");
    Ok(())
}

/// After a loss, an unmoved generation changes nothing, and a moved one
/// loads again once. An event read after a loss that comes from before it
/// is ignored.
#[test]
fn reloads_after_a_loss_where_the_generation_moved() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    let mut reconciler = settled();
    let lost = reconciler.lost();
    let unmoved = reconciler.generation(9, at(40));
    writeln!(
        outcomes,
        "a loss, the generation unmoved: {}",
        noted([lost, unmoved], &mut reconciler)
    )?;
    let lost = reconciler.lost();
    let moved = reconciler.generation(20, at(60));
    writeln!(
        outcomes,
        "another loss, the generation moved: {}",
        noted([lost, moved], &mut reconciler)
    )?;
    let action = reconciler.transaction(transaction(18, true, OTHER), at(61));
    writeln!(
        outcomes,
        "an event from before the loss: {}",
        noted(action, &mut reconciler)
    )?;
    assert_snapshot!(outcomes, @"
    a loss, the generation unmoved: [ReadGeneration, Nothing], ok Some(9), []
    another loss, the generation moved: [ReadGeneration, Load], ok Some(9), []
    an event from before the loss: Nothing, ok Some(9), []
    ");
    Ok(())
}

/// A loss during a load whose generation rose by exactly its own
/// transactions loads nothing more: the generation proves that only they
/// ran, as when the load's own events overflow the listener.
#[test]
fn settles_a_load_that_ran_alone_during_a_loss() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    let lost = reconciler.lost();
    let read = reconciler.generation(11, at(20));
    let ended = reconciler.loaded(load(9, 11, 2), at(20));
    assert_snapshot!(noted([lost, read, ended], &mut reconciler), @"[ReadGeneration, Nothing, Nothing], ok Some(11), []");
    Ok(())
}

/// Another program's change after a load's second reading, which only the
/// generation read after a loss tells of, loads the table again, though the
/// load ran alone. Its event, read after the loss, is ignored.
#[test]
fn reloads_after_a_change_told_only_by_the_generation_after_a_loss() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    let actions = [
        reconciler.lost(),
        reconciler.generation(12, at(20)),
        reconciler.transaction(transaction(12, true, OTHER), at(20)),
        reconciler.loaded(load(9, 11, 2), at(20)),
    ];
    assert_snapshot!(noted(actions, &mut reconciler), @"[ReadGeneration, Nothing, Nothing, Load], ok Some(11), []");
    Ok(())
}

/// A refused load during a loss, with the generation unmoved, changes
/// nothing, as the same refusal does without the loss.
#[test]
fn changes_nothing_where_a_load_refused_during_a_loss() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    let actions = [
        reconciler.lost(),
        reconciler.generation(9, at(20)),
        reconciler.loaded(load(9, 9, 0), at(20)),
    ];
    assert_snapshot!(noted(actions, &mut reconciler), @"[ReadGeneration, Nothing, Nothing], ok Some(9), []");
    Ok(())
}

/// A loss while a load runs, with the generation moved past the load's own
/// transactions, leaves the load's outcome unknown: its end loads the table
/// again, once, its own late events load nothing more, and no report blames
/// another program. A loss that hid another program's change inside a
/// load's span keeps the load from being proven, though as many of its
/// events named the table as it committed. A first generation followed by
/// an older one widens below it.
#[test]
fn reloads_once_after_a_loss_while_a_load_runs() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    let mut reconciler = settled();
    reconciler.loading(9);
    let lost = reconciler.lost();
    let read = reconciler.generation(11, at(100));
    let ended = reconciler.loaded(load(9, 13, 2), at(100));
    writeln!(
        outcomes,
        "a loss, then the load's end: {}",
        noted([lost, read, ended], &mut reconciler)
    )?;
    let late = [
        reconciler.transaction(transaction(12, true, OWN), at(100)),
        reconciler.transaction(transaction(13, false, OTHER), at(100)),
    ];
    writeln!(
        outcomes,
        "its own late events: {}",
        noted(late, &mut reconciler)
    )?;
    reconciler.loading(13);
    reconciler.transaction(transaction(14, true, OWN), at(100));
    reconciler.transaction(transaction(15, true, OWN), at(100));
    let action = reconciler.loaded(load(13, 15, 2), at(100));
    writeln!(outcomes, "the reload: {}", noted(action, &mut reconciler))?;
    let mut hidden = settled();
    hidden.loading(9);
    let actions = [
        hidden.lost(),
        hidden.generation(10, at(100)),
        hidden.transaction(transaction(11, true, OWN), at(100)),
        hidden.transaction(transaction(12, true, OWN), at(100)),
        hidden.loaded(load(9, 12, 2), at(100)),
    ];
    writeln!(
        outcomes,
        "a change hidden by a loss inside the load: {}",
        noted(actions, &mut hidden)
    )?;
    let mut first = TableReconciler::new();
    let actions = [
        first.transaction(transaction(5, false, OTHER), at(100)),
        first.transaction(transaction(3, true, OTHER), at(100)),
    ];
    writeln!(
        outcomes,
        "a small first generation, then an older one: {}",
        noted(actions, &mut first)
    )?;
    assert_snapshot!(outcomes, @"
    a loss, then the load's end: [ReadGeneration, Nothing, Load], ok Some(9), []
    its own late events: [Nothing, Nothing], ok Some(9), []
    the reload: Nothing, ok Some(15), []
    a change hidden by a loss inside the load: [ReadGeneration, Nothing, Nothing, Nothing, Load], ok Some(9), []
    a small first generation, then an older one: [Load, Nothing], ok None, []
    ");
    Ok(())
}

/// A loss during every load leaves each load's outcome unknown, and the
/// reloads wait longer each time, with no report of a fight.
#[test]
fn waits_longer_where_every_load_loses_its_events() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    reconciler.lost();
    reconciler.generation(12, at(30));
    let first = reconciler.loaded(load(9, 12, 2), at(30));
    reconciler.loading(12);
    reconciler.lost();
    reconciler.generation(15, at(30));
    let second = reconciler.loaded(load(12, 15, 2), at(30));
    reconciler.loading(15);
    reconciler.lost();
    reconciler.generation(18, at(31));
    let third = reconciler.loaded(load(15, 18, 2), at(31));
    assert_snapshot!(noted([first, second, third], &mut reconciler), @"[Load, LoadAt(31s), LoadAt(33s)], ok Some(9), []");
    Ok(())
}

/// A kill after a loss loads once, and the reload, read in full, settles.
#[test]
fn settles_the_reload_after_a_kill_during_a_loss() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    reconciler.lost();
    let read = reconciler.generation(10, at(50));
    let kill = reconciler.killed(vec![OWN], at(50));
    reconciler.loading(10);
    reconciler.transaction(transaction(11, true, OWN), at(50));
    reconciler.transaction(transaction(12, true, OWN), at(50));
    let reloaded = reconciler.loaded(load(10, 12, 2), at(50));
    assert_snapshot!(noted([read, kill, reloaded], &mut reconciler), @"[Nothing, Load, Nothing], ok Some(12), []");
    Ok(())
}

/// Another program's change held by an older load, still waiting for its
/// events, is reported when a newer load is proven by the generation and
/// drains the older one.
#[test]
fn reports_a_change_held_by_an_older_load_a_proof_drains() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    reconciler.loaded(load(9, 13, 2), at(1));
    let actions = [
        reconciler.transaction(transaction(10, true, OWN), at(1)),
        reconciler.transaction(
            Transaction {
                generation: 11,
                names_table: true,
                process: Some((OTHER, "firewalld".to_owned())),
            },
            at(1),
        ),
    ];
    reconciler.loading(13);
    let proven = reconciler.loaded(load(13, 15, 2), at(1));
    assert_snapshot!(noted((actions, proven), &mut reconciler), @r#"([Nothing, Nothing], Nothing), ok Some(15), [Changed { processes: [(42, "firewalld")] }]"#);
    Ok(())
}

/// An older load that settles after a kill does not cover what the killed
/// run committed: a reload refused after it is still followed by another.
#[test]
fn reloads_again_where_an_older_load_settles_after_a_kill() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    let older = reconciler.loaded(load(9, 12, 2), at(60));
    reconciler.loading(12);
    let kill = reconciler.killed(vec![OWN], at(60));
    let events = [
        reconciler.transaction(transaction(10, true, OWN), at(60)),
        reconciler.transaction(transaction(11, true, OWN), at(60)),
        reconciler.transaction(transaction(12, false, OTHER), at(60)),
        reconciler.transaction(transaction(13, true, OWN), at(60)),
    ];
    reconciler.loading(13);
    let refused = reconciler.loaded(load(13, 13, 0), at(60));
    assert_snapshot!(noted((older, kill, events, refused), &mut reconciler), @"(Nothing, Nothing, [Nothing, Nothing, Nothing, Load], LoadAt(61s)), ok Some(12), []");
    Ok(())
}

/// A killed run's own events, read while its reload runs, are reported as
/// no other program's change.
#[test]
fn reports_no_change_for_a_killed_runs_own_events() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    let kill = reconciler.killed(vec![OWN], at(70));
    reconciler.loading(11);
    let events = [
        reconciler.transaction(transaction(10, true, OWN), at(70)),
        reconciler.transaction(transaction(11, true, OWN), at(70)),
    ];
    let reloaded = reconciler.loaded(load(11, 13, 2), at(70));
    assert_snapshot!(noted((kill, events, reloaded), &mut reconciler), @"(Nothing, [Nothing, Nothing], Nothing), ok Some(13), []");
    Ok(())
}

/// A load of two `nft` runs, whose second run is killed, is reported as no
/// other program's change for either run's event: the kill names the
/// process of each run.
#[test]
fn reports_no_change_for_a_killed_loads_earlier_run() -> Result<(), Box<dyn Error>> {
    let mut reconciler = settled();
    reconciler.loading(9);
    let kill = reconciler.killed(vec![100, 101], at(80));
    let events = [
        reconciler.transaction(transaction(10, true, 100), at(80)),
        reconciler.transaction(transaction(11, true, 101), at(80)),
    ];
    assert_snapshot!(noted((kill, events), &mut reconciler), @"(Nothing, [Load, Nothing]), ok Some(9), []");
    Ok(())
}

/// The kernel's generation wraps at 32 bits, from `u32::MAX` to 1, and other
/// tables' transactions carry it round. Another program's change half the
/// range after pamird's last load still loads the table again, and is not
/// taken for an old one that the load covered. A load whose transactions
/// cross the wrap settles by its events, and a change after it loads again.
/// A load across the wrap during a loss settles by the generation read
/// after the loss, since the kernel's skip of 0 is no transaction.
#[test]
fn follows_the_generation_round_its_wrap() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    let mut reconciler = settled();
    reconciler.transaction(transaction(9 + (1 << 30), false, OTHER), at(1));
    reconciler.transaction(transaction(9 + (1 << 31), false, OTHER), at(1));
    let action = reconciler.transaction(transaction(9 + (1 << 31) + 5, true, OTHER), at(1));
    writeln!(
        outcomes,
        "a change half the range after the last load: {}",
        noted(action, &mut reconciler)
    )?;
    reconciler.loading(9 + (1 << 31) + 5);
    reconciler.transaction(transaction(9 + (1 << 31) + 6, true, OWN), at(1));
    reconciler.transaction(transaction(9 + (1 << 31) + 7, true, OWN), at(1));
    let action = reconciler.loaded(load(9 + (1 << 31) + 5, 9 + (1 << 31) + 7, 2), at(1));
    writeln!(outcomes, "its reload: {}", noted(action, &mut reconciler))?;

    reconciler.transaction(transaction(3 << 30, false, OTHER), at(20));
    reconciler.transaction(transaction(u32::MAX - 1, false, OTHER), at(20));
    reconciler.loading(u32::MAX - 1);
    reconciler.transaction(transaction(u32::MAX, true, OWN), at(20));
    reconciler.transaction(transaction(1, true, OWN), at(20));
    let action = reconciler.loaded(load(u32::MAX - 1, 1, 2), at(20));
    writeln!(
        outcomes,
        "a load across the wrap: {}",
        noted(action, &mut reconciler)
    )?;
    let action = reconciler.transaction(transaction(5, true, OTHER), at(40));
    writeln!(
        outcomes,
        "a change after it: {}",
        noted(action, &mut reconciler)
    )?;

    let mut lossy = TableReconciler::new();
    lossy.loading(u32::MAX - 3);
    lossy.loaded(load(u32::MAX - 3, u32::MAX - 1, 2), at(60));
    lossy.loading(u32::MAX - 1);
    let actions = [
        lossy.lost(),
        lossy.generation(1, at(60)),
        lossy.loaded(load(u32::MAX - 1, 1, 2), at(60)),
    ];
    writeln!(
        outcomes,
        "a load across the wrap during a loss: {}",
        noted(actions, &mut lossy)
    )?;
    assert_snapshot!(outcomes, @r#"
    a change half the range after the last load: Load, ok Some(9), [Changed { processes: [(42, "nft")] }]
    its reload: Nothing, ok Some(2147483664), []
    a load across the wrap: Nothing, ok Some(1), []
    a change after it: Load, ok Some(1), [Changed { processes: [(42, "nft")] }]
    a load across the wrap during a loss: [ReadGeneration, Nothing, Nothing], ok Some(1), []
    "#);
    Ok(())
}

/// A table changed as often as it is loaded is loaded more slowly. Each
/// round, another program changes the table, and pamird's reload of one
/// transaction commits. A reload within ten seconds of the last waits one
/// second, then twice as long each time up to a minute, and is reported as
/// fought over. Another change while a reload waits, even at the reload's
/// time before the loop starts it, neither moves it nor reports again,
/// though each change is a new process of the same program, as each run of
/// `nft` is. At ten quiet seconds a reload is at once again.
#[test]
fn waits_where_the_table_is_fought_over() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    let mut reconciler = settled();
    let changed = reconciler.transaction(transaction(10, true, 1010), at(1));
    reconciler.loading(10);
    reconciler.loaded(load(10, 11, 1), at(1));
    writeln!(outcomes, "1s: {changed:?}")?;

    let changed = reconciler.transaction(transaction(12, true, 1012), at(1));
    let meanwhile = reconciler.transaction(transaction(13, true, 1013), at(2));
    reconciler.loading(13);
    reconciler.loaded(load(13, 14, 1), at(2));
    writeln!(outcomes, "1s: {changed:?}, then at 2s: {meanwhile:?}")?;

    let changed = reconciler.transaction(transaction(15, true, 1015), at(2));
    let meanwhile = reconciler.transaction(transaction(16, true, 1016), at(4));
    reconciler.loading(16);
    reconciler.loaded(load(16, 17, 1), at(4));
    writeln!(outcomes, "2s: {changed:?}, then at 4s: {meanwhile:?}")?;

    let changed = reconciler.transaction(transaction(18, true, 1018), at(4));
    let meanwhile = reconciler.transaction(transaction(19, true, 1019), at(8));
    reconciler.loading(19);
    reconciler.loaded(load(19, 20, 1), at(8));
    writeln!(outcomes, "4s: {changed:?}, then at 8s: {meanwhile:?}")?;

    let changed = reconciler.transaction(transaction(21, true, 1021), at(8));
    let meanwhile = reconciler.transaction(transaction(22, true, 1022), at(16));
    reconciler.loading(22);
    reconciler.loaded(load(22, 23, 1), at(16));
    writeln!(outcomes, "8s: {changed:?}, then at 16s: {meanwhile:?}")?;

    let changed = reconciler.transaction(transaction(24, true, 1024), at(16));
    let meanwhile = reconciler.transaction(transaction(25, true, 1025), at(32));
    reconciler.loading(25);
    reconciler.loaded(load(25, 26, 1), at(32));
    writeln!(outcomes, "16s: {changed:?}, then at 32s: {meanwhile:?}")?;

    let changed = reconciler.transaction(transaction(27, true, 1027), at(32));
    let meanwhile = reconciler.transaction(transaction(28, true, 1028), at(64));
    reconciler.loading(28);
    reconciler.loaded(load(28, 29, 1), at(64));
    writeln!(outcomes, "32s: {changed:?}, then at 64s: {meanwhile:?}")?;

    let changed = reconciler.transaction(transaction(30, true, 1030), at(64));
    let meanwhile = reconciler.transaction(transaction(31, true, 1031), at(124));
    reconciler.loading(31);
    reconciler.loaded(load(31, 32, 1), at(124));
    writeln!(outcomes, "64s: {changed:?}, then at 124s: {meanwhile:?}")?;

    let changed = reconciler.transaction(transaction(33, true, 1033), at(124));
    let meanwhile = reconciler.transaction(transaction(34, true, 1034), at(184));
    reconciler.loading(34);
    reconciler.loaded(load(34, 35, 1), at(184));
    writeln!(outcomes, "124s: {changed:?}, then at 184s: {meanwhile:?}")?;

    let reports = reconciler.take_reports();
    let fought = reports
        .iter()
        .filter(|report| match report {
            TableReport::FoughtOver { .. } => true,
            TableReport::Changed { .. } => false,
        })
        .count();
    writeln!(
        outcomes,
        "fought over, reported {fought} times; the last {:?}; changed, reported {} times",
        reports.last(),
        reports.len() - fought
    )?;
    let quiet = reconciler.transaction(transaction(36, true, 1036), at(194));
    writeln!(outcomes, "after ten quiet seconds: {quiet:?}")?;
    assert_snapshot!(outcomes, @r#"
    1s: Load
    1s: LoadAt(2s), then at 2s: Nothing
    2s: LoadAt(4s), then at 4s: Nothing
    4s: LoadAt(8s), then at 8s: Nothing
    8s: LoadAt(16s), then at 16s: Nothing
    16s: LoadAt(32s), then at 32s: Nothing
    32s: LoadAt(64s), then at 64s: Nothing
    64s: LoadAt(124s), then at 124s: Nothing
    124s: LoadAt(184s), then at 184s: Nothing
    fought over, reported 8 times; the last Some(FoughtOver { wait: 60s, processes: [(1033, "nft")] }); changed, reported 9 times
    after ten quiet seconds: Load
    "#);
    Ok(())
}

/// Numbers that look random, the same at each run of the test.
struct Random(u64);

impl Random {
    /// A number below `bound`.
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % bound
    }

    /// True `percent` times in a hundred.
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// How far a load of pamird's own has gone.
#[derive(Clone, Copy, Debug)]
enum Stage {
    /// Its first transaction, which makes the new table, is to commit.
    Make,
    /// Its second transaction, which deletes the old table, is to commit.
    Delete,
    /// `nft` is to exit, and the generation is to be read.
    Exit,
}

/// A load of pamird's own that runs.
#[derive(Clone, Copy, Debug)]
struct Running {
    before: u32,
    committed: u32,
    process: u32,
    stage: Stage,
}

/// How often each thing happened over the model's runs.
#[derive(Debug, Default)]
struct Counts {
    loads: u32,
    refusals: u32,
    kills: u32,
    losses: u32,
    changes: u32,
    quiet: u32,
    reports: u32,
}

/// The kernel, another program, and pamird's loop, around a reconciler.
struct Model {
    random: Random,
    reconciler: TableReconciler,
    now: Duration,
    /// The kernel's generation.
    generation: u32,
    /// Whether the table is as pamird's last committed load made it.
    own: bool,
    /// The transactions whose events have not been read.
    events: VecDeque<Transaction>,
    running: Option<Running>,
    /// When the reconciler asked the next load to start.
    reload: Option<Duration>,
    /// The process number of pamird's next `nft` run. Each run has its own.
    next_process: u32,
    counts: Counts,
}

/// The lowest process number of pamird's `nft` runs in the model. Another
/// program's are below it.
const FIRST_OWN: u32 = 1000;

impl Model {
    fn commit(&mut self, names_table: bool, process: Option<u32>) {
        // The kernel skips 0 when its generation wraps.
        self.generation = self.generation.checked_add(1).unwrap_or(1);
        self.events.push_back(Transaction {
            generation: self.generation,
            names_table,
            process: process.map(|process| (process, "nft".to_owned())),
        });
    }

    /// Carries out the reconciler's action, as pamird's loop does.
    fn answer(&mut self, action: TableAction) {
        let when = match action {
            TableAction::Nothing => return,
            TableAction::ReadGeneration => {
                let action = self.reconciler.generation(self.generation, self.now);
                return self.answer(action);
            }
            TableAction::Load => self.now,
            TableAction::LoadAt(when) => when,
        };
        self.reload = Some(self.reload.map_or(when, |reload| reload.min(when)));
    }

    /// Starts a load where none runs: the load asked for, once its time has
    /// come, or with `unasked`, a load pamird makes for another reason, such
    /// as a pod's start.
    fn start(&mut self, unasked: bool) {
        let due = self.reload.is_some_and(|reload| reload <= self.now);
        if self.running.is_none() && (due || unasked) {
            if due {
                self.reload = None;
            }
            self.reconciler.loading(self.generation);
            self.running = Some(Running {
                before: self.generation,
                committed: 0,
                process: self.next_process,
                stage: Stage::Make,
            });
            self.next_process += 1;
            self.counts.loads += 1;
        }
    }

    /// Moves the load that runs on by one step. With `trouble`, `nft` may
    /// be killed, may refuse its first transaction, may find no old table to
    /// delete, or may fail to delete it.
    fn step(&mut self, trouble: bool) {
        let Some(mut running) = self.running else {
            return;
        };
        if trouble && self.random.chance(5) {
            self.running = None;
            self.counts.kills += 1;
            let action = self.reconciler.killed(vec![running.process], self.now);
            return self.answer(action);
        }
        match running.stage {
            Stage::Make => {
                if trouble && self.random.chance(10) {
                    self.counts.refusals += 1;
                    running.stage = Stage::Exit;
                } else {
                    self.commit(true, Some(running.process));
                    self.own = true;
                    running.committed = 1;
                    running.stage = if trouble && self.random.chance(10) {
                        Stage::Exit
                    } else {
                        Stage::Delete
                    };
                }
            }
            Stage::Delete => {
                if !(trouble && self.random.chance(10)) {
                    self.commit(true, Some(running.process));
                    running.committed = 2;
                }
                running.stage = Stage::Exit;
            }
            Stage::Exit => {
                self.running = None;
                let load = OwnLoad {
                    before: running.before,
                    after: self.generation,
                    committed: running.committed,
                    own: vec![running.process],
                };
                let action = self.reconciler.loaded(load, self.now);
                return self.answer(action);
            }
        }
        self.running = Some(running);
    }

    /// Hands the reconciler the oldest unread transaction.
    fn read(&mut self) {
        if let Some(transaction) = self.events.pop_front() {
            let action = self.reconciler.transaction(transaction, self.now);
            self.answer(action);
        }
    }

    /// Whether nothing is left to happen: no load runs or is asked for, and
    /// every event has been read.
    fn quiet(&self) -> bool {
        self.running.is_none() && self.reload.is_none() && self.events.is_empty()
    }

    /// Checks the reconciler's reports and, where nothing is left to happen,
    /// that the table is pamird's own.
    fn check(&mut self, run: u64, step: u32) -> Result<(), String> {
        for report in self.reconciler.take_reports() {
            self.counts.reports += 1;
            let processes = match &report {
                TableReport::Changed { processes } | TableReport::FoughtOver { processes, .. } => {
                    processes
                }
            };
            if processes.iter().any(|(process, _)| *process >= FIRST_OWN) {
                return Err(format!(
                    "run {run}, step {step}: {report:?} names pamird's own nft"
                ));
            }
        }
        if self.quiet() {
            self.counts.quiet += 1;
            if !self.own {
                return Err(format!(
                    "run {run}, step {step}: the reconciler rests on another program's table"
                ));
            }
        }
        Ok(())
    }
}

/// A model of the kernel, another program, and pamird's loop drives the
/// reconciler through random interleavings of loads, kills, refusals, losses,
/// and other programs' changes, with some loads that the reconciler did not
/// ask for, with the generation starting just before
/// its wrap. Whenever nothing is left to happen, the table must be
/// pamird's own. Once the other program, the losses, and `nft`'s troubles
/// stop, the reconciler must settle in at most one more load.
#[test]
fn never_rests_on_another_programs_table() -> Result<(), Box<dyn Error>> {
    let mut counts = Counts::default();
    for run in 0..300 {
        let mut random = Random(run);
        let generation = u32::MAX - u32::try_from(random.below(200))?;
        let mut model = Model {
            random,
            reconciler: TableReconciler::new(),
            now: Duration::ZERO,
            generation,
            own: false,
            events: VecDeque::new(),
            running: None,
            reload: Some(Duration::ZERO),
            next_process: FIRST_OWN,
            counts: Counts::default(),
        };
        model.start(false);
        for step in 0..400 {
            match model.random.below(100) {
                0..5 => {
                    let process = model.random.chance(80).then_some(OTHER);
                    model.commit(true, process);
                    model.own = false;
                    model.counts.changes += 1;
                }
                5..20 => model.commit(false, Some(OTHER)),
                20..50 => model.read(),
                50..53 => {
                    let kept = model
                        .events
                        .drain(..)
                        .filter(|_| model.random.chance(50))
                        .collect();
                    model.events = kept;
                    model.counts.losses += 1;
                    let action = model.reconciler.lost();
                    model.answer(action);
                }
                53..70 => model.now += Duration::from_millis(model.random.below(4000)),
                70..73 => model.start(true),
                _ => model.step(true),
            }
            model.start(false);
            model.check(run, step)?;
        }
        let loads = model.counts.loads;
        let mut step = 400;
        while !model.quiet() {
            if !model.events.is_empty() {
                model.read();
            } else if model.running.is_some() {
                model.step(false);
            } else if let Some(reload) = model.reload {
                model.now = model.now.max(reload);
            }
            model.start(false);
            model.check(run, step)?;
            step += 1;
        }
        if model.counts.loads > loads + 1 {
            return Err(format!(
                "run {run}: {} loads after the troubles stopped",
                model.counts.loads - loads
            )
            .into());
        }
        counts.loads += model.counts.loads;
        counts.refusals += model.counts.refusals;
        counts.kills += model.counts.kills;
        counts.losses += model.counts.losses;
        counts.changes += model.counts.changes;
        counts.quiet += model.counts.quiet;
        counts.reports += model.counts.reports;
    }
    assert_snapshot!(format!("{counts:?}"), @"Counts { loads: 5701, refusals: 541, kills: 721, losses: 3523, changes: 5868, quiet: 6675, reports: 4111 }");
    Ok(())
}

/// The kernel's recorded events gather into transactions: a table loaded,
/// another table loaded, and the whole ruleset flushed. A transaction names
/// the table when one of its messages named one of its two names in the
/// `inet` family, so the flush names `pamir-host-a`, and the other table's
/// transaction names nothing. A table of another family with one of the
/// names is not the reconciled table. A transaction cut short by a loss of
/// events names nothing it named before the loss.
#[test]
fn gathers_the_kernels_events_into_transactions() -> Result<(), Box<dyn Error>> {
    let mut transactions = Transactions::new([Side::A.host_name(), Side::B.host_name()]);
    let recording =
        include_str!("../../../pamir-netlink-messages/tests/it/recorded/nftables-events.hex");
    let mut gathered = String::new();
    for bytes in recorded(recording)? {
        for message in messages(&bytes) {
            if let Some(event) = read_event(&message?)?
                && let Some(transaction) = transactions.event(event)
            {
                writeln!(
                    gathered,
                    "generation {}: names the table {}",
                    transaction.generation, transaction.names_table
                )?;
            }
        }
    }
    transactions.event(Event::Object {
        family: NFPROTO_IPV4,
        table: "pamir-host-a".to_owned(),
    });
    if let Some(transaction) = transactions.event(Event::Generation(Generation {
        id: 5,
        process: None,
        name: None,
    })) {
        writeln!(
            gathered,
            "generation 5, of a table pamir-host-a in the ip family: names the table {}",
            transaction.names_table
        )?;
    }
    transactions.event(Event::Object {
        family: NFPROTO_INET,
        table: "pamir-host-a".to_owned(),
    });
    transactions.lost();
    if let Some(transaction) = transactions.event(Event::Generation(Generation {
        id: 7,
        process: None,
        name: None,
    })) {
        writeln!(
            gathered,
            "generation 7, after a loss cut its transaction short: names the table {}",
            transaction.names_table
        )?;
    }
    assert_snapshot!(gathered, @"
    generation 2: names the table true
    generation 3: names the table false
    generation 4: names the table true
    generation 5, of a table pamir-host-a in the ip family: names the table false
    generation 7, after a loss cut its transaction short: names the table false
    ");
    Ok(())
}

//! The reconciler of one of the two tables: a state machine with no socket and
//! no clock. It knows pamird's own loads by the ruleset's generation, so it
//! never lists the table and loses no race with another program. Each load
//! that waits to settle counts what its span's events tell, and one
//! generation holds the newest thing no load accounts for, so the state stays
//! small however long another program fights over the table.
//! `docs/reference/internals/netwall.md`, under "Reconciling the tables",
//! describes the proof and when a reload is owed.

use std::{mem, time::Duration};

use pamir_netlink_messages::{kernel::NFPROTO_INET, nftables::Event};

/// A reload within this long of the last waits first.
const QUIET: Duration = Duration::from_secs(10);

/// The first wait before a reload that follows another too soon. A pod's
/// restarts begin at one second too.
const FIRST_WAIT: Duration = Duration::from_secs(1);

/// The longest wait before a reload.
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// One committed transaction, as its events told it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transaction {
    /// The generation it made.
    pub generation: u32,
    /// Whether one of its messages named the reconciled table.
    pub names_table: bool,
    /// The committing process's number and name, for a report.
    pub process: Option<(u32, String)>,
}

/// Gathers events into transactions. Every message of a transaction names
/// its table and that table's family, and the message that ends it names
/// neither, and carries the generation.
#[derive(Clone, Debug)]
pub struct Transactions {
    names: [&'static str; 2],
    names_table: bool,
}

impl Transactions {
    /// Gathers transactions for the table whose two names are `names`.
    pub fn new(names: [&'static str; 2]) -> Transactions {
        Transactions {
            names,
            names_table: false,
        }
    }

    /// Takes one event, and returns the transaction it ends, if it ends one.
    pub fn event(&mut self, event: Event) -> Option<Transaction> {
        match event {
            Event::Object { family, table } => {
                self.names_table |= family == NFPROTO_INET && self.names.contains(&table.as_str());
                None
            }
            Event::Generation(generation) => {
                let names_table = self.names_table;
                self.names_table = false;
                Some(Transaction {
                    generation: generation.id,
                    names_table,
                    process: generation.process.zip(generation.name),
                })
            }
        }
    }

    /// Forgets a transaction cut short by a loss of events.
    pub fn lost(&mut self) {
        self.names_table = false;
    }
}

/// The loop's action for the table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableAction {
    /// Nothing.
    Nothing,
    /// Reads the ruleset's generation, and hands it to
    /// [`TableReconciler::generation`] at once, before the end of any load
    /// that runs.
    ReadGeneration,
    /// Loads the table now, or once the load that runs has ended. The loop
    /// keeps the request until it calls [`TableReconciler::loading`], since
    /// the reconciler asks for nothing more while a reload is asked for.
    Load,
    /// Loads the table at this time, measured as the reconciler's times are.
    LoadAt(Duration),
}

/// A reconciler's report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableReport {
    /// Another program changed the table.
    Changed {
        /// The processes the changes' events named, other than pamird's own
        /// `nft`. Empty where the events named none.
        processes: Vec<(u32, String)>,
    },
    /// Another program changes the table as often as pamird loads it, so
    /// reloads wait.
    FoughtOver {
        /// How long the next reload waits.
        wait: Duration,
        /// The processes of the changes since the last reload began.
        processes: Vec<(u32, String)>,
    },
}

/// A load of pamird's own, framed by two readings of the generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnLoad {
    /// The generation read before the load.
    pub before: u32,
    /// The generation read after it.
    pub after: u32,
    /// How many of the load's own transactions committed: two for the new table
    /// and the old one's deletion, one where there was nothing to delete, and
    /// none where `nft` refused the first. A load whose two readings are equal
    /// committed nothing, whatever this says. The deletion is a `delete
    /// table`, never a `destroy table`. A `delete` fails where another program
    /// removed the table. A `destroy` of a table that is gone commits nothing,
    /// so the count would still match, and the removal would pass for the
    /// load's own.
    pub committed: u32,
    /// The process numbers of the load's own `nft` runs, so a report names
    /// the other process. They decide nothing: where pamird runs in a
    /// process namespace of its own, the events number processes otherwise.
    pub own: Vec<u32>,
}

/// How many of pamird's latest `nft` runs a report leaves out, by process
/// number, beside those of the loads that wait to settle.
const OWN_KEPT: usize = 16;

/// One of pamird's loads that waits to settle, by its widened readings, with
/// what its span's events have told so far.
#[derive(Clone, Debug)]
struct Load {
    /// The generation read before the load.
    before: u64,
    /// The generation read after it, or none while it runs.
    after: Option<u64>,
    /// How many of its own transactions committed.
    committed: u64,
    /// The process numbers of its own `nft` runs.
    own: Vec<u32>,
    /// The transactions in its span that named the table, oldest first, with
    /// the process that committed each. They are held only while the load
    /// waits to settle, so there are no more of them than a load's run lets
    /// in.
    named: Vec<(u64, Option<(u32, String)>)>,
    /// Whether a loss left some of its span unknown.
    lost: bool,
}

impl Load {
    /// Whether `generation` lies in the load's span: after its first reading,
    /// and at or before its second, or at any later point while it runs.
    fn holds(&self, generation: u64) -> bool {
        generation > self.before && self.after.is_none_or(|after| generation <= after)
    }
}

/// The reconciler of one table.
#[derive(Clone, Debug, Default)]
pub struct TableReconciler {
    /// The newest generation widened so far. The next generation is widened
    /// beside it.
    newest: Option<u64>,
    /// The generation at which the table is proven pamird's own.
    ok: Option<u64>,
    /// The newest generation whose event has arrived, or that a reading
    /// after a loss covered. An event at or below it is late, and ignored.
    seen: Option<u64>,
    /// Where a loss began, until the generation read after it arrives.
    lost_from: Option<u64>,
    /// pamird's loads that wait to settle, in the order they ran.
    loads: Vec<Load>,
    /// The newest generation of something no load accounts for: a
    /// transaction that named the table outside every load's span, a span a
    /// loss left unknown, or the span of a load given up. A reload is owed
    /// while it lies past `ok` and past what the loads that wait may cover.
    uncovered: Option<u64>,
    /// The process numbers of pamird's latest `nft` runs, newest last.
    own: Vec<u32>,
    /// The programs that changed the table since the last reload began, each
    /// once by its name, with its first process. Each is reported once, and
    /// again for a fight.
    strangers: Vec<(u32, String)>,
    /// Whether a change whose events named no process was reported since
    /// the last reload began.
    unnamed: bool,
    /// Whether a reload was asked for that has not started.
    requested: bool,
    /// When the last reload started, or is to start.
    last_reload: Option<Duration>,
    /// How long the last reload waited.
    wait: Option<Duration>,
    /// The reports not yet taken.
    reports: Vec<TableReport>,
}

impl TableReconciler {
    /// A reconciler that knows no generation yet.
    pub fn new() -> TableReconciler {
        TableReconciler::default()
    }

    /// The generation at which the table was last known to be pamird's own.
    pub fn ok(&self) -> Option<u32> {
        self.ok.map(low)
    }

    /// `generation` widened to 64 bits: the widened generation nearest the
    /// newest one so far that stands for the same kernel generation. A wrap
    /// holds the [`CYCLE`] generations from 1 to `u32::MAX`. The reconciler
    /// hears of every transaction, so readings and events lie far nearer each
    /// other than half a wrap. The first starts one wrap in, so that a
    /// generation just before it widens to no less than zero.
    fn widen(&mut self, generation: u32) -> u64 {
        let place = place(generation);
        let widened = match self.newest {
            None => CYCLE + place,
            Some(newest) => {
                let step = (place + CYCLE - newest % CYCLE) % CYCLE;
                if step > CYCLE / 2 {
                    newest - (CYCLE - step)
                } else {
                    newest + step
                }
            }
        };
        if self.newest.is_none_or(|newest| widened > newest) {
            self.newest = Some(widened);
        }
        widened
    }

    /// Takes the reports made since this was last called.
    pub fn take_reports(&mut self) -> Vec<TableReport> {
        mem::take(&mut self.reports)
    }

    /// A load of pamird's own starts, after the generation was read as
    /// `before`. A reload that was asked for, or waits, is the one that
    /// starts. Every load that starts ends in [`TableReconciler::loaded`] or
    /// [`TableReconciler::killed`], a run that failed to start included,
    /// since a load that runs may yet cover everything, and the reconciler
    /// owes nothing while one does.
    pub fn loading(&mut self, before: u32) {
        let before = self.widen(before);
        self.loads.push(Load {
            before,
            after: None,
            committed: 0,
            own: Vec::new(),
            named: Vec::new(),
            lost: false,
        });
        self.requested = false;
        self.strangers.clear();
        self.unnamed = false;
    }

    /// The load that runs ended, at `now`. A load whose two readings are
    /// equal committed nothing, whatever `nft` said.
    pub fn loaded(&mut self, load: OwnLoad, now: Duration) -> TableAction {
        let before = self.widen(load.before);
        let after = self.widen(load.after);
        let committed = if after == before {
            0
        } else {
            u64::from(load.committed)
        };
        let index = match self.loads.iter().rposition(|load| load.after.is_none()) {
            Some(index) => index,
            None => {
                self.loads.push(Load {
                    before,
                    after: None,
                    committed: 0,
                    own: Vec::new(),
                    named: Vec::new(),
                    lost: false,
                });
                self.loads.len() - 1
            }
        };
        let running = &mut self.loads[index];
        running.before = before;
        running.after = Some(after);
        running.committed = committed;
        running.own = load.own;
        // What came after the second reading, while the run ended, lies
        // outside the load's span.
        let past = running.named.split_off(
            running
                .named
                .partition_point(|(generation, _)| *generation <= after),
        );
        for (generation, process) in past {
            self.uncovered = self.uncovered.max(Some(generation));
            self.report_changes([&process]);
        }
        self.settle(now)
    }

    /// A load's `nft` was killed, at its deadline or by a signal, or its
    /// outcome was lost, at `now`. `own` holds the process numbers of every
    /// `nft` run of the load, the runs that ended before among them. The
    /// load may have committed, and its events tell what it committed, so
    /// the reconciler waits for them as it waits for another program's
    /// events.
    pub fn killed(&mut self, own: Vec<u32>, now: Duration) -> TableAction {
        if let Some(index) = self.loads.iter().rposition(|load| load.after.is_none()) {
            let killed = self.loads.remove(index);
            self.remember(&own);
            self.uncovered = self
                .uncovered
                .max(killed.named.last().map(|(generation, _)| *generation));
            self.report_changes(killed.named.iter().map(|(_, process)| process));
        }
        self.settle(now)
    }

    /// A transaction's events arrived, at `now`. One at or below the newest
    /// generation already accounted for is late: it came from before a loss,
    /// or before a load that replaced the table, and is ignored.
    pub fn transaction(&mut self, transaction: Transaction, now: Duration) -> TableAction {
        let generation = self.widen(transaction.generation);
        if self.seen.is_some_and(|seen| generation <= seen)
            || self.ok.is_some_and(|ok| generation <= ok)
        {
            return TableAction::Nothing;
        }
        self.seen = Some(generation);
        if transaction.names_table {
            match self.loads.iter_mut().find(|load| load.holds(generation)) {
                Some(load) => load.named.push((generation, transaction.process)),
                None => {
                    self.uncovered = self.uncovered.max(Some(generation));
                    self.report_changes([&transaction.process]);
                }
            }
        }
        self.settle(now)
    }

    /// Events were lost. The loop reads the generation, and hands it to
    /// [`TableReconciler::generation`] at once. Every generation after the
    /// newest one accounted for, up to that reading, is unknown.
    pub fn lost(&mut self) -> TableAction {
        if self.lost_from.is_none() {
            self.lost_from = Some(self.seen.max(self.ok).map_or(0, |known| known + 1));
        }
        TableAction::ReadGeneration
    }

    /// The generation read after a loss, at `now`. Every generation since the
    /// newest one accounted for, up to this one, is unknown, and an event
    /// read afterwards at or below it came from before the loss.
    pub fn generation(&mut self, generation: u32, now: Duration) -> TableAction {
        let generation = self.widen(generation);
        if let Some(from) = self.lost_from.take()
            && generation >= from
        {
            for load in &mut self.loads {
                load.lost |= from <= generation
                    && generation > load.before
                    && load.after.is_none_or(|after| from <= after);
            }
            self.uncovered = self.uncovered.max(Some(generation));
        }
        self.seen = self.seen.max(Some(generation));
        self.settle(now)
    }

    /// Keeps `own` among the process numbers that a report leaves out.
    fn remember(&mut self, own: &[u32]) {
        self.own.extend_from_slice(own);
        let excess = self.own.len().saturating_sub(OWN_KEPT);
        self.own.drain(..excess);
    }

    /// Reports the transactions among `transactions` that pamird's own `nft`
    /// did not commit, as another program's change. A program is reported
    /// once by its name, with its first process, until the next reload
    /// begins, so a program that fights over the table, a new process for
    /// each change as `nft` is, is not reported at each change. A transaction
    /// whose events named no process counts as another program's.
    fn report_changes<'a>(
        &mut self,
        transactions: impl IntoIterator<Item = &'a Option<(u32, String)>>,
    ) {
        let mut processes: Vec<(u32, String)> = Vec::new();
        let mut unnamed = false;
        for transaction in transactions {
            match transaction {
                Some((process, name)) => {
                    let own = self.own.contains(process)
                        || self.loads.iter().any(|load| load.own.contains(process));
                    let known = |known: &[(u32, String)]| {
                        known.iter().any(|(_, known_name)| known_name == name)
                    };
                    if !own && !known(&self.strangers) && !known(&processes) {
                        processes.push((*process, name.clone()));
                    }
                }
                None => unnamed = true,
            }
        }
        let unnamed = unnamed && !self.unnamed;
        self.unnamed |= unnamed;
        if processes.is_empty() && !unnamed {
            return;
        }
        self.strangers.extend(processes.iter().cloned());
        self.reports.push(TableReport::Changed { processes });
    }

    /// Whether `load` is proven pamird's own: its generation rose by exactly
    /// its own transactions, or every event of its span arrived, none was
    /// lost, and as many of them named the table as it committed.
    fn proven(&self, load: &Load) -> bool {
        let Some(after) = load.after else {
            return false;
        };
        let arrived = self.seen.is_some_and(|seen| seen >= after);
        load.committed > 0
            && (after == load.before + load.committed
                || (arrived
                    && !load.lost
                    && u64::try_from(load.named.len()).is_ok_and(|named| named == load.committed)))
    }

    /// Whether `load` may yet be proven pamird's own: it runs, or it waits
    /// for its events and none was lost.
    fn undecided(&self, load: &Load) -> bool {
        load.after.is_none_or(|after| {
            load.committed > 0 && !self.seen.is_some_and(|seen| seen >= after) && !load.lost
        })
    }

    /// Settles what the loads' spans now tell, and answers. The latest load
    /// proven pamird's own covers everything up to its second reading. A
    /// load that can no longer be proven covers nothing, and leaves its span
    /// uncovered where it committed, or where something else named the
    /// table or went unknown in it. A load that runs may yet cover
    /// everything, and one that waits for its events may cover everything
    /// up to its second reading; past that, and past `ok`, anything
    /// uncovered owes a reload, and so does a table never proven pamird's
    /// own.
    fn settle(&mut self, now: Duration) -> TableAction {
        if let Some(index) = self.loads.iter().rposition(|load| self.proven(load))
            && let Some(after) = self.loads[index].after
        {
            let settled: Vec<Load> = self.loads.drain(..=index).collect();
            for load in &settled {
                self.remember(&load.own);
            }
            // An older load drained by the proof never settles itself, so
            // another program's change it held is reported here. The proven
            // load's named transactions are its own by the proof, whatever
            // their process numbers.
            for load in &settled[..index] {
                self.report_changes(load.named.iter().map(|(_, process)| process));
            }
            self.ok = Some(after);
            self.uncovered = self.uncovered.filter(|uncovered| *uncovered > after);
        }
        let (undecided, given_up): (Vec<Load>, Vec<Load>) = mem::take(&mut self.loads)
            .into_iter()
            .partition(|load| self.undecided(load));
        self.loads = undecided;
        for load in given_up {
            self.remember(&load.own);
            if load.committed > 0 || !load.named.is_empty() || load.lost {
                self.uncovered = self.uncovered.max(load.after);
            }
            self.report_changes(load.named.iter().map(|(_, process)| process));
        }
        let claimed = self
            .loads
            .iter()
            .map(|load| load.after.unwrap_or(u64::MAX))
            .max();
        let floor = claimed.max(self.ok).unwrap_or(0);
        if floor == u64::MAX {
            return TableAction::Nothing;
        }
        let owed = (self.ok.is_none() && claimed.is_none())
            || self.uncovered.is_some_and(|uncovered| uncovered > floor);
        if !owed || self.requested {
            return TableAction::Nothing;
        }
        self.reload(now)
    }

    /// Loads the table again, at once, or later where the last reload was
    /// too recent: twice as long each time, up to a minute, and at once
    /// again after a quiet spell. A reload already asked for, or waiting,
    /// covers any change before it starts, so the wait doubles once for each
    /// reload and not for each change. A reload that waits after another
    /// program's change is reported as a fight. A reload after a kill, a
    /// refusal, or a loss waits the same, with no report.
    fn reload(&mut self, now: Duration) -> TableAction {
        self.requested = true;
        let too_soon = self
            .last_reload
            .is_some_and(|last| now.saturating_sub(last) < QUIET);
        if !too_soon {
            self.wait = None;
            self.last_reload = Some(now);
            return TableAction::Load;
        }
        let wait = self
            .wait
            .map_or(FIRST_WAIT, |wait| (wait * 2).min(LONGEST_WAIT));
        let when = now + wait;
        self.wait = Some(wait);
        self.last_reload = Some(when);
        if !self.strangers.is_empty() {
            self.reports.push(TableReport::FoughtOver {
                wait,
                processes: self.strangers.clone(),
            });
        }
        TableAction::LoadAt(when)
    }
}

/// How many generations one wrap of the kernel's generation holds: every
/// 32-bit number but 0.
const CYCLE: u64 = 0xffff_ffff;

/// The place of the kernel's `generation` in a wrap, from 0 for generation
/// 1. The kernel never gives 0, and 0 is taken as `u32::MAX`.
fn place(generation: u32) -> u64 {
    (u64::from(generation) + CYCLE - 1) % CYCLE
}

/// The kernel's own generation for which a widened generation stands.
fn low(generation: u64) -> u32 {
    u32::try_from(generation % CYCLE + 1).unwrap_or(u32::MAX)
}

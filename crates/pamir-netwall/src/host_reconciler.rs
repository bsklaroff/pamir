//! The reconciler of the host's addresses, routes, rules, and devices: a state
//! machine with no socket and no clock, which works the sets out afresh from
//! each reading. An event on the listening socket only tells the loop that
//! the host changed. The loop takes
//! everything queued, reads the host whole, hands the reading to the
//! reconciler, and carries out what it answers. The reconciler keeps no copy of
//! the host's state between readings, so it never has to follow the kernel's
//! changes one by one. The kernel makes some of them with no event.

use std::{collections::BTreeSet, mem};

use pamir_netlink_messages::route::PAMIR_PROTOCOL;

use crate::{
    DeviceName, HostState, Prefix, Range, Uplinks, nodeaddrs, routed, unusable_uplinks, uplinks,
    values::{MAIN_TABLE, PAMIR0},
};

/// The priority of the pods' return rule. The rule looks what is sent to the
/// range up in the main table, ahead of the rules a tailnet adds. Tailscale's
/// rules begin at priority 5,210.
pub const RULE_PRIORITY: u32 = 1000;

/// A routing rule the host holds, as far as the reconciler needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct HostRule {
    /// Its priority.
    pub priority: u32,
    /// Its destination, where it has one.
    pub destination: Option<Prefix>,
    /// The table where it looks a destination up.
    pub table: u32,
    /// Whether it does nothing but look its destination up in its table. A rule
    /// that is not plain is not the pods' return rule, whatever its priority
    /// and table.
    pub plain: bool,
    /// The protocol number of the program that added it. The pods' return rule
    /// carries [`PAMIR_PROTOCOL`].
    pub protocol: u8,
}

/// Everything the host holds, as a fresh reading lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostListing {
    /// The addresses, routes, and devices.
    pub state: HostState,
    /// The rules.
    pub rules: Vec<HostRule>,
    /// The devices that are down.
    pub down: BTreeSet<u32>,
}

/// The loop's action after a reading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostAction {
    /// Loads the netwall's table, since `nodeaddrs` or `routed` changed.
    LoadNetwall,
    /// Loads the host's table, since the uplinks changed.
    LoadHost,
    /// Adds the pods' return rule again.
    RestoreRule,
    /// Adds the pods' return route again.
    RestoreRoute,
    /// Makes `pamir0` and `up` again, since `pamir0` is gone.
    RemakeLink,
    /// Sets `pamir0` up again, since another program set it down. The
    /// kernel removed the pods' return route with it, so a
    /// [`HostAction::RestoreRoute`] follows.
    SetPamir0Up,
    /// Gives `pamir0` the host's end of the link again, since another program
    /// removed it. The kernel removed the pods' return route with it, so a
    /// [`HostAction::RestoreRoute`] follows.
    RestorePamir0Address,
    /// Reports that the uplinks are now these.
    ReportUplinks(Vec<DeviceName>),
    /// Reports the routes inside the range that take some pods' replies.
    ReportInsideRange(Vec<Prefix>),
    /// Reports the devices of default routes whose names Pamir does not
    /// take, so pods do not leave by them.
    ReportUnusableUplinks(Vec<String>),
}

/// A table that the host's reconciler asks to load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostTableName {
    /// The netwall's table, loaded by [`HostAction::LoadNetwall`].
    Netwall,
    /// The host's table, loaded by [`HostAction::LoadHost`].
    Host,
}

/// The sets the netwall works out from the host's state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostSets {
    /// The uplinks.
    pub uplinks: Vec<DeviceName>,
    /// `nodeaddrs`.
    pub nodeaddrs: Vec<Prefix>,
    /// `routed`.
    pub routed: Vec<Prefix>,
    /// The routes inside the range, reported.
    pub inside_range: Vec<Prefix>,
    /// The devices of default routes whose names Pamir does not take,
    /// reported.
    pub unusable_uplinks: Vec<String>,
}

/// The reconciler of the host's addresses, routes, rules, and devices.
#[derive(Clone, Debug)]
pub struct HostReconciler {
    setting: Uplinks,
    range: Range,
    sets: HostSets,
    settled: bool,
    netwall_owed: bool,
    host_owed: bool,
}

impl HostReconciler {
    /// A reconciler for a node with these settings, before its first reading.
    pub fn new(setting: Uplinks, range: Range) -> HostReconciler {
        HostReconciler {
            setting,
            range,
            sets: HostSets::default(),
            settled: false,
            netwall_owed: false,
            host_owed: false,
        }
    }

    /// A load of `table` that the reconciler asked for failed. The next
    /// reading asks for it again, though no set changed since. The table's
    /// own reconciler owes no reload for a refused load, so the loop reads
    /// the host again itself, waiting as a reload of the table waits.
    pub fn load_failed(&mut self, table: HostTableName) {
        match table {
            HostTableName::Netwall => self.netwall_owed = true,
            HostTableName::Host => self.host_owed = true,
        }
    }

    /// The sets worked out from the state last read.
    pub fn sets(&self) -> &HostSets {
        &self.sets
    }

    /// Works the sets out from a fresh reading of the host, and answers with
    /// what follows: a load where a set changed since the last reading, and a
    /// repair where another program changed the pods' return rule, the pods'
    /// return route, or `pamir0`. The first reading answers every load and
    /// report, since nothing was loaded or reported before it. A load that
    /// failed since the last reading is asked for again. A repair needs no such
    /// call: each reading finds again whatever is still broken. `pamir0` counts
    /// as addressed only with the link's `/31`, since the pods' return route
    /// through the netwall's end needs that end on the link.
    pub fn read(&mut self, listing: &HostListing) -> Vec<HostAction> {
        let state = &listing.state;
        let uplinks = uplinks(&self.setting, state);
        let routed = routed(state, &uplinks, self.range);
        let sets = HostSets {
            nodeaddrs: nodeaddrs(state),
            routed: routed.prefixes,
            inside_range: routed.inside_range,
            unusable_uplinks: unusable_uplinks(state),
            uplinks,
        };
        let first = !self.settled;
        let mut actions = Vec::new();
        let netwall_changed =
            first || sets.nodeaddrs != self.sets.nodeaddrs || sets.routed != self.sets.routed;
        let netwall_owed = mem::take(&mut self.netwall_owed);
        if netwall_changed || netwall_owed {
            actions.push(HostAction::LoadNetwall);
        }
        let uplinks_changed = first || sets.uplinks != self.sets.uplinks;
        let host_owed = mem::take(&mut self.host_owed);
        if uplinks_changed || host_owed {
            actions.push(HostAction::LoadHost);
        }
        if uplinks_changed {
            actions.push(HostAction::ReportUplinks(sets.uplinks.clone()));
        }
        if sets.inside_range != self.sets.inside_range && !sets.inside_range.is_empty() {
            actions.push(HostAction::ReportInsideRange(sets.inside_range.clone()));
        }
        if sets.unusable_uplinks != self.sets.unusable_uplinks && !sets.unusable_uplinks.is_empty()
        {
            actions.push(HostAction::ReportUnusableUplinks(
                sets.unusable_uplinks.clone(),
            ));
        }
        let pamir0 = state
            .devices
            .iter()
            .find_map(|(index, name)| (name == PAMIR0).then_some(*index));
        match pamir0 {
            None => actions.push(HostAction::RemakeLink),
            Some(index) => {
                if listing.down.contains(&index) {
                    actions.push(HostAction::SetPamir0Up);
                }
                let host_link = self.range.host_link();
                let addressed = state.addresses.iter().any(|address| {
                    address.device == index
                        && address.local == host_link
                        && address.address == host_link
                        && address.length == 31
                });
                if !addressed {
                    actions.push(HostAction::RestorePamir0Address);
                }
                let range = self.range.prefix();
                let has_route = state.routes.iter().any(|route| {
                    route.table == MAIN_TABLE
                        && route.destination == range
                        && route.devices == [index]
                        && route.vias == [self.range.netwall_link()]
                });
                if !has_route {
                    actions.push(HostAction::RestoreRoute);
                }
            }
        }
        let rule = HostRule {
            priority: RULE_PRIORITY,
            destination: Some(self.range.prefix()),
            table: MAIN_TABLE,
            plain: true,
            protocol: PAMIR_PROTOCOL,
        };
        if !listing.rules.contains(&rule) {
            actions.push(HostAction::RestoreRule);
        }
        self.sets = sets;
        self.settled = true;
        actions
    }
}

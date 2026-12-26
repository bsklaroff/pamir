//! The netwall's rules: the network namespace in which every `internet`
//! pod's veth ends, and the nftables tables that limit a pod to the public
//! internet.
//! This crate holds what install and pamird both need without pamird's loop:
//!
//! - the node's settings, its range, the addresses it yields, and the blocks
//!   of pairs a namespace's pods take;
//! - the text of the two tables, and the values worked out for them;
//! - the netlink socket, and the readings of the host it makes;
//! - the reconciler of the host and the reconciler of each table;
//! - the making of the namespace, a pod's veth and addresses, the deletion
//!   of a dead pod's connection records, and the resolver's sockets;
//! - what install decides from the host it reads.
//!
//! `docs/reference/internals/netwall.md` describes how they fit together.

mod blocks;
mod host_reconciler;
mod install_checks;
mod namespace;
mod netlink;
mod pod;
mod prefix;
mod range;
mod reading;
mod resolver;
mod settings;
mod table;
mod table_reconciler;
mod values;

pub use blocks::{Block, Blocks, Taken};
pub use host_reconciler::{
    HostAction, HostListing, HostReconciler, HostRule, HostSets, HostTableName, RULE_PRIORITY,
};
pub use install_checks::{
    Decision, Device, DropChain, Facts, Firewall, NamedIds, Pamir0, Program, Requested, Service,
    ServicePlan, Shown, Step, UnitState, decide, drop_chains, listed_ids, pamir0, plan_commands,
    plan_services, primary_gids, subordinate_ids, taking, units_shown,
};
pub use namespace::{
    LoopbackChange, NETWALL_PIN, NamespaceError, in_namespace, loopback_changes, make_or_find,
};
pub use netlink::{Family, NetlinkError, Owned, Received, Socket};
pub use pod::{PodError, delete_records, end_pod, records_of, start_pod, veth_name};
pub use prefix::{Prefix, PrefixError, merge};
pub use range::{BlockNumber, Pair, PairNumber, Range, RangeError};
pub use reading::{
    count_pod_veths, host_address, host_route, host_rule, pod_veth, read_device, read_host,
};
pub use resolver::{ExchangeError, ResolverSockets, bind_resolver, receive_sockets, send_sockets};
pub use settings::{
    DeviceName, IdRange, LineError, SETTINGS_PATH, Settings, SettingsError, Uplinks,
};
pub use table::{HostTable, NON_PUBLIC, NetwallTable, Opened, Side, disjoint};
pub use table_reconciler::{
    OwnLoad, TableAction, TableReconciler, TableReport, Transaction, Transactions,
};
pub use values::{
    HeldBlock, HostAddress, HostRoute, HostState, Opening, Routed, RunningPod, Serves, nodeaddrs,
    opened, routed, unusable_uplinks, uplinks,
};

//! Integration tests of `pamir-netwall`, through the interface install and
//! pamird use.

mod blocks;
mod host_reconciler;
mod install_checks;
mod namespace;
mod netlink;
mod pod;
mod prefix;
mod range;
mod resolver;
mod settings;
mod table;
mod table_reconciler;
mod values;

#[path = "../../../pamir-netlink-messages/tests/it/recording.rs"]
mod recording;

use recording::recorded;

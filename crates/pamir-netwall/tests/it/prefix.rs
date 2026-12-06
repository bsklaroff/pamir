use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netwall::{Prefix, merge};

/// The merge turns any list into the shortest sorted list that covers the
/// same addresses: overlapping, nested, adjacent, and single addresses, in
/// any order. Adjacent halves join only where a prefix covers both, so
/// `10.0.1.0/24` and `10.0.2.0/24` stay two.
#[test]
fn merges_to_the_shortest_sorted_list() -> Result<(), Box<dyn Error>> {
    let mut merged = String::new();
    for list in [
        vec![],
        vec!["10.0.0.0/8", "10.1.0.0/16", "10.1.2.3"],
        vec!["192.168.1.0/24", "192.168.0.0/24"],
        vec!["10.0.1.0/24", "10.0.2.0/24"],
        vec!["10.0.0.4", "10.0.0.5", "10.0.0.6", "10.0.0.7", "10.0.0.3"],
        vec!["0.0.0.0/1", "128.0.0.0/1"],
        vec!["255.255.255.255", "255.255.255.254"],
        vec!["45.1.1.7", "45.1.1.0/24", "8.8.8.8", "45.1.0.0/24"],
    ] {
        let prefixes = list
            .iter()
            .map(|text| text.parse::<Prefix>())
            .collect::<Result<Vec<_>, _>>()?;
        let shortest = merge(prefixes)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        writeln!(merged, "{list:?} -> {shortest:?}")?;
    }
    assert_snapshot!(merged, @r#"
    [] -> []
    ["10.0.0.0/8", "10.1.0.0/16", "10.1.2.3"] -> ["10.0.0.0/8"]
    ["192.168.1.0/24", "192.168.0.0/24"] -> ["192.168.0.0/23"]
    ["10.0.1.0/24", "10.0.2.0/24"] -> ["10.0.1.0/24", "10.0.2.0/24"]
    ["10.0.0.4", "10.0.0.5", "10.0.0.6", "10.0.0.7", "10.0.0.3"] -> ["10.0.0.3", "10.0.0.4/30"]
    ["0.0.0.0/1", "128.0.0.0/1"] -> ["0.0.0.0/0"]
    ["255.255.255.255", "255.255.255.254"] -> ["255.255.255.254/31"]
    ["45.1.1.7", "45.1.1.0/24", "8.8.8.8", "45.1.0.0/24"] -> ["8.8.8.8", "45.1.0.0/23"]
    "#);
    Ok(())
}

/// A prefix reads back as written, an address alone is a prefix of length
/// 32, and the reader refuses what names no prefix or another than written.
#[test]
fn reads_and_refuses_prefixes() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for text in [
        "10.250.0.0/16",
        "10.250.0.1",
        "10.250.0.1/32",
        "0.0.0.0/0",
        "10.250.0.1/16",
        "10.0.0.0/33",
        "10.0.0.0/",
        "10.0.0.0/+8",
        "10.0.0/8",
        "::1/128",
    ] {
        match text.parse::<Prefix>() {
            Ok(prefix) => writeln!(outcomes, "{text}: {prefix}")?,
            Err(error) => writeln!(outcomes, "{text}: {error}")?,
        }
    }
    assert_snapshot!(outcomes, @"
    10.250.0.0/16: 10.250.0.0/16
    10.250.0.1: 10.250.0.1
    10.250.0.1/32: 10.250.0.1
    0.0.0.0/0: 0.0.0.0/0
    10.250.0.1/16: 10.250.0.1/16 has bits set past its length: the prefix is 10.250.0.0/16
    10.0.0.0/33: a prefix's length is at most 32, not 33
    10.0.0.0/: `10.0.0.0/` is not an IPv4 address or prefix
    10.0.0.0/+8: `10.0.0.0/+8` is not an IPv4 address or prefix
    10.0.0/8: `10.0.0/8` is not an IPv4 address or prefix
    ::1/128: `::1/128` is not an IPv4 address or prefix
    ");
    Ok(())
}

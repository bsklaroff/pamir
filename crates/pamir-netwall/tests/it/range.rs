use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netwall::{BlockNumber, PairNumber, Range};

/// A range yields the resolver's address, the link's two ends, and each
/// pod's pair by its block and its number. Block 0 holds the resolver's
/// address and the link's two ends, and a pod's address names its block and
/// pair again.
#[test]
fn yields_the_netwalls_addresses() -> Result<(), Box<dyn Error>> {
    let mut addresses = String::new();
    for range in [Range::DEFAULT, "172.31.0.0/16".parse()?] {
        writeln!(addresses, "range {range}")?;
        writeln!(addresses, "  resolver {}", range.resolver())?;
        writeln!(
            addresses,
            "  link {}: netwall {}, host {}",
            range.link(),
            range.netwall_link(),
            range.host_link()
        )?;
        for (block, pair) in [
            (BlockNumber::FIRST, PairNumber::new(0)),
            (BlockNumber::FIRST, PairNumber::new(1)),
            (BlockNumber::LAST, Some(PairNumber::LAST)),
        ] {
            let pair = pair.ok_or("no such pair")?;
            let addresses_of = range.pair(block, pair);
            writeln!(
                addresses,
                "  block {} {}, pair {}: {}, netwall {}, pod {}",
                block.get(),
                range.block(block),
                pair.get(),
                addresses_of.prefix(),
                addresses_of.netwall,
                addresses_of.pod
            )?;
            assert_eq!(range.pair_of(addresses_of.pod), Some((block, pair)));
            assert_eq!(range.pair_of(addresses_of.netwall), None);
        }
    }
    assert_eq!(Range::DEFAULT.pair_of(Range::DEFAULT.resolver()), None);
    assert_eq!(Range::DEFAULT.pair_of(Range::DEFAULT.host_link()), None);
    assert_eq!(Range::DEFAULT.pair_of("10.251.1.1".parse()?), None);
    assert_eq!(BlockNumber::new(0), None);
    assert_eq!(PairNumber::new(128), None);
    assert_snapshot!(addresses, @"
    range 10.250.0.0/16
      resolver 10.250.0.1
      link 10.250.0.2/31: netwall 10.250.0.2, host 10.250.0.3
      block 1 10.250.1.0/24, pair 0: 10.250.1.0/31, netwall 10.250.1.0, pod 10.250.1.1
      block 1 10.250.1.0/24, pair 1: 10.250.1.2/31, netwall 10.250.1.2, pod 10.250.1.3
      block 255 10.250.255.0/24, pair 127: 10.250.255.254/31, netwall 10.250.255.254, pod 10.250.255.255
    range 172.31.0.0/16
      resolver 172.31.0.1
      link 172.31.0.2/31: netwall 172.31.0.2, host 172.31.0.3
      block 1 172.31.1.0/24, pair 0: 172.31.1.0/31, netwall 172.31.1.0, pod 172.31.1.1
      block 1 172.31.1.0/24, pair 1: 172.31.1.2/31, netwall 172.31.1.2, pod 172.31.1.3
      block 255 172.31.255.0/24, pair 127: 172.31.255.254/31, netwall 172.31.255.254, pod 172.31.255.255
    ");
    Ok(())
}

/// A range is a `/16` inside one of the four private blocks the netwall
/// drops as destinations, and the reader refuses any other.
#[test]
fn refuses_a_range_outside_the_private_blocks() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for text in [
        "10.250.0.0/16",
        "100.127.0.0/16",
        "172.16.0.0/16",
        "192.168.0.0/16",
        "10.250.0.0/24",
        "10.0.0.0/8",
        "100.128.0.0/16",
        "172.32.0.0/16",
        "45.1.0.0/16",
        "10.250.1.0/16",
    ] {
        match text.parse::<Range>() {
            Ok(range) => writeln!(outcomes, "{text}: {range}")?,
            Err(error) => writeln!(outcomes, "{text}: {error}")?,
        }
    }
    assert_snapshot!(outcomes, @"
    10.250.0.0/16: 10.250.0.0/16
    100.127.0.0/16: 100.127.0.0/16
    172.16.0.0/16: 172.16.0.0/16
    192.168.0.0/16: 192.168.0.0/16
    10.250.0.0/24: 10.250.0.0/24 is not a /16
    10.0.0.0/8: 10.0.0.0/8 is not a /16
    100.128.0.0/16: 100.128.0.0/16 is outside 10.0.0.0/8, 100.64.0.0/10, 172.16.0.0/12, and 192.168.0.0/16
    172.32.0.0/16: 172.32.0.0/16 is outside 10.0.0.0/8, 100.64.0.0/10, 172.16.0.0/12, and 192.168.0.0/16
    45.1.0.0/16: 45.1.0.0/16 is outside 10.0.0.0/8, 100.64.0.0/10, 172.16.0.0/12, and 192.168.0.0/16
    10.250.1.0/16: 10.250.1.0/16 has bits set past its length: the prefix is 10.250.0.0/16
    ");
    Ok(())
}

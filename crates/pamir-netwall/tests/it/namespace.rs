use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netwall::{HostAddress, Range, loopback_changes};

/// A start corrects the loopback of a namespace it finds: up, with the
/// resolver's address, and with no other address outside `127.0.0.0/8`. An
/// address with a peer is removed by its peer, and so is the resolver's
/// address with a peer.
#[test]
fn decides_the_loopbacks_changes() -> Result<(), Box<dyn Error>> {
    let mut decided = String::new();
    let resolver = Range::DEFAULT.resolver();
    let held = |local: &str, address: &str, length| -> Result<HostAddress, Box<dyn Error>> {
        Ok(HostAddress {
            device: 1,
            local: local.parse()?,
            address: address.parse()?,
            length,
        })
    };
    writeln!(
        decided,
        "a new namespace: {:?}",
        loopback_changes(false, &[], resolver)
    )?;
    writeln!(
        decided,
        "a correct loopback: {:?}",
        loopback_changes(
            true,
            &[
                held("127.0.0.1", "127.0.0.1", 8)?,
                held("10.250.0.1", "10.250.0.1", 32)?
            ],
            resolver
        )
    )?;
    writeln!(
        decided,
        "an old range's resolver: {:?}",
        loopback_changes(
            true,
            &[
                held("127.0.0.1", "127.0.0.1", 8)?,
                held("10.251.0.1", "10.251.0.1", 32)?
            ],
            resolver
        )
    )?;
    writeln!(
        decided,
        "the resolver's address with another length: {:?}",
        loopback_changes(true, &[held("10.250.0.1", "10.250.0.1", 24)?], resolver)
    )?;
    writeln!(
        decided,
        "an address with a peer, and the resolver's address with one: {:?}",
        loopback_changes(
            true,
            &[
                held("10.9.9.9", "10.9.9.10", 32)?,
                held("10.250.0.1", "10.250.0.9", 32)?
            ],
            resolver
        )
    )?;
    assert_snapshot!(decided, @"
    a new namespace: [SetUp, AddResolver(10.250.0.1)]
    a correct loopback: []
    an old range's resolver: [Remove(HostAddress { device: 1, local: 10.251.0.1, address: 10.251.0.1, length: 32 }), AddResolver(10.250.0.1)]
    the resolver's address with another length: [Remove(HostAddress { device: 1, local: 10.250.0.1, address: 10.250.0.1, length: 24 }), AddResolver(10.250.0.1)]
    an address with a peer, and the resolver's address with one: [Remove(HostAddress { device: 1, local: 10.9.9.9, address: 10.9.9.10, length: 32 }), Remove(HostAddress { device: 1, local: 10.250.0.1, address: 10.250.0.9, length: 32 }), AddResolver(10.250.0.1)]
    ");
    Ok(())
}

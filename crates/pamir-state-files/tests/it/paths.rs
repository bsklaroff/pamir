use std::{error::Error, fmt::Write, path::Path};

use insta::assert_snapshot;
use pamir_state_files::{
    Run, RunNumber,
    paths::{self, Printer, Stream},
    relay::NamespaceSocket,
};

/// Where each of a run's things is. pamird makes them and the relay works
/// them out from the pod's file, both by these functions.
#[test]
fn where_a_runs_things_are() -> Result<(), Box<dyn Error>> {
    let run = Run {
        namespace: "yaac".parse()?,
        pod: "ws-3".parse()?,
        number: RunNumber::new(184),
    };
    let mut places = String::new();
    writeln!(
        places,
        "{}",
        paths::run_directory(Path::new(paths::SOCKETS), &run).display()
    )?;
    writeln!(
        places,
        "{}",
        paths::run_directory(Path::new(paths::FIFOS), &run).display()
    )?;
    for (printer, stream) in [
        (Printer::Container("workspace".parse()?), Stream::Output),
        (Printer::Container("workspace".parse()?), Stream::Errors),
        (Printer::Netshim, Stream::Output),
    ] {
        writeln!(
            places,
            "{}",
            paths::fifo(Path::new(paths::FIFOS), &run, &printer, stream).display()
        )?;
    }
    writeln!(
        places,
        "{}",
        paths::run_directory(Path::new(paths::LOGS), &run).display()
    )?;
    for socket in [NamespaceSocket::Api, NamespaceSocket::Registry] {
        writeln!(
            places,
            "{}",
            paths::namespace_socket(Path::new(paths::NAMESPACES), &run.namespace, socket).display()
        )?;
    }
    for directory in [paths::RELAY, paths::REGISTRY, paths::RELAY_STATUS] {
        writeln!(places, "{directory}")?;
    }
    assert_snapshot!(places, @"
    /run/pamir/sockets/yaac.ws-3.184
    /run/pamir/output/yaac.ws-3.184
    /run/pamir/output/yaac.ws-3.184/workspace.stdout
    /run/pamir/output/yaac.ws-3.184/workspace.stderr
    /run/pamir/output/yaac.ws-3.184/netshim.stdout
    /var/lib/pamir/logs/yaac.ws-3.184
    /run/pamir/ns/yaac/api.sock
    /run/pamir/ns/yaac/registry.sock
    /run/pamir/relay
    /run/pamir/registry
    /run/pamir/relay-status
    ");
    Ok(())
}

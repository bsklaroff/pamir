//! System tests of `pamir-worker`, against the real kernel and `nft`. Each
//! test is root of a user namespace that `rootlesskit` makes, and makes
//! network namespaces of its own inside it. `just test-system` runs them.

use std::{
    cell::RefCell,
    error::Error,
    fmt::Write,
    fs::metadata,
    io,
    net::{TcpListener, TcpStream, UdpSocket},
    os::{
        fd::AsFd,
        unix::{fs::MetadataExt, net::UnixStream},
    },
    path::PathBuf,
    rc::Rc,
    thread,
    time::Duration,
};

use insta::assert_snapshot;
use pamir_netwall::{
    NetwallTable, Range, Side, bind_resolver, in_namespace, make_or_find, receive_sockets,
};
use pamir_worker::{
    nft::{Nft, Outcome},
    resolver::{bind_listener, serve},
};
use rustix::mount::{UnmountFlags, unmount};
use tempfile::{tempdir, tempdir_in};
use tokio::task::{LocalSet, spawn_blocking};

#[path = "../../../pamir-netwall/tests/system/rig.rs"]
mod rig;

use rig::new_namespace;

/// `nft` itself, run from the loop: a table loaded inside the netwall's
/// namespace is there and not in the namespace the loop's thread is in, a
/// script `nft` refuses comes back in its words, and the table in force is
/// left as it was.
#[tokio::test(flavor = "current_thread")]
#[ignore = "needs a network namespace of its own: `just test-system`"]
async fn runs_nft_in_the_netwall() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let pin = directory.path().join("netwall");
    let netwall = make_or_find(&pin, Range::DEFAULT)?;
    let nft = Nft::new(PathBuf::from("nft"), Duration::from_secs(10));
    let table = NetwallTable {
        resolver: Range::DEFAULT.resolver(),
        nodeaddrs: Vec::new(),
        denied: Vec::new(),
        routed: Vec::new(),
        opened: Vec::new(),
    };
    let mut outcomes = String::new();
    let loaded = nft
        .run(Some(netwall.as_fd()), &["-f", "-"], &table.render(Side::A))
        .await?;
    writeln!(outcomes, "load: {loaded:?}")?;
    let listed = nft
        .run(Some(netwall.as_fd()), &["list", "tables"], "")
        .await?;
    writeln!(outcomes, "in the netwall: {listed:?}")?;
    let here = nft.run(None, &["list", "tables"], "").await?;
    writeln!(outcomes, "in the thread's own: {here:?}")?;
    match nft
        .run(
            Some(netwall.as_fd()),
            &["-f", "-"],
            "delete table inet pamir-netwall-b\n",
        )
        .await?
    {
        // nft's own words for a refusal change with its version, so only
        // that it gave some is recorded.
        Outcome::Refused(said) => writeln!(outcomes, "refused, in words: {}", !said.is_empty())?,
        other => writeln!(outcomes, "not refused: {other:?}")?,
    }
    let after = nft
        .run(Some(netwall.as_fd()), &["list", "tables"], "")
        .await?;
    writeln!(outcomes, "after: {after:?}")?;
    unmount(&pin, UnmountFlags::DETACH)?;
    assert_snapshot!(outcomes, @r#"
    load: Done("")
    in the netwall: Done("table inet pamir-netwall-a\n")
    in the thread's own: Done("")
    refused, in words: true
    after: Done("table inet pamir-netwall-a\n")
    "#);
    Ok(())
}

/// The resolver's sockets, bound on port 53 of the resolver's address inside
/// the netwall, and handed over the unix socket: the test, as the relay,
/// receives both, and a query over TCP and one over UDP, sent from inside
/// the netwall to the resolver's address, reach the sockets it received.
#[tokio::test(flavor = "current_thread")]
#[ignore = "needs a network namespace of its own: `just test-system`"]
async fn hands_over_the_resolvers_sockets() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let pin = directory.path().join("netwall");
    let netwall = make_or_find(&pin, Range::DEFAULT)?;
    let querying = netwall.try_clone()?;
    let resolver = Range::DEFAULT.resolver();
    // A unix socket's path holds at most 107 bytes, more than the target
    // directory's path leaves.
    let sockets = tempdir()?;
    let path = sockets.path().join("resolver.sock");
    let listener = bind_listener(&path, metadata(sockets.path())?.gid())?;
    let relay = thread::spawn(move || -> Result<String, String> {
        let ask = || -> Result<String, Box<dyn Error>> {
            let connection = UnixStream::connect(&path)?;
            let (version, sockets) = receive_sockets(connection.as_fd())?;
            let listening = TcpListener::from(sockets.listening);
            let datagram = UdpSocket::from(sockets.datagram);
            in_namespace(querying.as_fd(), || -> io::Result<()> {
                TcpStream::connect((resolver, 53))?;
                UdpSocket::bind((resolver, 0))?.send_to(b"query", (resolver, 53))?;
                Ok(())
            })??;
            let (_, from) = listening.accept()?;
            let mut buffer = [0; 16];
            let (read, _) = datagram.recv_from(&mut buffer)?;
            Ok(format!(
                "version {version}; over TCP from {}; over UDP: {:?}",
                from.ip(),
                String::from_utf8_lossy(&buffer[..read])
            ))
        };
        ask().map_err(|error| error.to_string())
    });
    let served = LocalSet::new();
    let reports = Rc::new(RefCell::new(Vec::new()));
    let reported = Rc::clone(&reports);
    let serving = served.spawn_local(serve(
        listener,
        move || bind_resolver(netwall.as_fd(), resolver),
        move |error| reported.borrow_mut().push(error.to_string()),
    ));
    let received = served
        .run_until(spawn_blocking(move || relay.join()))
        .await?
        .map_err(|_| "the relay's thread panicked")??;
    serving.abort();
    unmount(&pin, UnmountFlags::DETACH)?;
    assert_snapshot!(
        format!("{received}\nreported: {:?}", reports.borrow()),
        @r#"
    version 1; over TCP from 10.250.0.1; over UDP: "query"
    reported: []
    "#
    );
    Ok(())
}

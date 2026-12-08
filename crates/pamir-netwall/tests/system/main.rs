//! System tests of `pamir-netwall`, against the real kernel and `nft`. Each
//! test is root of a user namespace that `rootlesskit` makes, and makes
//! network namespaces of its own inside it, so it touches nothing on the
//! machine. `just test-system` runs them, and `just test` does not.

mod kernel;
mod namespace;
mod pod;
mod tables;
mod traffic;

#[path = "../../../pamir-netlink-messages/tests/it/recording.rs"]
mod recording;
mod rig;

use recording::recorded;
use rig::new_namespace;

use std::{
    error::Error,
    io::Write,
    os::fd::{BorrowedFd, OwnedFd},
    process::{Command, Stdio},
    thread,
};

use pamir_netlink_messages::{
    kernel::RTMGRP_LINK,
    route::{Link, get_link},
};
use pamir_netwall::{Family, Received, Socket, in_namespace};
use rustix::event::{PollFd, PollFlags, poll};

/// Waits until the device `name` in `namespace` is running. The kernel
/// readies a new veth's queue a moment after the veth is set up, up to a
/// second later, and drops what the veth is given before then. A test that
/// sent at once would see a packet dropped that the netwall let through.
fn wait_until_running(namespace: BorrowedFd<'_>, name: &str) -> Result<(), Box<dyn Error>> {
    in_namespace(namespace, || -> Result<(), Box<dyn Error>> {
        let mut events = Socket::open(Family::Route, RTMGRP_LINK)?;
        let mut socket = Socket::open(Family::Route, 0)?;
        let mut running = Link::read(&socket.get(&get_link(name))?.message())?
            .ok_or("not a device")?
            .running;
        while !running {
            poll(&mut [PollFd::new(&events, PollFlags::IN)], None)?;
            running = match events.receive_queued()? {
                Received::Messages(messages) => messages.iter().any(|message| {
                    Link::read(&message.message()).is_ok_and(|link| {
                        link.is_some_and(|link| link.name == name && link.running)
                    })
                }),
                Received::Lost => {
                    Link::read(&socket.get(&get_link(name))?.message())?
                        .ok_or("not a device")?
                        .running
                }
            };
        }
        Ok(())
    })?
}

/// A second network namespace, made on a thread of its own so that the
/// caller stays where it is. The descriptor keeps it.
fn other_namespace() -> Result<OwnedFd, Box<dyn Error>> {
    thread::Builder::new()
        .spawn(|| new_namespace().map_err(|error| error.to_string()))?
        .join()
        .map_err(|_| "the namespace's thread panicked")?
        .map_err(Into::into)
}

/// Runs `nft` with `script` on its standard input, in the calling thread's
/// network namespace, and returns its output.
fn nft(arguments: &[&str], script: &str) -> Result<String, Box<dyn Error>> {
    let mut child = Command::new("nft")
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // An `nft` that ends early breaks the pipe: its own error, read after
    // the wait, says why.
    let written = child
        .stdin
        .take()
        .ok_or("nft has no standard input")?
        .write_all(script.as_bytes());
    let output = child.wait_with_output()?;
    if !output.status.success() || written.is_err() {
        return Err(format!(
            "nft {arguments:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// Runs `ip` with `arguments`, in the calling thread's network namespace.
fn ip(arguments: &str) -> Result<(), Box<dyn Error>> {
    let status = Command::new("ip")
        .args(arguments.split_whitespace())
        .status()?;
    if !status.success() {
        return Err(format!("ip {arguments} failed").into());
    }
    Ok(())
}

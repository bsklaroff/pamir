//! The rig of the system tests: the refusal to run outside a user namespace,
//! and a network namespace of the test's own. The netwall's, the worker's,
//! and netshim's system tests share it.

use std::{
    error::Error,
    fs::{self, File},
    os::fd::OwnedFd,
};

use rustix::thread::{UnshareFlags, unshare_unsafe};

/// Refuses to run outside a user namespace. As the machine's own root, a
/// test's pins would be bind mounts in the machine's mount namespace, and a
/// test that fails would leave them behind. The machine's first user
/// namespace maps every user to itself.
fn refuse_outside_a_user_namespace() -> Result<(), Box<dyn Error>> {
    let map = fs::read_to_string("/proc/self/uid_map")?;
    if map.split_whitespace().eq(["0", "0", "4294967295"]) {
        return Err(
            "the system tests run as root of a user namespace: run them with \
                    `just test-system`"
                .into(),
        );
    }
    Ok(())
}

/// Moves the calling thread into a new network namespace, with loopback
/// down, and returns a descriptor of it. It refuses outside a user
/// namespace.
pub(crate) fn new_namespace() -> Result<OwnedFd, Box<dyn Error>> {
    refuse_outside_a_user_namespace()?;
    // SAFETY: the network namespace is the calling thread's alone, and no
    // descriptor table or filesystem context is unshared.
    #[expect(unsafe_code, reason = "unshare is unsafe in rustix for every flag")]
    unsafe {
        unshare_unsafe(UnshareFlags::NEWNET)?;
    }
    Ok(File::open("/proc/thread-self/ns/net")?.into())
}

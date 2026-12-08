//! A rootless gVisor sandbox with network `none`, for the tests under
//! gVisor. runsc's own rootless mode makes it inside the user namespace that
//! `rootlesskit` made, and the test takes the runsc that `just test-system`
//! fetched and checked. The sandbox's root holds nothing of its own: the
//! host's `/usr` is mounted in it, read-only, for netshim's C library, and
//! the static `busybox` on `PATH` is mounted at `/busybox`.

use std::{
    env,
    error::Error,
    fs,
    io::Read,
    mem,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{Child, ChildStderr, Command, ExitStatus, Stdio},
};

use tempfile::{TempDir, tempdir};

use crate::{wait_for, watch};

/// A sandbox whose first program is netshim.
pub(crate) struct Sandbox {
    runsc: PathBuf,
    state: TempDir,
    _bundle: TempDir,
    child: Option<Child>,
    printed: ChildStderr,
    /// The lines the sandbox printed before netshim was ready.
    output: Vec<u8>,
}

/// The sandbox's name to runsc.
const ID: &str = "netshim";

impl Sandbox {
    /// Starts netshim with `--own-kernel` and `capabilities`, with the netshim
    /// directory `root/netshim`, and waits until `ingress.sock` is in place.
    /// The netshim directory is a host directory, and a socket in it
    /// reaches into the sandbox and out of it. `/run/pod` belongs to the
    /// sandbox alone.
    pub(crate) fn start(root: &Path, capabilities: &[&str]) -> Result<Sandbox, Box<dyn Error>> {
        let runsc = env::var_os("PAMIR_TEST_RUNSC")
            .ok_or("the tests under gVisor take the runsc `just test-system` keeps")?;
        let bundle = tempdir()?;
        let rootfs = bundle.path().join("rootfs");
        for directory in ["usr", "proc", "netshim", "run/pod"] {
            fs::create_dir_all(rootfs.join(directory))?;
        }
        for (link, target) in [
            ("bin", "usr/bin"),
            ("lib", "usr/lib"),
            ("lib64", "usr/lib64"),
        ] {
            symlink(target, rootfs.join(link))?;
        }
        fs::write(rootfs.join("pamir-netshim"), "")?;
        fs::write(rootfs.join("busybox"), "")?;
        let path = env::var_os("PATH").unwrap_or_default();
        let busybox = env::split_paths(&path)
            .map(|directory| directory.join("busybox"))
            .find(|busybox| busybox.is_file())
            .ok_or("busybox is not on PATH")?;
        let capabilities = json_list(capabilities);
        let config = format!(
            r#"{{
  "ociVersion": "1.0.2",
  "process": {{
    "user": {{"uid": 0, "gid": 0}},
    "args": ["/pamir-netshim", "/netshim", "/run/pod", "--own-kernel"],
    "env": ["PATH=/usr/bin"],
    "cwd": "/",
    "capabilities": {{
      "bounding": {capabilities}, "effective": {capabilities}, "permitted": {capabilities},
      "inheritable": [], "ambient": []
    }},
    "noNewPrivileges": true
  }},
  "root": {{"path": "rootfs", "readonly": true}},
  "hostname": "pod",
  "mounts": [
    {{"destination": "/proc", "type": "proc", "source": "proc"}},
    {{"destination": "/usr", "type": "bind", "source": "/usr", "options": ["rbind", "ro"]}},
    {{"destination": "/pamir-netshim", "type": "bind", "source": {netshim:?},
      "options": ["bind", "ro"]}},
    {{"destination": "/busybox", "type": "bind", "source": {busybox:?},
      "options": ["bind", "ro"]}},
    {{"destination": "/netshim", "type": "bind", "source": {netshim_directory:?}, "options": ["rbind", "rw"]}},
    {{"destination": "/run/pod", "type": "tmpfs", "source": "tmpfs"}}
  ],
  "linux": {{"namespaces": [
    {{"type": "pid"}}, {{"type": "network"}}, {{"type": "ipc"}}, {{"type": "uts"}},
    {{"type": "mount"}}
  ]}}
}}"#,
            netshim = env!("CARGO_BIN_EXE_pamir-netshim"),
            netshim_directory = root.join("netshim").display().to_string(),
            busybox = busybox.display().to_string(),
        );
        fs::write(bundle.path().join("config.json"), config)?;
        let state = tempdir()?;
        let watch = watch(&root.join("netshim"))?;
        let mut child = Command::new(&runsc)
            .args([
                "--rootless",
                "--network=none",
                "--ignore-cgroups",
                "--host-uds=all",
            ])
            .arg("--root")
            .arg(state.path())
            .args(["run", "--bundle"])
            .arg(bundle.path())
            .arg(ID)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let printed = child.stderr.take().ok_or("runsc has no standard error")?;
        let mut sandbox = Sandbox {
            runsc: PathBuf::from(runsc),
            state,
            _bundle: bundle,
            child: Some(child),
            printed,
            output: Vec::new(),
        };
        sandbox.output = wait_for(&watch, "ingress.sock", &mut sandbox.printed)
            .map_err(|error| format!("the sandbox did not start: {error}"))?;
        Ok(sandbox)
    }

    /// A command that runs `script` with `busybox sh` in the sandbox, where
    /// `busybox` is `/busybox`.
    pub(crate) fn exec(&self, script: &str) -> Command {
        let mut command = self.runsc();
        command
            .args(["exec", ID, "/busybox", "sh", "-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Stops netshim with `SIGTERM`, and returns how the sandbox ended and
    /// everything it printed.
    pub(crate) fn stop(mut self) -> Result<(ExitStatus, Vec<u8>), Box<dyn Error>> {
        self.runsc().args(["kill", ID, "TERM"]).status()?;
        let mut output = mem::take(&mut self.output);
        self.printed.read_to_end(&mut output)?;
        let mut child = self.child.take().ok_or("the sandbox was stopped")?;
        Ok((child.wait()?, output))
    }

    fn runsc(&self) -> Command {
        let mut command = Command::new(&self.runsc);
        command
            .args(["--rootless"])
            .arg("--root")
            .arg(self.state.path());
        command
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _gone = self.runsc().args(["delete", "-force", ID]).status();
        if let Some(child) = &mut self.child {
            let _ended = child.kill();
            let _waited = child.wait();
        }
    }
}

/// `names` as a JSON list of strings.
fn json_list(names: &[&str]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("{name:?}")).collect();
    format!("[{}]", quoted.join(", "))
}

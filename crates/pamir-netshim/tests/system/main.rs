//! System tests of netshim, against the real kernel and gVisor. Each test is
//! root of a user namespace that `rootlesskit` makes. A test under the kernel
//! makes a network namespace of its own, and runs the built netshim in it as
//! a child. A test under gVisor runs netshim in a rootless sandbox. The
//! relay's end stays in the test's process: a unix socket's path works
//! across network namespaces. `just test-system` runs them, and `just test`
//! does not.

mod sandbox;

#[path = "../../../pamir-netwall/tests/system/rig.rs"]
mod rig;

use std::{
    error::Error,
    fmt::Write as _,
    fs,
    io::{Read, Write},
    mem::MaybeUninit,
    net::{Ipv4Addr, SocketAddrV4, TcpStream, UdpSocket},
    num::NonZeroU32,
    os::{
        fd::OwnedFd,
        unix::{
            fs::{MetadataExt, PermissionsExt, chown},
            net::{UnixListener, UnixStream},
        },
    },
    path::Path,
    process::{Child, ChildStderr, Command, Stdio},
};

use insta::{Settings, assert_snapshot};
use pamir_wire_protocol::{
    definitions::{Definitions, EgressProxy, Mode, Upstream, UpstreamShape},
    frame::{HEADER_LENGTH, NetshimControl, NetshimOpen, RelayControl, RelayOpen, Version},
};
use rustix::{
    event::{PollFd, PollFlags, poll},
    fs::inotify::{self, CreateFlags, WatchFlags},
    io::Errno,
};
use tempfile::{TempDir, tempdir};

use rig::new_namespace;
use sandbox::Sandbox;

/// The redirect netshim needs in place where its pod shares the host kernel,
/// as `nft` text.
const REDIRECT: &str = "
table ip pod {
    chain output {
        type nat hook output priority -100; policy accept;
        ip daddr != 127.0.0.0/8 meta l4proto tcp redirect to :10301
        ip daddr != 127.0.0.0/8 udp dport 53 redirect to :10302
    }
}
";

/// The resolver a pod's `resolv.conf` names.
const RESOLVER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 53), 53);

/// Runs `command` with `arguments`, and fails with what it printed where it
/// fails.
fn run(command: &str, arguments: &str, input: &str) -> Result<String, Box<dyn Error>> {
    let mut child = Command::new(command)
        .args(arguments.split_whitespace())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = child
        .stdin
        .take()
        .ok_or("no standard input")?
        .write_all(input.as_bytes());
    let output = child.wait_with_output()?;
    if !output.status.success() || written.is_err() {
        return Err(format!(
            "{command} {arguments} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// A netshim directory holding definitions with an egress proxy and an
/// upstream's file at start, and its `/run/pod`, in one temporary directory;
/// and the relay's `egress.sock`, bound there.
fn pod() -> Result<(TempDir, UnixListener), Box<dyn Error>> {
    let root = tempdir()?;
    fs::create_dir(root.path().join("netshim"))?;
    fs::create_dir(root.path().join("run"))?;
    let mut bytes = Vec::new();
    Definitions::new(
        Some(EgressProxy {
            name_limit: NonZeroU32::new(10).ok_or("zero")?,
        }),
        Vec::new(),
        vec![Upstream {
            name: "registry".parse()?,
            shape: UpstreamShape::FileAtStart,
            owner: 0,
            group: 0,
            mode: Mode::new(0o600).ok_or("not a mode")?,
        }],
    )?
    .write(Version::CURRENT, &mut bytes);
    fs::write(root.path().join("netshim/definitions"), bytes)?;
    let egress = UnixListener::bind(root.path().join("netshim/egress.sock"))?;
    Ok((root, egress))
}

/// A watch on `directory` for a file moved into place, put on before the
/// file can be.
pub(crate) fn watch(directory: &Path) -> Result<OwnedFd, Box<dyn Error>> {
    let watch = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    inotify::add_watch(&watch, directory, WatchFlags::MOVED_TO)?;
    Ok(watch)
}

/// Waits on `watch` until `file` is moved into place, and returns what the
/// program that makes it has printed by then. `printed` is that program's
/// standard error. Once it closes the program has ended, and the wait fails
/// with what the program printed.
pub(crate) fn wait_for(
    watch: &OwnedFd,
    file: &str,
    printed: &mut ChildStderr,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut output = Vec::new();
    let mut buffer = [MaybeUninit::uninit(); 1024];
    loop {
        let mut ready = [
            PollFd::new(watch, PollFlags::IN),
            PollFd::new(printed, PollFlags::IN),
        ];
        poll(&mut ready, None)?;
        let [noticed, said] = ready.map(|ready| ready.revents());
        if noticed.contains(PollFlags::IN) {
            let mut reader = inotify::Reader::new(watch, &mut buffer);
            loop {
                match reader.next() {
                    Ok(event)
                        if event
                            .file_name()
                            .is_some_and(|name| name.to_bytes() == file.as_bytes()) =>
                    {
                        return Ok(output);
                    }
                    Ok(_) => {}
                    Err(Errno::AGAIN) => break,
                    Err(error) => return Err(error.into()),
                }
            }
        }
        if said.intersects(PollFlags::IN | PollFlags::HUP) {
            let mut chunk = [0; 1024];
            let count = printed.read(&mut chunk)?;
            if count == 0 {
                return Err(format!(
                    "it ended before {file} was in place: {}",
                    String::from_utf8_lossy(&output)
                )
                .into());
            }
            output.extend_from_slice(chunk.get(..count).unwrap_or_default());
        }
    }
}

/// The built netshim, run as a child. Dropped, it is killed, and the test
/// waits for its end.
struct Netshim {
    child: Child,
    printed: ChildStderr,
}

impl Drop for Netshim {
    fn drop(&mut self) {
        let _ended = self.child.kill();
        let _waited = self.child.wait();
    }
}

/// Starts the built netshim for the pod under `root`, with `flags`, and
/// waits until `ingress.sock` is in place.
fn netshim(root: &Path, flags: &[&str]) -> Result<Netshim, Box<dyn Error>> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pamir-netshim"));
    command
        .arg(root.join("netshim"))
        .arg(root.join("run"))
        .args(flags);
    start(root, command)
}

/// Runs `command`, a command that starts netshim for the pod under `root`,
/// and waits until `ingress.sock` is in place.
fn start(root: &Path, mut command: Command) -> Result<Netshim, Box<dyn Error>> {
    let watch = watch(&root.join("netshim"))?;
    let mut child = command.stderr(Stdio::piped()).spawn()?;
    let printed = child.stderr.take();
    let mut netshim = Netshim {
        child,
        printed: printed.ok_or("netshim has no standard error")?,
    };
    // netshim prints its first line before it binds anything, so the line is
    // read here and a test reads only what comes after it.
    let first = line(&mut netshim.printed)?;
    wait_for(&watch, "ingress.sock", &mut netshim.printed)
        .map_err(|error| format!("netshim did not start: {first}: {error}"))?;
    Ok(netshim)
}

/// A question for an IPv4 address of `name`.
fn question(name: &str) -> Vec<u8> {
    let mut message = vec![0, 1, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        message.push(u8::try_from(label.len()).unwrap_or(0));
        message.extend_from_slice(label.as_bytes());
    }
    message.extend_from_slice(&[0, 0, 1, 0, 1]);
    message
}

/// The address an answer gives, or its code where it gives none.
fn answered(answer: &[u8]) -> String {
    match (answer.get(7), answer.get(answer.len().saturating_sub(4)..)) {
        (Some(1), Some(address)) => <[u8; 4]>::try_from(address)
            .map(|address| Ipv4Addr::from(address).to_string())
            .unwrap_or_default(),
        _ => format!("code {}", answer.get(3).map_or(99, |flags| flags & 0x0f)),
    }
}

/// Looks `name` up over UDP at the resolver's address.
fn look_up(name: &str) -> Result<String, Box<dyn Error>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.send_to(&question(name), RESOLVER)?;
    let mut answer = [0; 512];
    let (length, from) = socket.recv_from(&mut answer)?;
    Ok(format!(
        "{} from {from}",
        answered(answer.get(..length).unwrap_or_default())
    ))
}

/// Takes the relay's next connection from netshim, reads its frame, and
/// carries a byte each way with `program`, the pod's end.
fn relayed(egress: &UnixListener, program: &mut TcpStream) -> Result<String, Box<dyn Error>> {
    program.write_all(b"?")?;
    let (mut relay, _) = egress.accept()?;
    let mut header_bytes = [0; HEADER_LENGTH];
    relay.read_exact(&mut header_bytes)?;
    let header = NetshimOpen::header(header_bytes)?;
    let mut fields = vec![0; header.length()];
    relay.read_exact(&mut fields)?;
    let frame = header.fields(&fields)?;
    let mut toward_relay = [0];
    relay.read_exact(&mut toward_relay)?;
    relay.write_all(b"!")?;
    let mut toward_program = [0];
    program.read_exact(&mut toward_program)?;
    Ok(format!(
        "{frame:?}, carried {:?} and {:?}",
        char::from(toward_relay[0]),
        char::from(toward_program[0])
    ))
}

/// A network namespace with the route and rules netshim needs where its pod
/// shares the host kernel: an address of the block on loopback, the default
/// route with that source, and the redirect loaded by `nft` from its text. The
/// built netshim runs in it. A lookup over UDP and one over TCP are answered,
/// and nothing reaches the relay's end for the one over TCP. A dial to an
/// address they answered reaches the relay's end with the name, and one to a
/// public address without one. netshim is then killed and started again, and
/// the name keeps its address.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn a_dial_and_its_lookup_reach_the_relay_with_the_name() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    run("ip", "link set lo up", "")?;
    run("ip", "address add 240.0.0.0/32 dev lo", "")?;
    run("ip", "route add default dev lo src 240.0.0.0", "")?;
    run("nft", "-f -", REDIRECT)?;
    let (root, egress) = pod()?;
    let first = netshim(root.path(), &[])?;

    let mut seen = String::new();
    writeln!(seen, "web.example: {}", look_up("web.example")?)?;
    let mut stream = TcpStream::connect(RESOLVER)?;
    let asked = question("api.example");
    stream.write_all(&u16::try_from(asked.len())?.to_be_bytes())?;
    stream.write_all(&asked)?;
    let mut length = [0; 2];
    stream.read_exact(&mut length)?;
    let mut answer = vec![0; usize::from(u16::from_be_bytes(length))];
    stream.read_exact(&mut answer)?;
    writeln!(seen, "api.example over TCP: {}", answered(&answer))?;
    let mut program = TcpStream::connect((Ipv4Addr::new(240, 0, 0, 1), 443))?;
    writeln!(seen, "240.0.0.1:443: {}", relayed(&egress, &mut program)?)?;
    let mut program = TcpStream::connect((Ipv4Addr::new(203, 0, 113, 7), 80))?;
    writeln!(seen, "203.0.113.7:80: {}", relayed(&egress, &mut program)?)?;

    drop(first);
    let _again = netshim(root.path(), &[])?;
    writeln!(
        seen,
        "started again, web.example: {}",
        look_up("web.example")?
    )?;
    writeln!(seen, "new.example: {}", look_up("new.example")?)?;
    assert_snapshot!(seen, @r#"
    web.example: 240.0.0.1 from 192.0.2.53:53
    api.example over TCP: 240.0.0.2
    240.0.0.1:443: EgressProxy { address: 240.0.0.1, port: 443, name: Some(Hostname("web.example")) }, carried '?' and '!'
    203.0.113.7:80: EgressProxy { address: 203.0.113.7, port: 80, name: None }, carried '?' and '!'
    started again, web.example: 240.0.0.1 from 192.0.2.53:53
    new.example: 240.0.0.3 from 192.0.2.53:53
    "#);
    Ok(())
}

/// The built netshim with `--own-kernel`, in a network namespace of the
/// test's own with loopback up, sets the default route through loopback.
/// The test then gives that route the source the kernel needs and gVisor
/// does not, and a dial to a public address arrives at the relay's end with
/// that address. A netshim started again in the same namespace replaces the
/// rules the last one set, whose table has more entries than a fresh one,
/// and a dial still arrives. The rules are set in the kernel's legacy tables,
/// so the test fails with netshim's reason where the kernel has none. It
/// holds the rules' bytes to the kernel's reading of them, and not to the
/// reading gVisor gives them.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn netshim_sets_its_own_route_and_rules() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    run("ip", "link set lo up", "")?;
    let (root, egress) = pod()?;
    let first = netshim(root.path(), &["--own-kernel"])?;
    let routes = run("ip", "-4 route show table main", "")?;
    run("ip", "address add 240.0.0.0/32 dev lo", "")?;
    run("ip", "route replace default dev lo src 240.0.0.0", "")?;
    let mut program = TcpStream::connect((Ipv4Addr::new(203, 0, 113, 7), 80))?;
    let before = relayed(&egress, &mut program)?;
    drop(first);
    let _again = netshim(root.path(), &["--own-kernel"])?;
    run("ip", "route replace default dev lo src 240.0.0.0", "")?;
    let mut program = TcpStream::connect((Ipv4Addr::new(203, 0, 113, 7), 80))?;
    let again = relayed(&egress, &mut program)?;
    assert_snapshot!(routes, @"default dev lo proto static scope link");
    assert_snapshot!(before, @"EgressProxy { address: 203.0.113.7, port: 80, name: None }, carried '?' and '!'");
    assert_snapshot!(again, @"EgressProxy { address: 203.0.113.7, port: 80, name: None }, carried '?' and '!'");
    Ok(())
}

/// The built netshim with `--own-kernel` in a rootless gVisor sandbox with
/// network `none`, holding `CAP_NET_ADMIN` and no `CAP_NET_RAW`, with runsc's
/// `net-raw` off. Its netshim directory is a host directory, where the test
/// serves the relay's end. A dial to a public address arrives at the relay's
/// end, a lookup is answered and its name kept in the names file in the
/// host directory, and a dial to loopback is left alone: nothing
/// listens there, so it is refused. The test fails with runsc's reason where
/// the sandbox cannot be made. It fetches no runsc itself, and takes the one
/// `just test-system` keeps.
#[test]
#[ignore = "needs gVisor's runsc in a user namespace: `just test-system`"]
fn netshim_sets_its_own_route_and_rules_under_gvisor() -> Result<(), Box<dyn Error>> {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"version \S+", "version [version]");
    let _settings = settings.bind_to_scope();
    // The sandbox needs no network namespace of the test's own, and this
    // refuses to run outside a user namespace.
    new_namespace()?;
    let (root, egress) = pod()?;
    let sandbox = Sandbox::start(
        root.path(),
        &["CAP_CHOWN", "CAP_DAC_OVERRIDE", "CAP_NET_ADMIN"],
    )?;
    let files = sandbox
        .exec("/busybox stat -c '%a %u %F %n' /run/pod/.netshim /run/pod/registry.sock")
        .output()?;
    let lookup = sandbox
        .exec("/busybox nslookup -type=a web.example 192.0.2.53")
        .output()?;
    let dial = sandbox
        .exec("echo -n ? | /busybox nc 203.0.113.7 80")
        .spawn()?;
    let (mut relay, _) = egress.accept()?;
    let mut header_bytes = [0; HEADER_LENGTH];
    relay.read_exact(&mut header_bytes)?;
    let header = NetshimOpen::header(header_bytes)?;
    let mut fields = vec![0; header.length()];
    relay.read_exact(&mut fields)?;
    let frame = header.fields(&fields)?;
    let mut byte = [0];
    relay.read_exact(&mut byte)?;
    relay.write_all(b"!")?;
    drop(relay);
    let dial = dial.wait_with_output()?;
    let loopback = sandbox
        .exec("/busybox nc 127.0.0.1 1 </dev/null; echo \"nc ended with $?\"")
        .output()?;
    let stopped = sandbox.stop()?;
    let names = fs::read_to_string(root.path().join("netshim/names"))?;

    let mut seen = String::new();
    // busybox's `nslookup` prints the server's address with a tab, and an
    // answer's address with a space.
    let lookup = String::from_utf8_lossy(&lookup.stdout).into_owned();
    writeln!(
        seen,
        "lookup: {}",
        lookup
            .lines()
            .filter_map(|line| line.strip_prefix("Address: "))
            .collect::<Vec<_>>()
            .join(", ")
    )?;
    writeln!(
        seen,
        "dial: {frame:?}, {:?} carried, {:?} back",
        char::from(byte[0]),
        String::from_utf8_lossy(&dial.stdout)
    )?;
    writeln!(
        seen,
        "loopback: {}{}",
        String::from_utf8_lossy(&loopback.stderr),
        String::from_utf8_lossy(&loopback.stdout)
    )?;
    writeln!(
        seen,
        "stopped: {}, {}",
        stopped.0,
        String::from_utf8_lossy(&stopped.1)
    )?;
    writeln!(seen, "the names file: {names:?}")?;
    writeln!(seen, "files:\n{}", String::from_utf8_lossy(&files.stdout))?;
    assert_snapshot!(seen, @r#"
    lookup: 240.0.0.1
    dial: EgressProxy { address: 203.0.113.7, port: 80, name: None }, '?' carried, "!" back
    loopback: nc: can't connect to remote host (127.0.0.1): Connection refused
    nc ended with 1

    stopped: exit status: 0, netshim is starting, version [version]
    netshim stopped, asked by SIGTERM

    the names file: "web.example\n"
    files:
    700 0 directory /run/pod/.netshim
    600 0 socket /run/pod/registry.sock
    "#);
    Ok(())
}

/// A netshim started again without `CAP_FOWNER`, as it is under runc, takes
/// back an upstream's directory that the last netshim gave to the upstream's
/// owner: it gives the directory to its own user before it sets its mode, and
/// that takes only `CAP_CHOWN`. A look-alike directory of another owner, put in
/// the directory's place, is refused: the file of the pod the relay names is
/// bound there only once the real directory is back.
#[test]
#[ignore = "needs a user namespace of its own: `just test-system`"]
fn a_netshim_started_again_takes_back_its_directories() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let root = tempdir()?;
    fs::create_dir(root.path().join("netshim"))?;
    fs::create_dir(root.path().join("run"))?;
    let mut bytes = Vec::new();
    Definitions::new(
        None,
        Vec::new(),
        vec![Upstream {
            name: "peers".parse()?,
            shape: UpstreamShape::Directory,
            owner: 1000,
            group: 1000,
            mode: Mode::new(0o660).ok_or("not a mode")?,
        }],
    )?
    .write(Version::CURRENT, &mut bytes);
    fs::write(root.path().join("netshim/definitions"), bytes)?;
    let without_fowner = || {
        let mut command = Command::new("setpriv");
        command
            .arg("--bounding-set=-fowner")
            .arg("--")
            .arg(env!("CARGO_BIN_EXE_pamir-netshim"))
            .arg(root.path().join("netshim"))
            .arg(root.path().join("run"));
        command
    };
    let peers = root.path().join("run/peers");
    let described = |path: &Path| -> Result<String, Box<dyn Error>> {
        let metadata = fs::metadata(path)?;
        Ok(format!(
            "{:o}, owned by {}:{}",
            metadata.permissions().mode() & 0o7777,
            metadata.uid(),
            metadata.gid()
        ))
    };
    let first = start(root.path(), without_fowner())?;
    let mut seen = format!("first start: peers {}\n", described(&peers)?);
    drop(first);
    let mut again = start(root.path(), without_fowner())?;
    writeln!(seen, "started again: peers {}", described(&peers)?)?;

    fs::rename(&peers, root.path().join("run/real"))?;
    fs::create_dir(&peers)?;
    chown(&peers, Some(2000), Some(2000))?;
    let mut control = UnixStream::connect(root.path().join("netshim/ingress.sock"))?;
    let mut frames = Vec::new();
    RelayOpen::Control.write(Version::CURRENT, &mut frames);
    control.write_all(&frames)?;
    let mut header_bytes = [0; HEADER_LENGTH];
    control.read_exact(&mut header_bytes)?;
    let header = NetshimControl::header(header_bytes)?;
    let mut fields = vec![0; header.length()];
    control.read_exact(&mut fields)?;
    writeln!(seen, "report: {:?}", header.fields(&fields)?)?;
    frames.clear();
    RelayControl::UpstreamPodAdd {
        upstream: "peers".parse()?,
        pod: "store".parse()?,
    }
    .write(Version::CURRENT, &mut frames);
    control.write_all(&frames)?;
    writeln!(seen, "with a look-alike: {}", line(&mut again.printed)?)?;

    let watch = watch(&root.path().join("run/real"))?;
    fs::remove_dir(&peers)?;
    fs::rename(root.path().join("run/real"), &peers)?;
    wait_for(&watch, "store.sock", &mut again.printed)?;
    writeln!(seen, "the real one back: store.sock bound")?;
    assert_snapshot!(seen, @"
    first start: peers 550, owned by 1000:1000
    started again: peers 550, owned by 1000:1000
    report: ListenersReported
    with a look-alike: netshim could not bind peers/store.sock in /run/pod: the directory peers no longer has the upstream's owner
    the real one back: store.sock bound
    ");
    Ok(())
}

/// Reads one line from `printed`, a byte at a time, so nothing past it is
/// taken.
fn line(printed: &mut ChildStderr) -> Result<String, Box<dyn Error>> {
    let mut line = Vec::new();
    let mut byte = [0];
    while printed.read(&mut byte)? == 1 && byte[0] != b'\n' {
        line.push(byte[0]);
    }
    Ok(String::from_utf8(line)?)
}

//! netshim's program: it reads its arguments, starts its loop, and runs the
//! library on it until `SIGTERM` stops it. A failure prints why, with each of
//! its causes, and ends netshim with a failing status. A panic aborts in every
//! build, and netshim marks itself not to be dumped: its memory holds the
//! names its pod looked up.
//!
//! netshim takes these arguments:
//!
//! - the netshim directory, on the host, where the definitions, the relay's
//!   two sockets, and the names file are;
//! - the pod's `/run/pod`;
//! - `--own-kernel`, where the pod's kernel is its own, so netshim sets its
//!   route and rules itself.

use std::{
    env,
    error::Error,
    ffi::OsString,
    fmt::Write,
    io,
    net::Ipv4Addr,
    panic,
    path::PathBuf,
    process::{self, ExitCode},
};

use pamir_identifiers::{NETSHIM_DIAL_PORT, NETSHIM_LOOKUP_PORT};
use pamir_netshim::{
    Egress, Netshim, Pod,
    names::{NAMES_FILE, Names},
    read_definitions, rules, say,
};
use rustix::{
    fs::Mode,
    process::{DumpableBehavior, set_dumpable_behavior, umask},
};
use tokio::{
    net::{TcpSocket, UdpSocket},
    runtime::Builder,
    select,
    signal::unix::{SignalKind, signal},
    task::LocalSet,
};

const USAGE: &str = "usage: pamir-netshim <netshim directory> <run/pod directory> [--own-kernel]";

/// The arguments netshim is given for its pod.
struct Arguments {
    netshim_directory: PathBuf,
    files: PathBuf,
    own_kernel: bool,
}

impl Arguments {
    fn read(arguments: impl IntoIterator<Item = OsString>) -> Result<Arguments, String> {
        let mut directories = Vec::new();
        let mut own_kernel = false;
        for argument in arguments {
            match argument.to_str() {
                Some("--own-kernel") => own_kernel = true,
                Some(flag) if flag.starts_with('-') => return Err(format!("unknown flag {flag}")),
                _ => directories.push(PathBuf::from(argument)),
            }
        }
        let [netshim_directory, files] = <[PathBuf; 2]>::try_from(directories)
            .map_err(|_| "netshim takes two directories".to_owned())?;
        Ok(Arguments {
            netshim_directory,
            files,
            own_kernel,
        })
    }
}

fn main() -> ExitCode {
    // The release profile aborts on a panic already. A development build
    // would otherwise lose the one task that panicked, and run on without it.
    let usual = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        usual(info);
        process::abort();
    }));
    let arguments = match Arguments::read(env::args_os().skip(1)) {
        Ok(arguments) => arguments,
        Err(error) => {
            say(format_args!("netshim cannot start: {error}\n{USAGE}"));
            return ExitCode::from(2);
        }
    };
    say(format_args!(
        "netshim is starting, version {}",
        env!("CARGO_PKG_VERSION")
    ));
    // A file netshim makes has no permission until netshim sets its mode.
    umask(Mode::all());
    let runtime = set_dumpable_behavior(DumpableBehavior::NotDumpable)
        .map_err(|error| {
            (
                "cannot mark itself not to be dumped",
                Box::new(io::Error::from(error)) as Box<dyn Error>,
            )
        })
        .and_then(|()| {
            Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
                .map_err(|error| ("cannot start its loop", Box::new(error) as Box<dyn Error>))
        });
    // The loop and its tasks are kept to the exit, and never dropped.
    let (ended, _kept) = match runtime {
        Ok(runtime) => {
            let tasks = LocalSet::new();
            let ended = tasks.block_on(&runtime, run(arguments));
            (ended, Some((runtime, tasks)))
        }
        Err(failure) => (Err(failure), None),
    };
    let status = match ended {
        Ok(()) => 0,
        Err((doing, error)) => {
            let mut line = format!("netshim ended: {doing}: {error}");
            let mut cause = error.source();
            while let Some(error) = cause {
                let _written = write!(line, ": {error}");
                cause = error.source();
            }
            say(format_args!("{line}"));
            1
        }
    };
    // netshim ends without dropping its tasks. Dropping them would remove
    // each upstream's file one at a time, work that grows with the pods. The
    // kernel closes every socket at the exit, and the next netshim to start
    // removes the files.
    process::exit(status)
}

/// A failure: the step netshim was taking, and the error that stopped it.
type Failure = (&'static str, Box<dyn Error>);

fn failed<E: Error + 'static>(doing: &'static str) -> impl FnOnce(E) -> Failure {
    move |error| (doing, Box::new(error))
}

/// Starts netshim, and serves until `SIGTERM` or a fault that ends netshim.
async fn run(arguments: Arguments) -> Result<(), Failure> {
    let mut stop = signal(SignalKind::terminate()).map_err(failed("cannot handle SIGTERM"))?;
    let definitions = read_definitions(&arguments.netshim_directory)
        .map_err(failed("cannot read the definitions"))?;
    let egress = match definitions.egress_proxy() {
        Some(proxy) => {
            if arguments.own_kernel {
                rules::add_route().map_err(failed("cannot add the route through loopback"))?;
            }
            let names = Names::open(
                &arguments.netshim_directory.join(NAMES_FILE),
                proxy.name_limit,
            )
            .map_err(failed("cannot read the names file"))?;
            let dialed = TcpSocket::new_v4()
                .and_then(|socket| {
                    // A netshim started again binds the port beside the last
                    // one's connections that are still closing.
                    socket.set_reuseaddr(true)?;
                    socket.bind((Ipv4Addr::LOCALHOST, NETSHIM_DIAL_PORT).into())?;
                    socket.listen(u32::MAX)
                })
                .map_err(failed("cannot bind the socket for dialed connections"))?;
            let lookups = UdpSocket::bind((Ipv4Addr::LOCALHOST, NETSHIM_LOOKUP_PORT))
                .await
                .map_err(failed("cannot bind the socket for lookups"))?;
            if arguments.own_kernel {
                rules::set_rules().map_err(failed("cannot set the rules"))?;
            }
            Some(Egress {
                dialed,
                lookups,
                names,
            })
        }
        None => None,
    };
    let netshim = Netshim::start(Pod {
        netshim_directory: arguments.netshim_directory,
        files: arguments.files,
        definitions,
        own_kernel: arguments.own_kernel,
        egress,
    })
    .map_err(failed("cannot start"))?;
    select! {
        error = netshim.serve() => Err(failed("cannot serve")(error)),
        _ = stop.recv() => {
            say(format_args!("netshim stopped, asked by SIGTERM"));
            Ok(())
        }
    }
}

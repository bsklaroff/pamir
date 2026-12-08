use std::{
    error::Error,
    fmt::Write as _,
    fs::{self, Permissions},
    io::Write as _,
    net::Shutdown,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream},
    },
    time::Duration,
};

use insta::assert_snapshot;
use pamir_netshim::{Asking, Ended};
use pamir_wire_protocol::{
    definitions::{Definitions, Listener, ListenerForm, Mode, Upstream, UpstreamShape},
    frame::{NetshimControl, RelayControl, RelayOpen, Version},
    socket::write_all,
};
use rustix::process::{getgid, getuid};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixListener,
    task::{LocalSet, yield_now},
    time::sleep,
};

use crate::{Notices, directories, idle, message, open, read_to_end, report, serve};

/// A path listener of each name, in order.
fn path_listeners(names: &[&str]) -> Result<Vec<Listener>, Box<dyn Error>> {
    names
        .iter()
        .map(|name| {
            Ok(Listener {
                name: name.parse()?,
                form: ListenerForm::Path,
            })
        })
        .collect()
}

/// netshim reports a listener bound before it starts and one bound after, a
/// file renamed into place, and a file removed. It never reports a socket
/// whose name belongs to no listener, or a listener's file that is not a
/// socket.
#[tokio::test(flavor = "current_thread")]
async fn what_is_bound_is_reported() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let early = UnixListener::bind(directories.run.join("early.sock"))?;
            fs::write(directories.run.join("plain.sock"), "")?;
            serve(
                &directories,
                Definitions::new(
                    None,
                    path_listeners(&["early", "late", "renamed", "plain"])?,
                    Vec::new(),
                )?,
                None,
            )?;
            let control = open(&directories, &RelayOpen::Control).await?;
            let mut messages = report(&control).await?;

            let _late = UnixListener::bind(directories.run.join("late.sock"))?;
            writeln!(messages, "{:?}", message(&control).await?)?;
            let _renamed = UnixListener::bind(directories.run.join("renaming"))?;
            fs::rename(
                directories.run.join("renaming"),
                directories.run.join("renamed.sock"),
            )?;
            writeln!(messages, "{:?}", message(&control).await?)?;
            let _stranger = UnixListener::bind(directories.run.join("stranger.sock"))?;
            fs::remove_file(directories.run.join("plain.sock"))?;
            fs::write(directories.run.join("plain.sock"), "")?;
            fs::remove_file(directories.run.join("early.sock"))?;
            drop(early);
            writeln!(messages, "{:?}", message(&control).await?)?;
            assert_snapshot!(messages, @r#"
            ListenerBound { listener: SocketName("early") }
            ListenersReported
            ListenerBound { listener: SocketName("late") }
            ListenerBound { listener: SocketName("renamed") }
            ListenerUnbound { listener: SocketName("early") }
            "#);
            Ok(())
        })
        .await
}

/// A newer control connection takes the older one's place: the older is
/// closed, and the newer gets the whole report.
#[tokio::test(flavor = "current_thread")]
async fn a_newer_control_connection_takes_the_older_ones_place() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let _web = UnixListener::bind(directories.run.join("web.sock"))?;
            serve(
                &directories,
                Definitions::new(None, path_listeners(&["web"])?, Vec::new())?,
                None,
            )?;
            let mut older = open(&directories, &RelayOpen::Control).await?;
            let first = report(&older).await?;
            let newer = open(&directories, &RelayOpen::Control).await?;
            let second = report(&newer).await?;
            assert_eq!(first, second);
            assert_snapshot!(second, @r#"
            ListenerBound { listener: SocketName("web") }
            ListenersReported
            "#);
            assert_eq!(read_to_end(&mut older).await, Vec::<u8>::new());
            Ok(())
        })
        .await
}

/// A control connection the relay does not read holds up nothing else. A
/// thousand listeners bound before netshim starts fill the connection with
/// their report, and a delivery is still carried. A thousand small writes fill
/// the socket's send buffer at the kernel's default size: each takes far more
/// of it than its bytes. While the connection is full a listener is bound,
/// removed, and bound again. netshim writes only what differs from what it last
/// told the connection. So once the relay reads, it gets one message for that
/// listener, in its last state.
#[tokio::test(flavor = "current_thread")]
async fn a_relay_that_does_not_read_holds_nothing_up() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let mut names: Vec<String> =
                (0..1000).map(|index| format!("listener-{index}")).collect();
            let mut bound = Vec::new();
            for name in &names {
                bound.push(UnixListener::bind(
                    directories.run.join(format!("{name}.sock")),
                )?);
            }
            names.push("toggled".to_owned());
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            serve(
                &directories,
                Definitions::new(None, path_listeners(&names)?, Vec::new())?,
                None,
            )?;
            let control = open(&directories, &RelayOpen::Control).await?;

            let mut relay = open(
                &directories,
                &RelayOpen::Listener {
                    listener: "listener-0".parse()?,
                },
            )
            .await?;
            write_all(&relay, b"carried").await?;
            relay.shutdown().await?;
            let (mut program, _) = bound.first().ok_or("no listener")?.accept().await?;
            let mut received = Vec::new();
            program.read_to_end(&mut received).await?;
            drop(program);
            assert_eq!(received, b"carried");
            assert_eq!(read_to_end(&mut relay).await, Vec::<u8>::new());

            let toggled = directories.run.join("toggled.sock");
            drop(StdUnixListener::bind(&toggled)?);
            yield_now().await;
            fs::remove_file(&toggled)?;
            yield_now().await;
            let _toggled = UnixListener::bind(&toggled)?;
            let mut told = String::new();
            loop {
                let message = message(&control).await?;
                match &message {
                    NetshimControl::ListenerBound { listener }
                    | NetshimControl::ListenerUnbound { listener }
                        if listener.as_str() == "toggled" =>
                    {
                        writeln!(told, "{message:?}")?;
                    }
                    NetshimControl::ListenersReported => break,
                    NetshimControl::ListenerBound { .. }
                    | NetshimControl::ListenerUnbound { .. }
                    | NetshimControl::DnsLookupsRefused { .. } => {}
                }
            }
            assert_snapshot!(told, @r#"ListenerBound { listener: SocketName("toggled") }"#);
            Ok(())
        })
        .await
}

/// A long list from the relay holds up no delivery. The relay writes the
/// whole list at once, and each pod's file is a bind of its own. Each read
/// netshim makes spends one unit of tokio's budget, so other tasks run every
/// few dozen messages. A delivery that arrives behind 2,000 pods then
/// reaches its listener before most of their files are bound. The test
/// writes the list in one write, so all of it waits in the socket at once.
#[tokio::test(flavor = "current_thread")]
async fn a_long_list_holds_up_no_delivery() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let web = UnixListener::bind(directories.run.join("web.sock"))?;
            serve(
                &directories,
                Definitions::new(
                    None,
                    path_listeners(&["web"])?,
                    vec![Upstream {
                        name: "peers".parse()?,
                        shape: UpstreamShape::Directory,
                        owner: getuid().as_raw(),
                        group: getgid().as_raw(),
                        mode: Mode::new(0o600).ok_or("not a mode")?,
                    }],
                )?,
                None,
            )?;
            // netshim makes the directory read-only, and the test's user is
            // not root.
            let peers = directories.run.join("peers");
            fs::set_permissions(&peers, Permissions::from_mode(0o700))?;
            let control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            let mut list = Vec::new();
            for index in 0..2000 {
                RelayControl::UpstreamPodAdd {
                    upstream: "peers".parse()?,
                    pod: format!("pod-{index}").parse()?,
                }
                .write(Version::CURRENT, &mut list);
            }
            write_all(&control, &list).await?;
            let relay = open(
                &directories,
                &RelayOpen::Listener {
                    listener: "web".parse()?,
                },
            )
            .await?;
            let (_program, _) = web.accept().await?;
            let bound = fs::read_dir(&peers)?.count();
            assert!(bound < 1000, "most files were bound before the delivery");
            drop(relay);
            Ok(())
        })
        .await
}

/// The relay's end of a control connection closes as a delivery reaches
/// `ingress.sock`. netshim takes the delivery and carries it, then moves a
/// fresh socket into place once. Nothing more happens until the relay dials
/// it. The new control connection gets the report, and netshim moves no
/// more.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_control_connection_that_ends_is_asked_for_again() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let web = UnixListener::bind(directories.run.join("web.sock"))?;
            let mut notices = Notices::new(&directories.netshim)?;
            serve(
                &directories,
                Definitions::new(None, path_listeners(&["web"])?, Vec::new())?,
                None,
            )?;
            let mut seen = notices.until("ingress.sock").await?;
            let control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;

            // The delivery is queued and the control connection closed with
            // no turn of the loop between them.
            let mut queued = StdUnixStream::connect(directories.netshim.join("ingress.sock"))?;
            let mut bytes = Vec::new();
            RelayOpen::Listener {
                listener: "web".parse()?,
            }
            .write(Version::CURRENT, &mut bytes);
            bytes.extend_from_slice(b"queued");
            queued.write_all(&bytes)?;
            queued.shutdown(Shutdown::Write)?;
            drop(control);
            seen.push_str(&notices.until("ingress.sock").await?);
            let (mut program, _) = web.accept().await?;
            let mut received = Vec::new();
            program.read_to_end(&mut received).await?;
            assert_eq!(received, b"queued");

            let control = open(&directories, &RelayOpen::Control).await?;
            let reported = report(&control).await?;
            idle().await;
            seen.push_str(&notices.so_far()?);
            assert_snapshot!(seen, @"
            made .netshim.sock
            moved away .netshim.sock
            moved in ingress.sock
            made .netshim.sock
            moved away .netshim.sock
            moved in ingress.sock
            ");
            assert_snapshot!(reported, @r#"
            ListenerBound { listener: SocketName("web") }
            ListenersReported
            "#);
            Ok(())
        })
        .await
}

/// A control connection whose header does not read: netshim closes its end
/// for writing, and moves nothing until the relay's end closes; then it
/// moves once. A second control connection, asked for by that move, with a
/// header that does not read, brings no second move, and neither does a
/// delivery while netshim holds no control connection. A control connection
/// that arrives unasked is the relay having started again, and begins the
/// rule again.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_header_that_does_not_read_is_asked_for_once() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let mut notices = Notices::new(&directories.netshim)?;
            serve(
                &directories,
                Definitions::new(None, Vec::new(), Vec::new())?,
                None,
            )?;
            let mut seen = String::new();
            writeln!(seen, "started:\n{}", notices.until("ingress.sock").await?)?;

            let mut control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            control.write_all(&[9, 9, 0, 0]).await?;
            let read = read_to_end(&mut control).await;
            idle().await;
            writeln!(
                seen,
                "netshim's end closed, after {read:?}:\n{}",
                notices.so_far()?
            )?;
            drop(control);
            writeln!(
                seen,
                "the relay's end closed:\n{}",
                notices.until("ingress.sock").await?
            )?;

            let mut control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            control.write_all(&[9, 9, 0, 0]).await?;
            read_to_end(&mut control).await;
            drop(control);
            let mut relay = open(
                &directories,
                &RelayOpen::Listener {
                    listener: "web".parse()?,
                },
            )
            .await?;
            read_to_end(&mut relay).await;
            idle().await;
            writeln!(
                seen,
                "the second ended, and a delivery:\n{}",
                notices.so_far()?
            )?;

            let control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            drop(control);
            writeln!(
                seen,
                "a connection that arrived unasked ended:\n{}",
                notices.until("ingress.sock").await?
            )?;
            assert_snapshot!(seen, @"
            started:
            made .netshim.sock
            moved away .netshim.sock
            moved in ingress.sock

            netshim's end closed, after []:

            the relay's end closed:
            made .netshim.sock
            moved away .netshim.sock
            moved in ingress.sock

            the second ended, and a delivery:

            a connection that arrived unasked ended:
            made .netshim.sock
            moved away .netshim.sock
            moved in ingress.sock
            ");
            Ok(())
        })
        .await
}

/// A move that fails is tried again until it succeeds. The test makes a
/// directory at `.netshim.sock`, the first name of a fresh `ingress.sock`, and
/// that makes every move fail. Once the test removes it, the next try moves a
/// fresh socket into place, with no connection to bring a look. The clock is
/// stopped, so the tries come as fast as every task waits.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_move_that_fails_is_tried_again() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let mut notices = Notices::new(&directories.netshim)?;
            serve(
                &directories,
                Definitions::new(None, Vec::new(), Vec::new())?,
                None,
            )?;
            notices.until("ingress.sock").await?;
            let control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            let blocking = directories.netshim.join(".netshim.sock");
            fs::create_dir(&blocking)?;
            fs::write(blocking.join("file"), "")?;
            drop(control);
            sleep(Duration::from_secs(5)).await;
            let mut seen = format!("while moves fail:\n{}", notices.so_far()?);
            fs::remove_dir_all(&blocking)?;
            sleep(Duration::from_secs(20)).await;
            writeln!(seen, "once they can succeed:\n{}", notices.so_far()?)?;
            assert_snapshot!(seen, @"
            while moves fail:
            made .netshim.sock
            once they can succeed:
            removed .netshim.sock
            made .netshim.sock
            moved away .netshim.sock
            moved in ingress.sock
            ");
            Ok(())
        })
        .await
}

/// One thing that happens to the state that decides a move.
#[derive(Clone, Copy, Debug)]
enum Event {
    /// A control connection arrives.
    Arrive,
    /// The relay closes the control connection.
    RelayCloses,
    /// The control connection ends for a header that does not read.
    BadHeader,
    /// A connection is taken while netshim holds no control connection.
    Taken,
    /// netshim moves.
    Move,
}

/// When netshim moves, over sequences of events. Each line is the state after
/// one event: whether netshim asked for the connection it holds, and whether
/// netshim then moves once every connection is settled, and while one is not.
#[test]
fn when_netshim_moves() -> Result<(), Box<dyn Error>> {
    let mut lines = String::new();
    for (name, events) in [
        ("the relay closes", &[Event::Arrive, Event::RelayCloses][..]),
        (
            "a bad header twice, then the relay starts again",
            &[
                Event::Arrive,
                Event::BadHeader,
                Event::Move,
                Event::Arrive,
                Event::BadHeader,
                Event::Taken,
                Event::Arrive,
                Event::RelayCloses,
            ][..],
        ),
        ("deliveries with no control connection", &[Event::Taken][..]),
        (
            "the relay closes a connection that a move brought",
            &[
                Event::Arrive,
                Event::RelayCloses,
                Event::Move,
                Event::Arrive,
                Event::RelayCloses,
            ][..],
        ),
    ] {
        writeln!(lines, "{name}:")?;
        let mut asking = Asking::default();
        let mut asked = false;
        let mut holding = false;
        for event in events {
            match event {
                Event::Arrive => {
                    asked = asking.arrived();
                    holding = true;
                }
                Event::RelayCloses => {
                    asking.ended(Ended::RelayClosed, asked);
                    holding = false;
                }
                Event::BadHeader => {
                    asking.ended(Ended::BadHeader, asked);
                    holding = false;
                }
                Event::Taken => asking.taken_without_control(),
                Event::Move => asking.moving(),
            }
            writeln!(
                lines,
                "  {event:?}: asked {asked}, moves {}, while one is unsettled {}",
                asking.moves(holding, true),
                asking.moves(holding, false)
            )?;
        }
    }
    assert_snapshot!(lines, @"
    the relay closes:
      Arrive: asked false, moves false, while one is unsettled false
      RelayCloses: asked false, moves true, while one is unsettled false
    a bad header twice, then the relay starts again:
      Arrive: asked false, moves false, while one is unsettled false
      BadHeader: asked false, moves true, while one is unsettled false
      Move: asked false, moves false, while one is unsettled false
      Arrive: asked true, moves false, while one is unsettled false
      BadHeader: asked true, moves false, while one is unsettled false
      Taken: asked true, moves false, while one is unsettled false
      Arrive: asked false, moves false, while one is unsettled false
      RelayCloses: asked false, moves true, while one is unsettled false
    deliveries with no control connection:
      Taken: asked false, moves true, while one is unsettled false
    the relay closes a connection that a move brought:
      Arrive: asked false, moves false, while one is unsettled false
      RelayCloses: asked false, moves true, while one is unsettled false
      Move: asked false, moves false, while one is unsettled false
      Arrive: asked true, moves false, while one is unsettled false
      RelayCloses: asked true, moves true, while one is unsettled false
    ");
    Ok(())
}

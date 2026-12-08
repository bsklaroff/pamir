use std::{
    error::Error, fmt::Write as _, net::Ipv4Addr, num::NonZeroU16,
    os::unix::net::UnixListener as StdUnixListener, time::Duration,
};

use insta::assert_snapshot;
use pamir_wire_protocol::{
    definitions::{Definitions, Listener, ListenerForm},
    frame::{NetshimOpen, RelayOpen, Version},
    socket::{FRAME_DEADLINE, write_all},
    stamp::Stamp,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UnixListener, UnixStream},
    task::LocalSet,
    time::timeout,
};

use crate::{Notices, directories, open, read_to_end, report, serve};

/// A delivery to a path listener and one to a port listener, each served by
/// the test. The relay's end writes `OpenListener` and then bytes that begin
/// with a stamp. The listener reads exactly those bytes, and its reply comes
/// back to the relay's end.
#[tokio::test(flavor = "current_thread")]
async fn a_delivery_reaches_its_listener() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let api = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let port = NonZeroU16::new(api.local_addr()?.port()).ok_or("no port")?;
            let web = UnixListener::bind(directories.run.join("web.sock"))?;
            serve(
                &directories,
                Definitions::new(
                    None,
                    vec![
                        Listener {
                            name: "web".parse()?,
                            form: ListenerForm::Path,
                        },
                        Listener {
                            name: "api".parse()?,
                            form: ListenerForm::Port(port),
                        },
                    ],
                    Vec::new(),
                )?,
                None,
            )?;
            let mut stamped = Vec::new();
            Stamp::Upstream {
                pod: "caller".parse()?,
            }
            .write(&mut stamped);
            stamped.extend_from_slice(b"to web");

            let mut relay = open(
                &directories,
                &RelayOpen::Listener {
                    listener: "web".parse()?,
                },
            )
            .await?;
            write_all(&relay, &stamped).await?;
            relay.shutdown().await?;
            let (mut program, _) = web.accept().await?;
            let mut received = Vec::new();
            program.read_to_end(&mut received).await?;
            assert_eq!(received, stamped);
            program.write_all(b"from web").await?;
            drop(program);
            let reply = read_to_end(&mut relay).await;

            let mut relay = open(
                &directories,
                &RelayOpen::Listener {
                    listener: "api".parse()?,
                },
            )
            .await?;
            write_all(&relay, b"to api").await?;
            relay.shutdown().await?;
            let (mut program, _) = api.accept().await?;
            let mut received = Vec::new();
            program.read_to_end(&mut received).await?;
            program.write_all(b"from api").await?;
            drop(program);
            let api_reply = read_to_end(&mut relay).await;

            let mut seen = String::new();
            writeln!(seen, "web replied {:?}", String::from_utf8_lossy(&reply))?;
            writeln!(seen, "api read {:?}", String::from_utf8_lossy(&received))?;
            writeln!(
                seen,
                "api replied {:?}",
                String::from_utf8_lossy(&api_reply)
            )?;
            assert_snapshot!(seen, @r#"
            web replied "from web"
            api read "to api"
            api replied "from api"
            "#);
            Ok(())
        })
        .await
}

/// A delivery netshim cannot place is closed with nothing read back: a listener
/// the definitions lack, a path listener with no file, a file where nothing
/// listens, a port where nothing listens, and a frame of another group. A
/// connection that sends nothing is closed once its frame's 15 seconds have
/// passed on the stopped clock.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_delivery_netshim_cannot_place_is_closed() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            // A port the kernel gave and took back. Nothing listens on it.
            let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await?
                .local_addr()?
                .port();
            serve(
                &directories,
                Definitions::new(
                    None,
                    vec![
                        Listener {
                            name: "web".parse()?,
                            form: ListenerForm::Path,
                        },
                        Listener {
                            name: "api".parse()?,
                            form: ListenerForm::Port(NonZeroU16::new(port).ok_or("no port")?),
                        },
                    ],
                    Vec::new(),
                )?,
                None,
            )?;
            let mut closed = String::new();
            let mut relay = open(
                &directories,
                &RelayOpen::Listener {
                    listener: "db".parse()?,
                },
            )
            .await?;
            writeln!(
                closed,
                "a listener the definitions lack: {:?}",
                read_to_end(&mut relay).await
            )?;
            let mut relay = open(
                &directories,
                &RelayOpen::Listener {
                    listener: "web".parse()?,
                },
            )
            .await?;
            writeln!(
                closed,
                "a listener with no file: {:?}",
                read_to_end(&mut relay).await
            )?;
            // A program that bound its file and died leaves the file.
            drop(StdUnixListener::bind(directories.run.join("web.sock"))?);
            let mut relay = open(
                &directories,
                &RelayOpen::Listener {
                    listener: "web".parse()?,
                },
            )
            .await?;
            writeln!(
                closed,
                "a file where nothing listens: {:?}",
                read_to_end(&mut relay).await
            )?;
            let mut relay = open(
                &directories,
                &RelayOpen::Listener {
                    listener: "api".parse()?,
                },
            )
            .await?;
            writeln!(
                closed,
                "a port where nothing listens: {:?}",
                read_to_end(&mut relay).await
            )?;

            let mut relay = UnixStream::connect(directories.netshim.join("ingress.sock")).await?;
            let mut frame = Vec::new();
            NetshimOpen::Upstream {
                upstream: "web".parse()?,
                pod: None,
            }
            .write(Version::CURRENT, &mut frame);
            write_all(&relay, &frame).await?;
            writeln!(
                closed,
                "a frame of another group: {:?}",
                read_to_end(&mut relay).await
            )?;

            let mut relay = UnixStream::connect(directories.netshim.join("ingress.sock")).await?;
            let second = Duration::from_secs(1);
            let early = timeout(FRAME_DEADLINE - second, read_to_end(&mut relay)).await;
            let late = timeout(second * 2, read_to_end(&mut relay)).await;
            writeln!(
                closed,
                "a connection that sends nothing: open a second before its deadline {}, then {late:?}",
                early.is_err(),
            )?;
            assert_snapshot!(closed, @"
            a listener the definitions lack: []
            a listener with no file: []
            a file where nothing listens: []
            a port where nothing listens: []
            a frame of another group: []
            a connection that sends nothing: open a second before its deadline true, then Ok([])
            ");
            Ok(())
        })
        .await
}

/// The test's watch is on before netshim starts, and sees `ingress.sock`
/// only as a socket moved into place, already listening: its connect at the
/// notice is taken, and the control connection it opens is answered.
#[tokio::test(flavor = "current_thread")]
async fn the_socket_is_listening_when_it_appears() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let mut notices = Notices::new(&directories.netshim)?;
            serve(
                &directories,
                Definitions::new(None, Vec::new(), Vec::new())?,
                None,
            )?;
            let seen = notices.until("ingress.sock").await?;
            let control = open(&directories, &RelayOpen::Control).await?;
            assert_snapshot!(seen, @"
            made .netshim.sock
            moved away .netshim.sock
            moved in ingress.sock
            ");
            assert_snapshot!(report(&control).await?, @"ListenersReported");
            Ok(())
        })
        .await
}

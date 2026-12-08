use std::{
    error::Error,
    fmt::Write as _,
    fs::{self, Permissions},
    mem::MaybeUninit,
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::UnixListener as StdUnixListener,
    },
    path::Path,
    time::Duration,
};

use insta::assert_snapshot;
use pamir_wire_protocol::{
    definitions::{Definitions, Listener, ListenerForm, Mode, Upstream, UpstreamShape},
    frame::{NetshimOpen, RelayControl, RelayOpen},
    socket::{FRAME_DEADLINE, read_frame, write_all},
};
use rustix::{
    fs::inotify::{self, CreateFlags, WatchFlags},
    io::Errno,
    process::{getgid, getuid},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    task::LocalSet,
    time::{Instant, sleep},
};

use crate::{Notices, directories, idle, open, report, send, serve, tree};

/// An upstream of `shape` named `name`, whose files the test's own user owns,
/// with `mode`.
fn upstream(name: &str, shape: UpstreamShape, mode: u16) -> Result<Upstream, Box<dyn Error>> {
    Ok(Upstream {
        name: name.parse()?,
        shape,
        owner: getuid().as_raw(),
        group: getgid().as_raw(),
        mode: Mode::new(mode).ok_or("not a mode")?,
    })
}

/// Opens `file` as a program in the pod does, and returns the frame the
/// relay's end reads for it, after carrying a byte each way.
async fn opened(file: &Path, egress: &UnixListener) -> Result<String, Box<dyn Error>> {
    let mut program = UnixStream::connect(file).await?;
    program.write_all(b"?").await?;
    let (mut relay, _) = egress.accept().await?;
    let (header, fields) = read_frame(
        &relay,
        NetshimOpen::header,
        Some(Instant::now() + FRAME_DEADLINE),
    )
    .await?;
    let frame = header.fields(fields.as_slice())?;
    let mut toward_relay = [0];
    relay.read_exact(&mut toward_relay).await?;
    relay.write_all(b"!").await?;
    let mut toward_program = [0];
    program.read_exact(&mut toward_program).await?;
    Ok(format!(
        "{frame:?} carried {:?} and {:?}",
        char::from(toward_relay[0]),
        char::from(toward_program[0])
    ))
}

/// A file at start, a file for one pod, and a directory: each appears when it
/// should, with the mode its definition gives, and a connection to each opens
/// with its frame and is carried. netshim binds as root, and root writes a
/// directory whatever its mode. The test's user is not root, so once the test
/// has read the directory's mode it lets its own user write there.
#[tokio::test(flavor = "current_thread")]
async fn an_upstream_is_a_file_a_program_opens() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let egress = UnixListener::bind(directories.netshim.join("egress.sock"))?;
            serve(
                &directories,
                Definitions::new(
                    None,
                    Vec::new(),
                    vec![
                        upstream("registry", UpstreamShape::FileAtStart, 0o600)?,
                        upstream("db", UpstreamShape::File, 0o660)?,
                        upstream("peers", UpstreamShape::Directory, 0o640)?,
                    ],
                )?,
                None,
            )?;
            let mut seen = format!("at start:\n{}\n", tree(&directories.run)?);
            let peers = directories.run.join("peers");
            fs::set_permissions(&peers, Permissions::from_mode(0o750))?;
            let mut notices = Notices::new(&directories.run)?;
            let mut peers_notices = Notices::new(&peers)?;

            let control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            for message in [
                RelayControl::UpstreamPodsBegin {
                    upstream: "db".parse()?,
                },
                RelayControl::UpstreamPodAdd {
                    upstream: "db".parse()?,
                    pod: "store".parse()?,
                },
                RelayControl::UpstreamPodsEnd {
                    upstream: "db".parse()?,
                },
                RelayControl::UpstreamPodAdd {
                    upstream: "peers".parse()?,
                    pod: "first".parse()?,
                },
            ] {
                send(&control, &message).await?;
            }
            notices.until("db.sock").await?;
            peers_notices.until("first.sock").await?;
            writeln!(seen, "named:\n{}\n", tree(&directories.run)?)?;
            for file in ["registry.sock", "db.sock", "peers/first.sock"] {
                writeln!(seen, "{file}: {}", opened(&directories.run.join(file), &egress).await?)?;
            }
            assert_snapshot!(seen, @r#"
            at start:
            700 directory .netshim
            550 directory peers
            600 socket registry.sock
            named:
            700 directory .netshim
            660 socket db.sock
            750 directory peers
            640 socket peers/first.sock
            600 socket registry.sock

            registry.sock: Upstream { upstream: SocketName("registry"), pod: None } carried '?' and '!'
            db.sock: Upstream { upstream: SocketName("db"), pod: None } carried '?' and '!'
            peers/first.sock: Upstream { upstream: SocketName("peers"), pod: Some(PodName("first")) } carried '?' and '!'
            "#);
            Ok(())
        })
        .await
}

/// A new whole list that names the files keeps them: the test's watch would see
/// a file that went and came back. A whole list that does not name a file
/// removes it at its end, and a pod removed by name loses its file at once. A
/// list cut off by the connection's end removes nothing.
#[tokio::test(flavor = "current_thread")]
async fn a_whole_list_removes_what_it_does_not_name() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            serve(
                &directories,
                Definitions::new(
                    None,
                    Vec::new(),
                    vec![upstream("peers", UpstreamShape::Directory, 0o600)?],
                )?,
                None,
            )?;
            let peers = directories.run.join("peers");
            fs::set_permissions(&peers, Permissions::from_mode(0o700))?;
            let mut notices = Notices::new(&peers)?;
            let list = |pods: &[&str]| -> Result<Vec<RelayControl>, Box<dyn Error>> {
                let upstream = "peers".parse()?;
                let mut list = vec![RelayControl::UpstreamPodsBegin {
                    upstream: "peers".parse()?,
                }];
                for pod in pods {
                    list.push(RelayControl::UpstreamPodAdd {
                        upstream: "peers".parse()?,
                        pod: pod.parse()?,
                    });
                }
                list.push(RelayControl::UpstreamPodsEnd { upstream });
                Ok(list)
            };
            let marker = |pod: &str| -> Result<RelayControl, Box<dyn Error>> {
                Ok(RelayControl::UpstreamPodAdd {
                    upstream: "peers".parse()?,
                    pod: pod.parse()?,
                })
            };

            let control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            for message in list(&["first", "second"])? {
                send(&control, &message).await?;
            }
            let mut seen = format!("first list:\n{}", notices.until("second.sock").await?);
            for message in list(&["first", "second", "third"])? {
                send(&control, &message).await?;
            }
            writeln!(
                seen,
                "the same, and one more:\n{}",
                notices.until("third.sock").await?
            )?;
            for message in list(&["first", "third"])? {
                send(&control, &message).await?;
            }
            writeln!(
                seen,
                "without the second:\n{}",
                notices.until("second.sock").await?
            )?;
            send(
                &control,
                &RelayControl::UpstreamPodRemove {
                    upstream: "peers".parse()?,
                    pod: "first".parse()?,
                },
            )
            .await?;
            writeln!(
                seen,
                "the first removed by name:\n{}",
                notices.until("first.sock").await?
            )?;

            let control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            send(
                &control,
                &RelayControl::UpstreamPodsBegin {
                    upstream: "peers".parse()?,
                },
            )
            .await?;
            send(&control, &marker("fifth")?).await?;
            writeln!(
                seen,
                "a list begun:\n{}",
                notices.until("fifth.sock").await?
            )?;
            drop(control);
            let control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            send(&control, &marker("sixth")?).await?;
            writeln!(seen, "and cut off:\n{}", notices.until("sixth.sock").await?)?;
            assert_snapshot!(seen, @"
            first list:
            moved in first.sock
            moved in second.sock
            the same, and one more:
            moved in third.sock

            without the second:
            removed second.sock

            the first removed by name:
            removed first.sock

            a list begun:
            moved in fifth.sock

            and cut off:
            moved in sixth.sock
            ");
            Ok(())
        })
        .await
}

/// A pod that a list's end drops, and that the relay names again at once,
/// keeps its file. netshim removes a dropped file in a task of its own, after
/// the new one is bound at the same path, and removes only the file it bound.
/// The clock is stopped, so the test reads the files once every task waits.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_pod_named_again_at_once_keeps_its_file() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            serve(
                &directories,
                Definitions::new(
                    None,
                    Vec::new(),
                    vec![upstream("peers", UpstreamShape::Directory, 0o600)?],
                )?,
                None,
            )?;
            let peers = directories.run.join("peers");
            fs::set_permissions(&peers, Permissions::from_mode(0o700))?;
            let mut notices = Notices::new(&peers)?;
            let control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            for pod in ["first", "second"] {
                send(
                    &control,
                    &RelayControl::UpstreamPodAdd {
                        upstream: "peers".parse()?,
                        pod: pod.parse()?,
                    },
                )
                .await?;
            }
            let mut seen = format!("two pods named:\n{}", notices.until("second.sock").await?);
            for message in [
                RelayControl::UpstreamPodsBegin {
                    upstream: "peers".parse()?,
                },
                RelayControl::UpstreamPodAdd {
                    upstream: "peers".parse()?,
                    pod: "first".parse()?,
                },
                RelayControl::UpstreamPodsEnd {
                    upstream: "peers".parse()?,
                },
                RelayControl::UpstreamPodAdd {
                    upstream: "peers".parse()?,
                    pod: "second".parse()?,
                },
            ] {
                send(&control, &message).await?;
            }
            idle().await;
            writeln!(
                seen,
                "the second dropped and named again:\n{}{}",
                notices.so_far()?,
                tree(&peers)?
            )?;
            assert_snapshot!(seen, @"
            two pods named:
            moved in first.sock
            moved in second.sock
            the second dropped and named again:
            moved in second.sock
            600 socket first.sock
            600 socket second.sock
            ");
            Ok(())
        })
        .await
}

/// An upstream that is one file keeps it while the relay names at least one
/// pod for it. A pod removed leaves the file while another is named, and the
/// last pod removed takes the file with it. A remove and an empty whole list
/// for a file at start change nothing.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn an_upstream_that_is_one_file_goes_with_its_last_pod() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            serve(
                &directories,
                Definitions::new(
                    None,
                    Vec::new(),
                    vec![
                        upstream("registry", UpstreamShape::FileAtStart, 0o600)?,
                        upstream("db", UpstreamShape::File, 0o600)?,
                    ],
                )?,
                None,
            )?;
            let mut notices = Notices::new(&directories.run)?;
            let control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            for pod in ["first", "second"] {
                send(
                    &control,
                    &RelayControl::UpstreamPodAdd {
                        upstream: "db".parse()?,
                        pod: pod.parse()?,
                    },
                )
                .await?;
            }
            let mut seen = format!("two pods named:\n{}", notices.until("db.sock").await?);
            send(
                &control,
                &RelayControl::UpstreamPodRemove {
                    upstream: "db".parse()?,
                    pod: "first".parse()?,
                },
            )
            .await?;
            send(
                &control,
                &RelayControl::UpstreamPodRemove {
                    upstream: "registry".parse()?,
                    pod: "first".parse()?,
                },
            )
            .await?;
            send(
                &control,
                &RelayControl::UpstreamPodsBegin {
                    upstream: "registry".parse()?,
                },
            )
            .await?;
            send(
                &control,
                &RelayControl::UpstreamPodsEnd {
                    upstream: "registry".parse()?,
                },
            )
            .await?;
            idle().await;
            writeln!(
                seen,
                "one removed, and the file at start removed and listed empty:\n{}{}",
                notices.so_far()?,
                tree(&directories.run)?
            )?;
            send(
                &control,
                &RelayControl::UpstreamPodRemove {
                    upstream: "db".parse()?,
                    pod: "second".parse()?,
                },
            )
            .await?;
            writeln!(
                seen,
                "\nthe last removed:\n{}",
                notices.until("db.sock").await?
            )?;
            assert_snapshot!(seen, @"
            two pods named:
            moved in db.sock
            one removed, and the file at start removed and listed empty:
            700 directory .netshim
            600 socket db.sock
            600 socket registry.sock

            the last removed:
            removed db.sock
            ");
            Ok(())
        })
        .await
}

/// A file that cannot be bound when the relay names its pod is tried again
/// until it is there, with nothing more from the relay. A file is tried once
/// as it becomes wanted: a pod named again makes no try, and neither does a
/// second pod for an upstream's one file. A file still missing is left to the
/// timer. Each try binds a socket in the staging directory, so the test counts
/// them there. Directories the test makes at the files' names first make every
/// try fail. The files of an upstream whose directory the test removes are all
/// bound once it is back. The clock is stopped, so the tries come as fast as
/// every task waits.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_file_that_cannot_be_bound_is_tried_again() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            serve(
                &directories,
                Definitions::new(
                    None,
                    Vec::new(),
                    vec![
                        upstream("db", UpstreamShape::File, 0o600)?,
                        upstream("others", UpstreamShape::Directory, 0o600)?,
                        upstream("peers", UpstreamShape::Directory, 0o600)?,
                    ],
                )?,
                None,
            )?;
            let peers = directories.run.join("peers");
            fs::set_permissions(&peers, Permissions::from_mode(0o700))?;
            let others = directories.run.join("others");
            fs::remove_dir(&others)?;
            let blocking = [
                directories.run.join("db.sock"),
                peers.join("first.sock"),
                peers.join("second.sock"),
            ];
            for directory in &blocking {
                fs::create_dir(directory)?;
            }
            let mut tries = Notices::new(&directories.run.join(".netshim"))?;
            let mut notices = Notices::new(&directories.run)?;
            let mut pods = Notices::new(&peers)?;
            let control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            for pod in ["store", "store", "cache"] {
                send(
                    &control,
                    &RelayControl::UpstreamPodAdd {
                        upstream: "db".parse()?,
                        pod: pod.parse()?,
                    },
                )
                .await?;
            }
            for pod in ["first", "first", "second", "third"] {
                send(
                    &control,
                    &RelayControl::UpstreamPodAdd {
                        upstream: "peers".parse()?,
                        pod: pod.parse()?,
                    },
                )
                .await?;
            }
            pods.until("third.sock").await?;
            let mut seen = format!("four files wanted, one try each:\n{}", tries.so_far()?);
            for pod in ["one", "two"] {
                send(
                    &control,
                    &RelayControl::UpstreamPodAdd {
                        upstream: "others".parse()?,
                        pod: pod.parse()?,
                    },
                )
                .await?;
            }
            sleep(Duration::from_secs(5)).await;
            writeln!(
                seen,
                "while binds fail:\n{}{}",
                notices.so_far()?,
                pods.so_far()?
            )?;
            for directory in &blocking {
                fs::remove_dir(directory)?;
            }
            fs::create_dir(&others)?;
            sleep(Duration::from_secs(20)).await;
            writeln!(
                seen,
                "once they can succeed:\n{}{}{}",
                notices.so_far()?,
                pods.so_far()?,
                tree(&others)?
            )?;
            assert_snapshot!(seen, @"
            four files wanted, one try each:
            made .netshim.sock
            removed .netshim.sock
            made .netshim.sock
            removed .netshim.sock
            made .netshim.sock
            removed .netshim.sock
            made .netshim.sock
            moved away .netshim.sock
            while binds fail:

            once they can succeed:
            removed db.sock
            made others
            moved in db.sock
            removed first.sock
            removed second.sock
            moved in first.sock
            moved in second.sock
            600 socket one.sock
            600 socket two.sock
            ");
            Ok(())
        })
        .await
}

/// A retry ends once nothing is left to bind, even where the staging
/// directory is broken. The test breaks it by its mode, names a pod whose
/// file then cannot be bound, and removes the pod. netshim then opens nothing
/// more. A try that fails at the staging directory makes no socket, so the
/// test watches the directory for opens. The kernel folds opens not yet read
/// into one, so the test can tell none from some, and no more. The clock is
/// stopped, so ten minutes pass as soon as every task waits.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_retry_ends_once_nothing_is_left_to_bind() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            serve(
                &directories,
                Definitions::new(
                    None,
                    Vec::new(),
                    vec![upstream("peers", UpstreamShape::Directory, 0o600)?],
                )?,
                None,
            )?;
            fs::set_permissions(directories.run.join("peers"), Permissions::from_mode(0o700))?;
            let staging = directories.run.join(".netshim");
            fs::set_permissions(&staging, Permissions::from_mode(0o755))?;
            let control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            for message in [
                RelayControl::UpstreamPodAdd {
                    upstream: "peers".parse()?,
                    pod: "first".parse()?,
                },
                RelayControl::UpstreamPodRemove {
                    upstream: "peers".parse()?,
                    pod: "first".parse()?,
                },
            ] {
                send(&control, &message).await?;
            }
            idle().await;
            let opens = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
            inotify::add_watch(&opens, &staging, WatchFlags::OPEN)?;
            sleep(Duration::from_secs(600)).await;
            let mut buffer = [MaybeUninit::uninit(); 256];
            let opened = match inotify::Reader::new(&opens, &mut buffer).next() {
                Ok(_) => true,
                Err(Errno::AGAIN) => false,
                Err(error) => return Err(error.into()),
            };
            assert_snapshot!(format!("opened .netshim with nothing to bind: {opened}"), @"opened .netshim with nothing to bind: false");
            Ok(())
        })
        .await
}

/// Messages netshim cannot use bind nothing: an upstream the definitions
/// lack, an upstream whose file is there from the start, and a pod's name
/// that does not read. The connection is kept, and the next message is
/// applied.
#[tokio::test(flavor = "current_thread")]
async fn a_message_netshim_cannot_use_binds_nothing() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            serve(
                &directories,
                Definitions::new(
                    None,
                    Vec::new(),
                    vec![
                        upstream("registry", UpstreamShape::FileAtStart, 0o600)?,
                        upstream("db", UpstreamShape::File, 0o600)?,
                    ],
                )?,
                None,
            )?;
            let mut notices = Notices::new(&directories.run)?;
            let control = open(&directories, &RelayOpen::Control).await?;
            report(&control).await?;
            send(
                &control,
                &RelayControl::UpstreamPodAdd {
                    upstream: "ghost".parse()?,
                    pod: "store".parse()?,
                },
            )
            .await?;
            send(
                &control,
                &RelayControl::UpstreamPodAdd {
                    upstream: "registry".parse()?,
                    pod: "store".parse()?,
                },
            )
            .await?;
            // `UpstreamPodAdd` for `db` and a pod named `Bad/Pod`.
            let mut unread = vec![1, 0x21, 0, 11, 2];
            unread.extend_from_slice(b"db");
            unread.push(7);
            unread.extend_from_slice(b"Bad/Pod");
            write_all(&control, &unread).await?;
            send(
                &control,
                &RelayControl::UpstreamPodAdd {
                    upstream: "db".parse()?,
                    pod: "store".parse()?,
                },
            )
            .await?;
            let seen = notices.until("db.sock").await?;
            assert_snapshot!(seen, @"moved in db.sock");
            assert_snapshot!(tree(&directories.run)?, @"
            700 directory .netshim
            600 socket db.sock
            600 socket registry.sock
            ");
            Ok(())
        })
        .await
}

/// A netshim started again finds an earlier netshim's files: an upstream's
/// file, a file in an upstream's directory, and a socket left in its staging
/// directory. These go. A program's own listener stays, and is reported.
#[tokio::test(flavor = "current_thread")]
async fn a_netshim_started_again_clears_what_was_left() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let run = &directories.run;
            fs::create_dir(run.join("peers"))?;
            drop(StdUnixListener::bind(run.join("peers/store.sock"))?);
            drop(StdUnixListener::bind(run.join("db.sock"))?);
            fs::create_dir(run.join(".netshim"))?;
            drop(StdUnixListener::bind(run.join(".netshim/.netshim.sock"))?);
            let _web = UnixListener::bind(run.join("web.sock"))?;
            fs::set_permissions(run.join("web.sock"), Permissions::from_mode(0o600))?;
            serve(
                &directories,
                Definitions::new(
                    None,
                    vec![Listener {
                        name: "web".parse()?,
                        form: ListenerForm::Path,
                    }],
                    vec![
                        upstream("db", UpstreamShape::File, 0o600)?,
                        upstream("peers", UpstreamShape::Directory, 0o600)?,
                    ],
                )?,
                None,
            )?;
            let peers = fs::metadata(run.join("peers"))?;
            assert_eq!(peers.uid(), getuid().as_raw());
            let control = open(&directories, &RelayOpen::Control).await?;
            assert_snapshot!(tree(run)?, @"
            700 directory .netshim
            500 directory peers
            600 socket web.sock
            ");
            assert_snapshot!(report(&control).await?, @r#"
            ListenerBound { listener: SocketName("web") }
            ListenersReported
            "#);
            Ok(())
        })
        .await
}

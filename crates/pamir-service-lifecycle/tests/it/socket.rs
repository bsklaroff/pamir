//! pamird's end of a socket that its services dial, and a service's.

use std::{
    cell::RefCell,
    error::Error,
    fmt::Write as _,
    fs::{self, metadata},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::{UnixDatagram, UnixListener as Stale},
    },
    rc::Rc,
    time::Duration,
};

use insta::assert_snapshot;
use pamir_service_lifecycle::{
    LogLimit,
    socket::{Dialed, Dialer, Placed, accept, bind, hold_one},
};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    select,
    task::{LocalSet, spawn_local, yield_now},
    time::{Instant, advance, pause, timeout},
};

/// A socket is bound with its mode and group over the stale ones a stopped
/// service leaves, at its name and at the name it is bound under first. A
/// watch for it tells of a name moved into place, and of no other: not of the
/// name it is bound under, nor of its removal, nor of another file moved in
/// beside it, and at the first look only where it is there. A group that the
/// service is not in is refused to all but root, so a socket never keeps the
/// service's own group in place of the one asked for.
#[tokio::test(flavor = "current_thread")]
async fn moves_a_socket_into_place() -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("api.sock");
    let group = metadata(directory.path())?.gid();
    let mut seen = String::new();
    let mut placed = Placed::new(&path)?;
    let quiet = async |placed: &mut Placed| {
        select! {
            biased;
            _ = placed.next() => "placed",
            () = async {
                for _ in 0..20 {
                    yield_now().await;
                }
            } => "not placed",
        }
    };
    writeln!(seen, "nothing there: {}", quiet(&mut placed).await)?;
    let making = directory.path().join("api.sock.new");
    drop(Stale::bind(&making)?);
    writeln!(seen, "another name bound: {}", quiet(&mut placed).await)?;
    let listener = bind(&path, 0o660, Some(group))?;
    placed.next().await?;
    let bound = metadata(&path)?;
    writeln!(
        seen,
        "bound: mode {:o}, its group {}, the other name left: {}",
        bound.permissions().mode() & 0o7777,
        bound.gid() == group,
        making.exists()
    )?;
    let beside = directory.path().join("beside");
    fs::write(&beside, "")?;
    fs::rename(&beside, directory.path().join("other.sock"))?;
    writeln!(seen, "another file moved in: {}", quiet(&mut placed).await)?;
    let other = group + 1;
    let given = match bind(&directory.path().join("group.sock"), 0o660, Some(other)) {
        Ok(_) => metadata(directory.path().join("group.sock"))?.gid() == other,
        Err(_) => true,
    };
    writeln!(seen, "another group: given or refused {given}")?;
    writeln!(seen, "and its socket: {}", quiet(&mut placed).await)?;
    drop(listener);
    let _again = bind(&path, 0o600, Some(group))?;
    placed.next().await?;
    writeln!(
        seen,
        "bound over a stale one: mode {:o}",
        metadata(&path)?.permissions().mode() & 0o7777
    )?;
    fs::remove_file(&path)?;
    writeln!(seen, "removed: {}", quiet(&mut placed).await)?;
    let there = tempdir()?;
    let path = there.path().join("api.sock");
    let bound = bind(&path, 0o600, Some(group))?;
    let mut placed = Placed::new(&path)?;
    placed.next().await?;
    writeln!(seen, "there before the watch: placed")?;
    // A bound socket keeps its directory from being freed, and so from being
    // reported gone.
    drop(bound);
    there.close()?;
    writeln!(
        seen,
        "its directory gone: {:?}",
        placed.next().await.map_err(|error| error.kind())
    )?;
    assert_snapshot!(seen, @"
    nothing there: not placed
    another name bound: not placed
    bound: mode 660, its group true, the other name left: false
    another file moved in: not placed
    another group: given or refused true
    and its socket: not placed
    bound over a stale one: mode 600
    removed: not placed
    there before the watch: placed
    its directory gone: Err(NotFound)
    ");
    Ok(())
}

/// A listener holds one connection at a time: another ends the one before it,
/// and it goes on after one that its peer closed.
#[tokio::test(flavor = "current_thread")]
async fn holds_one_connection() -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("api.sock");
    let listener = bind(&path, 0o600, None)?;
    let seen = Rc::new(RefCell::new(Vec::new()));
    let served = LocalSet::new();
    served
        .run_until(async {
            let told = Rc::clone(&seen);
            let mut number = 0;
            let holding = spawn_local(hold_one(listener, move |mut connection| {
                number += 1;
                let (number, told) = (number, Rc::clone(&told));
                async move {
                    let _ = connection.write_all(&[number]).await;
                    let read = connection.read(&mut [0]).await;
                    told.borrow_mut().push(format!("{number} ended: {read:?}"));
                }
            }));
            let mut first = UnixStream::connect(&path).await?;
            let mut byte = [0];
            first.read_exact(&mut byte).await?;
            let mut second = UnixStream::connect(&path).await?;
            second.read_exact(&mut byte).await?;
            let closed = first.read(&mut byte).await?;
            seen.borrow_mut()
                .push(format!("the first closed, for the second: {}", closed == 0));
            drop(second);
            while seen.borrow().len() < 2 {
                yield_now().await;
            }
            let mut third = UnixStream::connect(&path).await?;
            third.read_exact(&mut byte).await?;
            seen.borrow_mut().push(format!("then {}", byte[0]));
            holding.abort();
            Ok::<(), Box<dyn Error>>(())
        })
        .await?;
    assert_snapshot!(seen.borrow().join("\n"), @"
    the first closed, for the second: true
    2 ended: Ok(0)
    then 3
    ");
    Ok(())
}

/// A dial that fails in a way that no move of the socket would mend is made
/// again after a wait that doubles: 1 s after the first, and 2 s after the
/// second. Here another kind of socket is at the path. A socket bound in its
/// place, and not moved there, is found by the wait alone. tokio's clock is
/// paused, so a wait takes no time.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn dials_again_after_an_unexpected_error() -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("api.sock");
    let other = UnixDatagram::bind(&path)?;
    let began = Instant::now();
    let mut dialer = Dialer::new(&path)?;
    let dialed = timeout(Duration::from_secs(2), dialer.next()).await;
    assert!(dialed.is_err(), "nothing listens there");
    drop(other);
    fs::remove_file(&path)?;
    // The dialer sees that the path is empty before anything is bound there.
    select! {
        biased;
        _ = dialer.next() => return Err("a dial was made before its time".into()),
        () = async {
            for _ in 0..20 {
                yield_now().await;
            }
        } => {}
    }
    let _listener = Stale::bind(&path)?;
    let dialed = timeout(Duration::from_secs(3600), dialer.next()).await??;
    let dialed = match dialed {
        Dialed::Connected(_) => "connected",
        Dialed::Absent => "absent",
    };
    assert_eq!((dialed, began.elapsed().as_secs()), ("connected", 3));
    Ok(())
}

/// A dial that the socket's mode refuses is not made again until the socket is
/// moved into place, since no wait would change the mode. Root is refused
/// nothing, so for root the first dial connects. tokio's clock is paused, so an
/// hour takes no time.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn waits_for_a_socket_it_may_open() -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("api.sock");
    let _closed = bind(&path, 0, None)?;
    let mut dialer = Dialer::new(&path)?;
    match dialer.next().await? {
        Dialed::Absent => {}
        Dialed::Connected(_) => return Ok(()),
    }
    let waited = timeout(Duration::from_secs(3600), dialer.next()).await;
    assert!(waited.is_err(), "it was dialed again");
    let _open = bind(&path, 0o600, None)?;
    match dialer.next().await? {
        Dialed::Connected(_) => Ok(()),
        Dialed::Absent => Err("the socket moved into place was not dialed".into()),
    }
}

/// A service dials at its start, when the socket is moved into place, and when
/// it says that its connection ended: at once the first time, and then after a
/// wait that doubles while no connection lasts. A socket moved into place
/// starts the waits over, since its peer has started. While nothing listens it
/// makes no dial until the socket is moved, though a dead peer's socket is
/// there. tokio's clock is paused, so the runtime moves it to a wait's end once
/// nothing else is ready.
#[tokio::test(flavor = "current_thread")]
async fn dials_again_when_it_is_due() -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("api.sock");
    let group = metadata(directory.path())?.gid();
    pause();
    let mut seen = String::new();
    let mut dialer = Dialer::new(&path)?;
    let dialed = |dialed: Dialed| match dialed {
        Dialed::Connected(_) => "connected",
        Dialed::Absent => "absent",
    };
    writeln!(seen, "no socket: {}", dialed(dialer.next().await?))?;
    let listener = bind(&path, 0o600, Some(group))?;
    writeln!(seen, "moved into place: {}", dialed(dialer.next().await?))?;
    let began = Instant::now();
    for _ in 0..4 {
        dialer.ended();
        let again = dialed(dialer.next().await?);
        writeln!(
            seen,
            "ended: {again} after {} s in all",
            began.elapsed().as_secs()
        )?;
    }
    let mut logged = LogLimit::new();
    for _ in 0..5 {
        accept(&listener, &mut logged).await;
    }
    advance(Duration::from_secs(61)).await;
    let began = Instant::now();
    dialer.ended();
    let again = dialed(dialer.next().await?);
    writeln!(
        seen,
        "ended, having lasted: {again} after {} s",
        began.elapsed().as_secs()
    )?;
    drop(listener);
    dialer.ended();
    let again = dialed(dialer.next().await?);
    writeln!(seen, "a dead peer's socket: {again}")?;
    // Nothing but the move wakes it, however long that takes.
    let waited = timeout(Duration::from_secs(3600), dialer.next()).await;
    writeln!(
        seen,
        "an hour on: {}",
        waited.map_or("no dial", |_| "a dial")
    )?;
    let _listener = bind(&path, 0o600, Some(group))?;
    writeln!(seen, "moved again: {}", dialed(dialer.next().await?))?;
    let began = Instant::now();
    for _ in 0..2 {
        dialer.ended();
        let again = dialed(dialer.next().await?);
        writeln!(
            seen,
            "ended: {again} after {} s in all",
            began.elapsed().as_secs()
        )?;
    }
    assert_snapshot!(seen, @"
    no socket: absent
    moved into place: connected
    ended: connected after 0 s in all
    ended: connected after 1 s in all
    ended: connected after 3 s in all
    ended: connected after 7 s in all
    ended, having lasted: connected after 0 s
    a dead peer's socket: absent
    an hour on: no dial
    moved again: connected
    ended: connected after 0 s in all
    ended: connected after 1 s in all
    ");
    Ok(())
}

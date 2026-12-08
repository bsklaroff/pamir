use std::{error::Error, fmt::Write as _, future::Future, io, os::fd::AsFd, time::Duration};

use insta::assert_snapshot;
use pamir_wire_protocol::{
    carry::{Connection, End, Ended, HALF_CLOSED_DEADLINE, Said, Step, step},
    pool::{Pool, PoolSettings},
    socket::{Stream, wait},
};
use rustix::{
    io::ioctl_fionread,
    net::{SendFlags, Shutdown, send, shutdown},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Interest},
    join,
    net::UnixStream,
    select,
    task::{LocalSet, spawn_local, yield_now},
    time::{Instant, sleep, timeout, timeout_at},
};

use crate::tcp_pair;

/// A pool as netshim keeps one.
fn pool() -> Pool {
    Pool::new(PoolSettings {
        pipe_size: None,
        close_spare_when_idle: true,
    })
}

/// The bytes a test sends: a pattern of its own for each `seed`, so a byte
/// that went astray or came twice shows.
fn pattern(seed: u8, length: usize) -> Vec<u8> {
    (0..length)
        .map(|index| u8::try_from((index * 31 + usize::from(seed)) % 251).unwrap_or(0))
        .collect()
}

/// Reads until the end or an error, a small read at a time with a turn of the
/// loop between each where `slowly`, and returns what was read: a reset
/// after a reply leaves the reply read.
async fn read_until_ended(stream: &mut (impl AsyncRead + Unpin), slowly: bool) -> Vec<u8> {
    let mut read = Vec::new();
    let mut buffer = vec![0; if slowly { 512 } else { 64 * 1024 }];
    while let Ok(count) = stream.read(&mut buffer).await
        && count > 0
    {
        read.extend_from_slice(buffer.get(..count).unwrap_or_default());
        if slowly {
            yield_now().await;
        }
    }
    read
}

/// Waits until `stream` holds bytes unread. A wait for readiness alone may end
/// with nothing there.
async fn until_unread(stream: &impl Stream) -> io::Result<()> {
    while ioctl_fionread(stream)? == 0 {
        wait(stream, Interest::READABLE).await?;
    }
    Ok(())
}

/// Several connections on one pool, each with a pattern of its own each way,
/// some read slowly and some closed half way: every byte that arrives came
/// from its own sender, in order, and the pool ends with nothing lent.
#[tokio::test]
async fn bytes_arrive_whole_and_in_order() -> Result<(), Box<dyn Error>> {
    let pool = pool();
    LocalSet::new()
        .run_until(async {
            let mut tasks = Vec::new();
            for seed in 0..12 {
                let (mut caller, near) = UnixStream::pair()?;
                let (far, mut callee) = UnixStream::pair()?;
                let carried = spawn_local(Connection::new(near, far).carry(pool.clone()));
                let slowly = seed % 3 == 0;
                let half = seed % 5 == 0;
                tasks.push(spawn_local(async move {
                    let outward = pattern(seed, 1024 * 1024);
                    let inward = pattern(seed + 100, 256 * 1024);
                    let sent = if half {
                        outward.get(..outward.len() / 2).unwrap_or_default()
                    } else {
                        &outward
                    };
                    let (mut caller_read, mut caller_write) = caller.split();
                    let (mut callee_read, mut callee_write) = callee.split();
                    let (written, read_out, answered, read_in) = join!(
                        async {
                            caller_write.write_all(sent).await?;
                            caller_write.shutdown().await
                        },
                        read_until_ended(&mut callee_read, slowly),
                        async {
                            callee_write.write_all(&inward).await?;
                            callee_write.shutdown().await
                        },
                        read_until_ended(&mut caller_read, slowly),
                    );
                    written?;
                    answered?;
                    io::Result::Ok(read_out == sent && read_in == inward)
                }));
                tasks.push(spawn_local(async move {
                    let ended = carried.await.map_err(io::Error::other)?;
                    io::Result::Ok(ended.how == End::Finished)
                }));
            }
            for task in tasks {
                assert!(task.await.map_err(io::Error::other)??);
            }
            io::Result::Ok(())
        })
        .await?;
    assert_eq!(pool.counts().pipes_holding_bytes, 0);
    assert_eq!(pool.counts().connections, 0);
    assert!(
        !pool.counts().spare,
        "netshim's pool closes its spare when idle"
    );
    Ok(())
}

/// An end of file from one side closes the other side for writing, and the
/// other direction carries on.
#[tokio::test]
async fn an_end_of_file_closes_one_direction() -> Result<(), Box<dyn Error>> {
    let pool = pool();
    let (mut caller, near) = UnixStream::pair()?;
    let (far, mut callee) = UnixStream::pair()?;
    let (ended, outcome) = join!(Connection::new(near, far).carry(pool.clone()), async {
        caller.write_all(b"question").await?;
        caller.shutdown().await?;
        let mut asked = Vec::new();
        callee.read_to_end(&mut asked).await?;
        callee.write_all(b"answer after the question ended").await?;
        callee.shutdown().await?;
        let mut answered = Vec::new();
        caller.read_to_end(&mut answered).await?;
        io::Result::Ok((asked, answered))
    });
    let (asked, answered) = outcome?;
    assert_eq!(asked, b"question");
    assert_eq!(answered, b"answer after the question ended");
    assert_eq!(ended.how, End::Finished);
    assert_eq!((ended.near_to_far, ended.far_to_near), (8, 31));
    Ok(())
}

/// The far end takes no more bytes, and still has a reply to send. The write
/// toward it fails before the reply exists, and that ends its own direction
/// alone, so the reply sent after the failure still reaches the caller. The
/// clock is stopped, so the reply is sent only once every task waits, after
/// the carrier's failed write.
#[tokio::test(start_paused = true)]
async fn a_reply_survives_a_failed_write() -> Result<(), Box<dyn Error>> {
    let pool = pool();
    let (mut caller, near) = UnixStream::pair()?;
    let (far, mut callee) = UnixStream::pair()?;
    let (ended, reply) = join!(Connection::new(near, far).carry(pool.clone()), async {
        shutdown(&callee, Shutdown::Read)?;
        caller.write_all(b"refused").await?;
        sleep(Duration::from_secs(1)).await;
        callee.write_all(b"the reply").await?;
        drop(callee);
        io::Result::Ok(read_until_ended(&mut caller, false).await)
    });
    assert_eq!(reply?, b"the reply");
    assert_eq!(ended.far_to_near, 9);
    Ok(())
}

/// On loopback TCP, the far end writes a reply and closes with bytes it never
/// read. The reply reaches the caller before the reset that the close sends,
/// and the write toward the far end then fails.
async fn a_reply_written_before_a_reset_is_read_before_it<
    S: Stream + AsyncRead + AsyncWrite + Unpin,
>(
    (mut caller, near): (S, S),
    (far, mut callee): (S, S),
) -> Result<(), Box<dyn Error>> {
    let pool = pool();
    let (ended, reply) = join!(Connection::new(near, far).carry(pool.clone()), async {
        caller.write_all(&pattern(1, 100)).await?;
        until_unread(&callee).await?;
        callee.write_all(b"the reply").await?;
        drop(callee);
        let _refused = caller.write_all(&pattern(2, 4 * 1024 * 1024)).await;
        io::Result::Ok(read_until_ended(&mut caller, false).await)
    });
    assert_eq!(reply?, b"the reply");
    assert_eq!(ended.far_to_near, 9);
    Ok(())
}

#[tokio::test]
async fn a_reply_written_before_a_reset_is_read_before_it_on_loopback_tcp()
-> Result<(), Box<dyn Error>> {
    a_reply_written_before_a_reset_is_read_before_it(tcp_pair().await?, tcp_pair().await?).await
}

/// A TCP sender sends an urgent byte in the middle of its stream. `splice`
/// stops at the urgent mark and never steps over it, saying that nothing
/// waits while the sender stays open, and that the stream has ended once it
/// closes. The urgent byte is dropped, as a plain read drops it, and every
/// byte after it is carried. The receiver reads the bytes after the first
/// mark while the sender is still open. A second urgent byte is the last byte
/// for a while, and the bytes sent after it are carried too.
#[tokio::test]
async fn an_urgent_byte_is_dropped_and_the_rest_carried() -> Result<(), Box<dyn Error>> {
    let pool = pool();
    let (mut caller, near) = tcp_pair().await?;
    let (far, mut callee) = UnixStream::pair()?;
    let (ended, carried) = join!(Connection::new(near, far).carry(pool.clone()), async {
        caller.write_all(b"before ").await?;
        send(&caller, b"!", SendFlags::OOB)?;
        caller.write_all(b"after").await?;
        let mut open = [0; 12];
        callee.read_exact(&mut open).await?;
        send(&caller, b"?", SendFlags::OOB)?;
        yield_now().await;
        caller.write_all(b" more").await?;
        let mut later = [0; 5];
        callee.read_exact(&mut later).await?;
        caller.shutdown().await?;
        let rest = read_until_ended(&mut callee, false).await;
        drop(callee);
        io::Result::Ok(format!(
            "while open: {:?}\nafter a last urgent byte: {:?}\nafter the close: {:?}",
            String::from_utf8_lossy(&open),
            String::from_utf8_lossy(&later),
            String::from_utf8_lossy(&rest)
        ))
    });
    assert_snapshot!(carried?, @r#"
    while open: "before after"
    after a last urgent byte: " more"
    after the close: ""
    "#);
    assert_eq!(ended.how, End::Finished);
    Ok(())
}

/// The far end closes with bytes unread and nothing to say. The read from it
/// fails, and that ends the whole connection at once, though the caller has
/// closed nothing. A carrier that waited on the other direction instead held
/// its caller for good.
async fn a_failed_read_ends_the_connection<S: Stream + AsyncRead + AsyncWrite + Unpin>(
    (mut caller, near): (S, S),
    (far, callee): (S, S),
) -> Result<(), Box<dyn Error>> {
    let pool = pool();
    let (ended, closed) = join!(Connection::new(near, far).carry(pool.clone()), async {
        caller.write_all(b"never read").await?;
        until_unread(&callee).await?;
        drop(callee);
        let mut buffer = [0; 16];
        io::Result::Ok(caller.read(&mut buffer).await.unwrap_or(0))
    });
    assert_eq!(closed?, 0, "the caller sees its connection end");
    assert_eq!(ended.how, End::ReadFailed);
    Ok(())
}

#[tokio::test]
async fn a_failed_read_ends_the_connection_on_unix_sockets() -> Result<(), Box<dyn Error>> {
    a_failed_read_ends_the_connection(UnixStream::pair()?, UnixStream::pair()?).await
}

#[tokio::test]
async fn a_failed_read_ends_the_connection_on_loopback_tcp() -> Result<(), Box<dyn Error>> {
    a_failed_read_ends_the_connection(tcp_pair().await?, tcp_pair().await?).await
}

/// Writes to `stream` while `carried` carries, until the paused clock moves.
/// The clock moves only once every task waits, and by then the receiver's
/// buffers, the pipe, and the sender's own buffer are full. Returns what was
/// written.
async fn fill(
    stream: &mut (impl AsyncWrite + Unpin),
    carried: &mut (impl Future<Output = Ended> + Unpin),
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut written = Vec::new();
    let chunk = pattern(7, 16 * 1024);
    let writing = timeout(Duration::from_secs(1), async {
        loop {
            if stream.write_all(&chunk).await.is_err() {
                return;
            }
            written.extend_from_slice(&chunk);
        }
    });
    select! {
        _filled = writing => {}
        ended = carried => return Err(format!("the connection ended while it was filled: {ended:?}").into()),
    }
    Ok(written)
}

/// A receiver that takes nothing once its sender has closed is given up after
/// 60 seconds, and the pipe that holds what it did not take is closed and
/// never returned.
///
/// The sender is a unix socket, whose close reaches the carrier at once. A TCP
/// sender's close reaches it only behind every byte sent before it, and here
/// those bytes wait in the sender's own buffer for the receiver.
async fn a_receiver_that_takes_nothing_is_closed_once_its_sender_has<
    F: Stream + AsyncRead + AsyncWrite + Unpin,
>(
    (mut caller, near): (UnixStream, UnixStream),
    (far, callee): (F, F),
) -> Result<(), Box<dyn Error>> {
    let pool = pool();
    let mut carried = Box::pin(Connection::new(near, far).carry(pool.clone()));
    let written = fill(&mut caller, &mut carried).await?;
    assert!(!written.is_empty());
    let hung_up = Instant::now();
    drop(caller);
    let second = Duration::from_secs(1);
    assert!(
        timeout_at(hung_up + HALF_CLOSED_DEADLINE - second, &mut carried)
            .await
            .is_err(),
        "the connection is open a second before its deadline"
    );
    let ended = timeout_at(hung_up + HALF_CLOSED_DEADLINE + second, carried).await?;
    assert_eq!(ended.how, End::ReceiverStalled);
    let counts = pool.counts();
    assert_eq!((counts.pipes_holding_bytes, counts.spare), (0, false));
    drop(callee);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_receiver_that_takes_nothing_is_closed_once_its_sender_has_on_unix_sockets()
-> Result<(), Box<dyn Error>> {
    a_receiver_that_takes_nothing_is_closed_once_its_sender_has(
        UnixStream::pair()?,
        UnixStream::pair()?,
    )
    .await
}

#[tokio::test(start_paused = true)]
async fn a_receiver_that_takes_nothing_is_closed_once_its_sender_has_toward_loopback_tcp()
-> Result<(), Box<dyn Error>> {
    a_receiver_that_takes_nothing_is_closed_once_its_sender_has(
        UnixStream::pair()?,
        tcp_pair().await?,
    )
    .await
}

/// A receiver that takes nothing once its TCP sender has closed is given up
/// after 60 seconds too. A TCP sender's close reaches the carrier only behind
/// every byte sent before it, so the sender writes a chunk at a time. It stops
/// at the first chunk that waits unread in the carrier's own socket. That
/// happens once the receiver and the pipe are full. Every byte has then left
/// the sender, and its close arrives behind them.
#[tokio::test(start_paused = true)]
async fn a_receiver_that_takes_nothing_is_closed_once_its_sender_has_from_loopback_tcp()
-> Result<(), Box<dyn Error>> {
    let pool = pool();
    let (mut caller, near) = tcp_pair().await?;
    let unread = near.as_fd().try_clone_to_owned()?;
    let (far, callee) = UnixStream::pair()?;
    let mut carried = Box::pin(Connection::new(near, far).carry(pool.clone()));
    let chunk = pattern(7, 16 * 1024);
    while ioctl_fionread(&unread)? == 0 {
        caller.write_all(&chunk).await?;
        // The paused clock moves once every task waits, the carrier among
        // them.
        select! {
            () = sleep(Duration::from_millis(1)) => {}
            ended = &mut carried => {
                return Err(format!("the connection ended while it was filled: {ended:?}").into());
            }
        }
    }
    let hung_up = Instant::now();
    drop(caller);
    let second = Duration::from_secs(1);
    assert!(
        timeout_at(hung_up + HALF_CLOSED_DEADLINE - second, &mut carried)
            .await
            .is_err(),
        "the connection is open a second before its deadline"
    );
    let ended = timeout_at(hung_up + HALF_CLOSED_DEADLINE + second, carried).await?;
    assert_eq!(ended.how, End::ReceiverStalled);
    drop(callee);
    Ok(())
}

/// A connection makes no pipe until bytes come. With no spare in the pool, a
/// direction looks at its sender before it makes one.
#[tokio::test(start_paused = true)]
async fn opening_a_connection_makes_no_pipe() -> Result<(), Box<dyn Error>> {
    let pool = pool();
    let (mut caller, near) = UnixStream::pair()?;
    let (far, mut callee) = UnixStream::pair()?;
    let mut carried = Box::pin(Connection::new(near, far).carry(pool.clone()));
    select! {
        () = sleep(Duration::from_secs(1)) => {}
        ended = &mut carried => return Err(format!("the connection ended: {ended:?}").into()),
    }
    let opened = pool.counts().pipes_made;
    caller.write_all(b"?").await?;
    let mut byte = [0];
    select! {
        read = callee.read_exact(&mut byte) => {
            read?;
        }
        ended = &mut carried => return Err(format!("the connection ended: {ended:?}").into()),
    }
    assert_snapshot!(
        format!("opened: {opened} pipes, after a byte: {}", pool.counts().pipes_made),
        @"opened: 0 pipes, after a byte: 1"
    );
    Ok(())
}

/// A receiver that takes what it was sent, each time just before its deadline,
/// keeps its connection: each take lets the carrier write, and a write sets
/// the deadline again, so every byte arrives. A read of less may not let the
/// carrier write: a socket takes more only once its peer has read much of
/// what it holds.
async fn a_receiver_that_takes_bytes_slowly_is_not_closed<
    F: Stream + AsyncRead + AsyncWrite + Unpin,
>(
    (mut caller, near): (UnixStream, UnixStream),
    (far, mut callee): (F, F),
) -> Result<(), Box<dyn Error>> {
    let pool = pool();
    let mut carried = Box::pin(Connection::new(near, far).carry(pool.clone()));
    let written = fill(&mut caller, &mut carried).await?;
    drop(caller);
    let mut received = Vec::new();
    let mut buffer = vec![0; 64 * 1024];
    while received.len() < written.len() {
        assert!(
            timeout(HALF_CLOSED_DEADLINE - Duration::from_secs(1), &mut carried)
                .await
                .is_err(),
            "the connection is kept while its receiver takes bytes"
        );
        until_unread(&callee).await?;
        while ioctl_fionread(&callee)? > 0 {
            let count = callee.read(&mut buffer).await?;
            received.extend_from_slice(buffer.get(..count).unwrap_or_default());
        }
    }
    assert!(received == written, "every byte arrives, in order");
    drop(callee);
    let ended = carried.await;
    assert_eq!(ended.how, End::Finished);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_receiver_that_takes_bytes_slowly_is_not_closed_on_unix_sockets()
-> Result<(), Box<dyn Error>> {
    a_receiver_that_takes_bytes_slowly_is_not_closed(UnixStream::pair()?, UnixStream::pair()?).await
}

#[tokio::test(start_paused = true)]
async fn a_receiver_that_takes_bytes_slowly_is_not_closed_toward_loopback_tcp()
-> Result<(), Box<dyn Error>> {
    a_receiver_that_takes_bytes_slowly_is_not_closed(UnixStream::pair()?, tcp_pair().await?).await
}

/// A connection whose sender is still open is never timed, however long its
/// receiver takes nothing.
async fn a_connection_with_both_ends_open_is_never_timed<
    F: Stream + AsyncRead + AsyncWrite + Unpin,
>(
    (mut caller, near): (UnixStream, UnixStream),
    (far, callee): (F, F),
) -> Result<(), Box<dyn Error>> {
    let pool = pool();
    let mut carried = Box::pin(Connection::new(near, far).carry(pool.clone()));
    let written = fill(&mut caller, &mut carried).await?;
    assert!(!written.is_empty());
    let a_day = Duration::from_secs(24 * 60 * 60);
    assert!(timeout(a_day, &mut carried).await.is_err());
    drop((caller, callee));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_connection_with_both_ends_open_is_never_timed_on_unix_sockets()
-> Result<(), Box<dyn Error>> {
    a_connection_with_both_ends_open_is_never_timed(UnixStream::pair()?, UnixStream::pair()?).await
}

#[tokio::test(start_paused = true)]
async fn a_connection_with_both_ends_open_is_never_timed_toward_loopback_tcp()
-> Result<(), Box<dyn Error>> {
    a_connection_with_both_ends_open_is_never_timed(UnixStream::pair()?, tcp_pair().await?).await
}

/// A direction's next step after each thing its last call may say, with and
/// without a deadline: every row of the table the carrying code follows.
#[test]
fn what_a_direction_does_next() -> Result<(), Box<dyn Error>> {
    let now = Instant::now();
    let describe = |deadline: Option<Instant>| match deadline {
        None => "no deadline".to_owned(),
        Some(at) => format!("a deadline in {}s", (at - now).as_secs()),
    };
    let mut table = String::new();
    for said in [
        Said::NothingToRead,
        Said::Read,
        Said::EndOfFile,
        Said::ReadFailed,
        Said::Wrote { left: 0 },
        Said::Wrote { left: 100 },
        Said::ReceiverFull,
        Said::WriteFailed,
        Said::SenderHungUp,
        Said::DeadlinePassed,
    ] {
        for deadline in [None, Some(now + Duration::from_secs(10))] {
            let Step {
                next,
                deadline: then,
            } = step(said, deadline, now);
            writeln!(
                table,
                "{said:?}, with {}: {next:?}, {}",
                describe(deadline),
                describe(then)
            )?;
        }
    }
    assert_snapshot!(table, @"
    NothingToRead, with no deadline: WaitForSender, no deadline
    NothingToRead, with a deadline in 10s: WaitForSender, no deadline
    Read, with no deadline: Write, no deadline
    Read, with a deadline in 10s: Write, no deadline
    EndOfFile, with no deadline: Shut, no deadline
    EndOfFile, with a deadline in 10s: Shut, no deadline
    ReadFailed, with no deadline: EndConnection(ReadFailed), no deadline
    ReadFailed, with a deadline in 10s: EndConnection(ReadFailed), no deadline
    Wrote { left: 0 }, with no deadline: Read, no deadline
    Wrote { left: 0 }, with a deadline in 10s: Read, no deadline
    Wrote { left: 100 }, with no deadline: Write, no deadline
    Wrote { left: 100 }, with a deadline in 10s: Write, a deadline in 60s
    ReceiverFull, with no deadline: WaitForReceiver, no deadline
    ReceiverFull, with a deadline in 10s: WaitForReceiver, a deadline in 10s
    WriteFailed, with no deadline: EndAlone, no deadline
    WriteFailed, with a deadline in 10s: EndAlone, no deadline
    SenderHungUp, with no deadline: WaitForReceiver, a deadline in 60s
    SenderHungUp, with a deadline in 10s: WaitForReceiver, a deadline in 10s
    DeadlinePassed, with no deadline: EndConnection(ReceiverStalled), no deadline
    DeadlinePassed, with a deadline in 10s: EndConnection(ReceiverStalled), no deadline
    ");
    Ok(())
}

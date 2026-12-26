//! The mechanics of a sync stream, over channels and an in-memory pipe.

use std::{
    cell::Cell,
    error::Error,
    fmt::Write,
    future::pending,
    ops::ControlFlow,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
    time::Duration,
};

use insta::assert_snapshot;
use pamir_grpc_transport::{
    client,
    outbox::Item,
    sync::{
        Behind, Handoff, MOST_CHANGES, Open, Sending, Told, changes, deliver, full_list, resync,
    },
};
use tokio::{
    io::duplex,
    join,
    sync::mpsc,
    time::{Instant, sleep},
};
use tokio_stream::{Stream, StreamExt, iter};
use tonic::Status;

/// The items of a test: a thing's state, which coalesces, and the end of a
/// list, which does not.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Said {
    State(&'static str),
    Complete,
}

impl Item for Said {
    fn coalesces(&self) -> bool {
        match self {
            Said::State(_) => true,
            Said::Complete => false,
        }
    }
}

/// An end's half of a stream: the list it opens with, then a change queued
/// behind it, each item sent as the messages it becomes when its turn comes,
/// none for a thing that is gone. An outbox that fails ends the delivery with
/// the failure. What is queued while no stream is open is dropped, and an
/// earlier stream's end leaves a later stream's outbox in place.
#[tokio::test(flavor = "current_thread")]
async fn sends_a_list_and_then_changes() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let sending = Sending::new();
    sending.push(Said::State("unheard"));
    let (stream, mut received) = mpsc::channel(16);
    {
        let open = sending.open([Said::State("a"), Said::State("gone"), Said::Complete]);
        sending.push(Said::State("a"));
        open.close();
        let delivered = deliver(&open, &stream, |item| match item {
            Said::State("gone") => Vec::new(),
            Said::State(thing) => vec![format!("before {thing}"), thing.to_owned()],
            Said::Complete => vec!["complete".to_owned()],
        })
        .await;
        writeln!(seen, "delivered: {:?}", delivered.is_ok())?;
    }
    while let Ok(message) = received.try_recv() {
        writeln!(seen, "  {message}")?;
    }
    let earlier = sending.open([]);
    let later = sending.open([]);
    drop(earlier);
    sending.push(Said::State("b"));
    writeln!(seen, "on the later stream: {:?}", later.next().await)?;
    later.fail(Status::unavailable("a change was not stored"));
    let failed = deliver(&later, &stream, |_| [String::new()]).await;
    writeln!(
        seen,
        "a failure: {:?}",
        failed.map_err(|status| status.message().to_owned())
    )?;
    drop(received);
    let open = sending.open([Said::State("a"), Said::State("b")]);
    let built = Cell::new(0);
    let gone = deliver(&open, &stream, |_| {
        built.set(built.get() + 1);
        [String::new()]
    })
    .await;
    writeln!(
        seen,
        "a far end that is gone: {:?}, messages made: {}",
        gone.is_ok(),
        built.get()
    )?;
    assert_snapshot!(seen, @r#"
    delivered: true
      before a
      a
      complete
      before a
      a
    on the later stream: Some(Ok(State("b")))
    a failure: Err("a change was not stored")
    a far end that is gone: true, messages made: 1
    "#);
    Ok(())
}

/// A list is read up to its end and no further. One cut short, and one whose
/// stream fails, is no list.
#[tokio::test(flavor = "current_thread")]
async fn reads_a_full_list() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    for (what, messages) in [
        ("whole", vec![Ok("a"), Ok("b"), Ok("complete"), Ok("c")]),
        ("cut short", vec![Ok("a"), Ok("b")]),
        ("failed", vec![Ok("a"), Err(Status::unavailable("gone"))]),
    ] {
        let mut stream = iter(messages);
        let mut listed = Vec::new();
        let read = full_list(&mut stream, |message| {
            if message == "complete" {
                return ControlFlow::Break(());
            }
            listed.push(message);
            ControlFlow::Continue(())
        })
        .await;
        writeln!(
            seen,
            "{what}: {listed:?}, {}, left {}",
            read.map_or_else(|error| error.to_string(), |()| "complete".to_owned()),
            stream.collect::<Vec<_>>().await.len()
        )?;
    }
    assert_snapshot!(seen, @r#"
    whole: ["a", "b"], complete, left 1
    cut short: ["a", "b"], the list was cut short, left 0
    failed: ["a"], code: 'The service is currently unavailable', message: "gone", left 0
    "#);
    Ok(())
}

/// A stream that has its next number ready whenever it is asked, up to 9,999.
/// tokio's own streams give other tasks a turn by themselves.
struct AlwaysReady(u32);

impl Stream for AlwaysReady {
    type Item = Result<u32, Status>;

    fn poll_next(mut self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0 += 1;
        Poll::Ready((self.0 < 10_000).then_some(Ok(self.0)))
    }
}

/// A far end that has always one more message ready does not keep the loop:
/// another task runs before a list ends, and before the changes after it do.
#[tokio::test(flavor = "current_thread")]
async fn lets_other_tasks_run_between_messages() -> Result<(), Box<dyn Error>> {
    let ran = Rc::new(Cell::new(false));
    let mut before = Vec::new();
    let mut listed = AlwaysReady(0);
    let (read, ()) = join!(
        biased;
        full_list(&mut listed, |message| {
            if message == 9_999 {
                before.push(ran.get());
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }),
        async { ran.set(true) },
    );
    read.map_err(|error| error.to_string())?;
    ran.set(false);
    let mut changed = AlwaysReady(0);
    let (read, ()) = join!(
        biased;
        changes(&mut changed, |message| {
            if message == 9_999 {
                before.push(ran.get());
            }
        }),
        async { ran.set(true) },
    );
    read?;
    assert_eq!(before, [true, true]);
    Ok(())
}

/// A stream ends once its far end has left more unread than an end queues,
/// beyond the list that the stream opened with. It is open no more from then
/// on, so what is queued after that is dropped, until a later stream opens. A
/// stream whose reading ends, ends with it.
#[tokio::test(flavor = "current_thread")]
async fn ends_a_stream_that_falls_behind() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let sending = Sending::new();
    // Room for one message, which no one reads.
    let (stream, _unread) = mpsc::channel(1);
    let message = |item: Said| [format!("{item:?}")];
    let queued = async |open: &Open<'_, Said>| {
        open.close();
        let mut queued = 0;
        while let Some(Ok(_)) = open.next().await {
            queued += 1;
        }
        queued
    };
    let list = [Said::State("a"), Said::State("b"), Said::Complete];
    for beyond in [MOST_CHANGES, MOST_CHANGES + 1, MOST_CHANGES + 3] {
        let open = sending.open(list.clone());
        for _ in 0..beyond {
            sending.push(Said::Complete);
        }
        writeln!(
            seen,
            "a list of 3, and {beyond} changes: {} queued",
            queued(&open).await
        )?;
    }
    let open = sending.open(list.clone());
    let ended = open.keep(&stream, message, async { Ok::<(), Behind>(()) });
    writeln!(seen, "its reading ended: {:?}", ended.await)?;
    // Another stream, since that one may have sent some of its list.
    let open = sending.open(list);
    for _ in 0..=MOST_CHANGES {
        sending.push(Said::Complete);
    }
    let ended = open.keep(&stream, message, pending()).await;
    writeln!(
        seen,
        "too far behind: {}",
        ended.map_or_else(|behind: Behind| behind.to_string(), |()| "ended".to_owned())
    )?;
    let later = sending.open([]);
    sending.push(Said::State("c"));
    writeln!(seen, "on a later stream: {:?}", later.next().await)?;
    assert_snapshot!(seen, @r#"
    a list of 3, and 10000 changes: 10003 queued
    a list of 3, and 10001 changes: 10004 queued
    a list of 3, and 10003 changes: 10004 queued
    its reading ended: Ok(())
    too far behind: the far end left more than 10000 changes unread
    on a later stream: Some(Ok(State("c")))
    "#);
    Ok(())
}

/// The configs that a thing needs go ahead of it where their versions are not
/// the ones the stream was last sent, though they are queued behind it, and
/// nothing is sent of a thing that is gone. A version is of one config: one
/// made again under a name, at the generation of the one before it, is news,
/// and so is one that was forgotten.
#[test]
fn sends_news_ahead_of_what_needs_it() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let mut told = Told::new();
    for (what, item, config) in [
        ("a config", "shop", Some(("id-1", 1))),
        ("a pod under it", "web", Some(("id-1", 1))),
        ("a pod, once the config changed", "web", Some(("id-1", 2))),
        ("the change", "shop", Some(("id-1", 2))),
        ("another pod", "cache", Some(("id-1", 2))),
        ("a pod that is gone", "gone", Some(("id-1", 3))),
        ("a pod under one made again", "web", Some(("id-2", 2))),
        ("a pod whose config is gone", "web", None),
    ] {
        let sent = told.statements(
            item,
            (item != "shop").then_some("shop"),
            |item| config.filter(|_| *item == "shop"),
            |item| match *item {
                "gone" => None,
                "shop" => config.map(|config| format!("shop {config:?}")),
                pod => Some(pod.to_owned()),
            },
        );
        writeln!(seen, "{what}: {sent:?}")?;
    }
    told.forget(&"shop");
    let sent = told.statements(
        "web",
        ["shop"],
        |item| (*item == "shop").then_some(("id-2", 2)),
        |item| Some((*item).to_owned()),
    );
    writeln!(seen, "a pod whose config was forgotten: {sent:?}")?;
    assert_snapshot!(seen, @r#"
    a config: ["shop (\"id-1\", 1)"]
    a pod under it: ["web"]
    a pod, once the config changed: ["shop (\"id-1\", 2)", "web"]
    the change: ["shop (\"id-1\", 2)"]
    another pod: ["cache"]
    a pod that is gone: []
    a pod under one made again: ["shop (\"id-2\", 2)", "web"]
    a pod whose config is gone: ["web"]
    a pod whose config was forgotten: ["shop", "web"]
    "#);
    Ok(())
}

/// Another stream follows each that ends, after a wait that doubles, and from
/// the first wait again after a stream that lasted. An error that no other
/// stream can mend ends it, and so does the end of the connection, which cuts
/// a wait short. tokio's clock is paused, so a wait takes no time.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn opens_a_stream_after_each_that_ends() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let (near, _far) = duplex(1024);
    let connection = client(near).await?;
    let began = Instant::now();
    let opened = Cell::new(0);
    let mut times = Vec::new();
    let last = resync(
        &connection,
        "a peer",
        || {
            let stream = opened.get() + 1;
            opened.set(stream);
            times.push(began.elapsed().as_secs());
            async move {
                match stream {
                    3 => {
                        sleep(Duration::from_secs(100)).await;
                        Err("a stream that lasted")
                    }
                    5 => Err("another schema"),
                    1 => Ok(()),
                    _ => Err("a stream that broke"),
                }
            }
        },
        |error| *error == "another schema",
    )
    .await;
    writeln!(seen, "streams opened at {times:?} s, then {last:?}")?;
    let (near, far) = duplex(1024);
    let connection = client(near).await?;
    let began = Instant::now();
    let mut far = Some(far);
    let last = resync(
        &connection,
        "a peer",
        || {
            drop(far.take());
            async { Err("the connection is gone") }
        },
        |_| false,
    )
    .await;
    writeln!(
        seen,
        "the connection ended: {last:?}, after {} s",
        began.elapsed().as_secs()
    )?;
    assert_snapshot!(seen, @r#"
    streams opened at [0, 1, 3, 104, 106] s, then Some("another schema")
    the connection ended: None, after 0 s
    "#);
    Ok(())
}

/// A stream handed over reaches the loop with a sender whose messages answer
/// it, and is refused once the loop takes no more.
#[tokio::test(flavor = "current_thread")]
async fn hands_a_stream_to_the_loop() -> Result<(), Box<dyn Error>> {
    let (handoff, mut streams) = Handoff::new();
    let answers = handoff.hand("what pamird sends")?;
    let handed = streams.recv().await.ok_or("no stream was handed")?;
    handed.outgoing.send(Ok("a status")).await?;
    let incoming = handed.incoming;
    drop(handed.outgoing);
    let answered: Vec<_> = answers.map(|answer| answer.ok()).collect().await;
    drop(streams);
    let refused = handoff.hand("another").err().map(|status| status.code());
    assert_snapshot!(
        format!("{incoming}: {answered:?}\nonce the loop is gone: {refused:?}"),
        @r#"
    what pamird sends: [Some("a status")]
    once the loop is gone: Some(Unavailable)
    "#
    );
    Ok(())
}

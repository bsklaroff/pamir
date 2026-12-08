use std::{
    error::Error,
    fmt::Write as _,
    fs,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    num::NonZeroU32,
    time::Duration,
};

use insta::assert_snapshot;
use pamir_netshim::{
    Egress,
    egress::decide,
    lookup::{answer, serve_stream},
    names::{NAMES_FILE, Names},
};
use pamir_wire_protocol::{
    definitions::{Definitions, EgressProxy},
    frame::{NetshimControl, RelayOpen},
};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket, UnixStream},
    task::{LocalSet, spawn_local},
    time::timeout,
};

use crate::{directories, hex, message, open, report, serve};

/// A question for `name`, of `kind`: 1 for an IPv4 address, 28 for an IPv6
/// one. The question asks for recursion, as a resolver's question does.
fn question(id: u16, name: &str, kind: u16) -> Vec<u8> {
    let mut message = Vec::new();
    message.extend_from_slice(&id.to_be_bytes());
    message.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.') {
        message.push(u8::try_from(label.len()).unwrap_or(0));
        message.extend_from_slice(label.as_bytes());
    }
    message.push(0);
    message.extend_from_slice(&kind.to_be_bytes());
    message.extend_from_slice(&1_u16.to_be_bytes());
    message
}

/// An answer, as its code, the counts of its sections, and its record's
/// address, if any. An answer that does not echo its question says so.
fn describe(question: &[u8], answer: &[u8]) -> String {
    let code = answer.get(3).map_or(99, |flags| flags & 0x0f);
    let records = answer.get(7).copied().unwrap_or(0);
    let echoed = question
        .get(12..)
        .is_some_and(|asked| answer.get(12..12 + asked.len()) == Some(asked));
    let address = (records == 1)
        .then(|| answer.get(answer.len() - 4..))
        .flatten()
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .map(Ipv4Addr::from);
    let mut described = format!("code {code}, {records} records");
    if let Some(address) = address {
        write!(described, ", {address}").unwrap_or_default();
    }
    if !echoed {
        described.push_str(", the question not echoed");
    }
    described
}

/// The two loopback sockets bound at ports the kernel chose, with `names`,
/// and the address of the socket for lookups.
async fn egress(names: Names) -> Result<(Egress, SocketAddrV4), Box<dyn Error>> {
    let lookups = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let SocketAddr::V4(address) = lookups.local_addr()? else {
        return Err("not an IPv4 address".into());
    };
    Ok((
        Egress {
            dialed: TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?,
            lookups,
            names,
        },
        address,
    ))
}

/// Asks netshim's lookup socket at `at` each question, and describes each
/// answer.
async fn ask(at: SocketAddrV4, questions: &[(&str, u16)]) -> Result<String, Box<dyn Error>> {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let mut answers = String::new();
    for (id, (name, kind)) in (1..).zip(questions) {
        let asked = question(id, name, *kind);
        socket.send_to(&asked, at).await?;
        let mut buffer = [0; 512];
        let (length, _) = socket.recv_from(&mut buffer).await?;
        let answer = buffer.get(..length).unwrap_or_default();
        writeln!(answers, "{name} ({kind}): {}", describe(&asked, answer))?;
    }
    Ok(answers)
}

/// Questions as a resolver sends them: a name twice, the second time in
/// other cases of letters; another name; a name that is none; and a
/// question for an IPv6 address. A whole answer's bytes are as a resolver
/// reads them, and the names file holds each name given once.
#[tokio::test(flavor = "current_thread")]
async fn a_name_keeps_its_address() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let limit = NonZeroU32::new(10).ok_or("zero")?;
            let (egress, at) =
                egress(Names::open(&directories.netshim.join(NAMES_FILE), limit)?).await?;
            serve(
                &directories,
                Definitions::new(
                    Some(EgressProxy { name_limit: limit }),
                    Vec::new(),
                    Vec::new(),
                )?,
                Some(egress),
            )?;
            let answers = ask(
                at,
                &[
                    ("web.example", 1),
                    ("Web.EXAMPLE", 1),
                    ("api.example", 1),
                    ("bad!name.example", 1),
                    ("web.example", 28),
                ],
            )
            .await?;
            assert_snapshot!(answers, @"
            web.example (1): code 0, 1 records, 240.0.0.1
            Web.EXAMPLE (1): code 0, 1 records, 240.0.0.1
            api.example (1): code 0, 1 records, 240.0.0.2
            bad!name.example (1): code 3, 0 records
            web.example (28): code 0, 0 records
            ");

            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            socket.send_to(&question(7, "Web.EXAMPLE", 1), at).await?;
            let mut buffer = [0; 512];
            let (length, _) = socket.recv_from(&mut buffer).await?;
            assert_snapshot!(hex(buffer.get(..length).unwrap_or_default()), @"
            00 07 81 80 00 01 00 01 00 00 00 00 03 57 65 62
            07 45 58 41 4d 50 4c 45 00 00 01 00 01 c0 0c 00
            01 00 01 00 00 0e 10 00 04 f0 00 00 01
            ");
            assert_snapshot!(fs::read_to_string(directories.netshim.join(NAMES_FILE))?, @"
            web.example
            api.example
            ");
            Ok(())
        })
        .await
}

/// With a limit of three names, a fourth and a fifth are refused, the first
/// three are still answered, and the relay's end reads one count for both
/// refusals after the report.
#[tokio::test(flavor = "current_thread")]
async fn a_new_name_at_the_cap_is_refused_and_counted() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let limit = NonZeroU32::new(3).ok_or("zero")?;
            let (egress, at) =
                egress(Names::open(&directories.netshim.join(NAMES_FILE), limit)?).await?;
            serve(
                &directories,
                Definitions::new(
                    Some(EgressProxy { name_limit: limit }),
                    Vec::new(),
                    Vec::new(),
                )?,
                Some(egress),
            )?;
            let answers = ask(
                at,
                &[
                    ("one.example", 1),
                    ("two.example", 1),
                    ("three.example", 1),
                    ("four.example", 1),
                    ("five.example", 1),
                    ("one.example", 1),
                ],
            )
            .await?;
            let control = open(&directories, &RelayOpen::Control).await?;
            let mut read = report(&control).await?;
            writeln!(read, "{:?}", message(&control).await?)?;
            assert_snapshot!(answers, @"
            one.example (1): code 0, 1 records, 240.0.0.1
            two.example (1): code 0, 1 records, 240.0.0.2
            three.example (1): code 0, 1 records, 240.0.0.3
            four.example (1): code 2, 0 records
            five.example (1): code 2, 0 records
            one.example (1): code 0, 1 records, 240.0.0.1
            ");
            assert_snapshot!(read, @"
            ListenersReported
            DnsLookupsRefused { count: 2 }
            ");
            Ok(())
        })
        .await
}

/// A count not yet told goes to the newer control connection. The older one
/// is read to its report and then no further. Refused lookups then fill it,
/// each refusal a small message, until its writer holds a count it cannot
/// write. A newer connection takes the older one's place, and the count that
/// was held goes to it after its report. Every refusal is counted once,
/// between the messages the older connection got whole and the messages the
/// newer one got.
/// The clock is stopped, so a wait for the next message ends once netshim has
/// no more to write.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_count_not_yet_told_goes_to_the_next_connection() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let limit = NonZeroU32::MIN;
            let (egress, at) =
                egress(Names::open(&directories.netshim.join(NAMES_FILE), limit)?).await?;
            serve(
                &directories,
                Definitions::new(
                    Some(EgressProxy { name_limit: limit }),
                    Vec::new(),
                    Vec::new(),
                )?,
                Some(egress),
            )?;
            let older = open(&directories, &RelayOpen::Control).await?;
            report(&older).await?;
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let mut refused = 0_u32;
            for id in 0..5000_u16 {
                socket
                    .send_to(&question(id, &format!("name-{id}.example"), 1), at)
                    .await?;
                let mut buffer = [0; 512];
                let (length, _) = socket.recv_from(&mut buffer).await?;
                let answer = buffer.get(..length).unwrap_or_default();
                if answer.get(3).is_some_and(|flags| flags & 0x0f == 2) {
                    refused += 1;
                }
            }
            let newer = open(&directories, &RelayOpen::Control).await?;
            report(&newer).await?;
            let mut told_newer = 0;
            while let Ok(Ok(NetshimControl::DnsLookupsRefused { count })) =
                timeout(Duration::from_secs(1), message(&newer)).await
            {
                told_newer += count.get();
            }
            let mut told_older = 0;
            while let Ok(NetshimControl::DnsLookupsRefused { count }) = message(&older).await {
                told_older += count.get();
            }
            assert!(told_newer > 0, "the newer connection is told a count");
            assert_eq!(told_older + told_newer, refused);
            Ok(())
        })
        .await
}

/// A names file from an earlier run, with a line that is no name and a last
/// line cut short by a kill. The names keep their addresses, the line that
/// is no name keeps its own with no name, and the next name takes the
/// address after them, with the cut line dropped from the file.
#[tokio::test(flavor = "current_thread")]
async fn a_netshim_started_again_reads_its_names_back() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let path = directories.netshim.join(NAMES_FILE);
            fs::write(
                &path,
                "first.example\nnot a name\nsecond.example\nthird.exa",
            )?;
            let limit = NonZeroU32::new(10).ok_or("zero")?;
            let (egress, at) = egress(Names::open(&path, limit)?).await?;
            serve(
                &directories,
                Definitions::new(
                    Some(EgressProxy { name_limit: limit }),
                    Vec::new(),
                    Vec::new(),
                )?,
                Some(egress),
            )?;
            let answers = ask(
                at,
                &[
                    ("second.example", 1),
                    ("first.example", 1),
                    ("third.example", 1),
                ],
            )
            .await?;
            assert_snapshot!(answers, @"
            second.example (1): code 0, 1 records, 240.0.0.3
            first.example (1): code 0, 1 records, 240.0.0.1
            third.example (1): code 0, 1 records, 240.0.0.4
            ");
            assert_snapshot!(fs::read_to_string(&path)?, @"
            first.example
            not a name
            second.example
            third.example
            ");
            Ok(())
        })
        .await
}

/// Lookups over a stream, as a program that asks over TCP sends them: two
/// questions, each behind its length, answered as over UDP. A length longer
/// than a question can be closes the connection. On a second connection, a
/// question whose name does not read gets its format error, and then the
/// connection is closed.
#[tokio::test(flavor = "current_thread")]
async fn a_lookup_over_a_stream_is_answered_as_one_over_udp() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directory = tempdir()?;
            let mut names = Names::open(
                &directory.path().join(NAMES_FILE),
                NonZeroU32::new(10).ok_or("zero")?,
            )?;
            let (mut program, netshim) = UnixStream::pair()?;
            let served = spawn_local(async move {
                serve_stream(&netshim, |name| names.address(name).ok()).await;
            });
            let mut answers = String::new();
            for (name, kind) in [("web.example", 1), ("web.example", 28)] {
                let asked = question(1, name, kind);
                program
                    .write_all(&u16::try_from(asked.len())?.to_be_bytes())
                    .await?;
                program.write_all(&asked).await?;
                let length = program.read_u16().await?;
                let mut answer = vec![0; usize::from(length)];
                program.read_exact(&mut answer).await?;
                writeln!(answers, "{name} ({kind}): {}", describe(&asked, &answer))?;
            }
            program.write_all(&513_u16.to_be_bytes()).await?;
            served.await?;
            let mut rest = Vec::new();
            program.read_to_end(&mut rest).await?;
            writeln!(answers, "after a length of 513: {rest:?}")?;

            let (mut program, netshim) = UnixStream::pair()?;
            let served = spawn_local(async move {
                serve_stream(&netshim, |_| None).await;
            });
            // A header that asks one question, then a label longer than 63.
            let unread = [0, 2, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 64];
            program
                .write_all(&u16::try_from(unread.len())?.to_be_bytes())
                .await?;
            program.write_all(&unread).await?;
            served.await?;
            let mut rest = Vec::new();
            program.read_to_end(&mut rest).await?;
            let answer = rest.get(2..).ok_or("no answer")?;
            writeln!(
                answers,
                "a name that does not read: {}, then closed",
                describe(&unread, answer)
            )?;
            assert_snapshot!(answers, @"
            web.example (1): code 0, 1 records, 240.0.0.1
            web.example (28): code 0, 0 records
            after a length of 513: []
            a name that does not read: code 1, 0 records, the question not echoed, then closed
            ");
            Ok(())
        })
        .await
}

/// A connection straight to netshim's socket for dialed connections is
/// closed. No rule sent it there.
#[tokio::test(flavor = "current_thread")]
async fn a_dial_netshim_was_not_sent_is_closed() -> Result<(), Box<dyn Error>> {
    LocalSet::new()
        .run_until(async {
            let directories = directories()?;
            let limit = NonZeroU32::new(10).ok_or("zero")?;
            let (egress, _) =
                egress(Names::open(&directories.netshim.join(NAMES_FILE), limit)?).await?;
            let dialed = egress.dialed.local_addr()?;
            serve(
                &directories,
                Definitions::new(
                    Some(EgressProxy { name_limit: limit }),
                    Vec::new(),
                    Vec::new(),
                )?,
                Some(egress),
            )?;
            let mut program = TcpStream::connect(dialed).await?;
            let mut rest = Vec::new();
            program.read_to_end(&mut rest).await?;
            assert_eq!(rest, Vec::<u8>::new());
            Ok(())
        })
        .await
}

/// The way netshim serves a dialed connection, by where it was going: an
/// address in the block given to a name, one in the block with none, and
/// one outside it; a loopback destination; a destination at port 53, at the
/// resolver's address and at another; and one whose destination could not be
/// read.
#[test]
fn what_a_dial_opens() -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let mut names = Names::open(
        &directory.path().join(NAMES_FILE),
        NonZeroU32::new(10).ok_or("zero")?,
    )?;
    let given = names
        .address(&"web.example".parse()?)
        .map_err(|_| "refused")?;
    let mut decided = String::new();
    for destination in [
        Some(SocketAddrV4::new(given, 443)),
        Some(SocketAddrV4::new(Ipv4Addr::new(240, 0, 0, 9), 443)),
        Some(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 80)),
        Some(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 10301)),
        Some(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 53), 53)),
        Some(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 53)),
        None,
    ] {
        writeln!(
            decided,
            "{destination:?}: {:?}",
            decide(destination, &names)
        )?;
    }
    assert_snapshot!(decided, @r#"
    Some(240.0.0.1:443): Proxied(EgressProxy { address: 240.0.0.1, port: 443, name: Some(Hostname("web.example")) })
    Some(240.0.0.9:443): Proxied(EgressProxy { address: 240.0.0.9, port: 443, name: None })
    Some(203.0.113.7:80): Proxied(EgressProxy { address: 203.0.113.7, port: 80, name: None })
    Some(127.0.0.1:10301): Closed
    Some(192.0.2.53:53): Lookup
    Some(203.0.113.7:53): Lookup
    None: Closed
    "#);
    Ok(())
}

/// The answers to messages that do not read as one question: a message too
/// short for a header, an answer, a query of another kind, two questions, a
/// name cut short, a name compressed, no type and class, and another class.
#[test]
fn questions_that_do_not_read() -> Result<(), Box<dyn Error>> {
    let asked = question(1, "web.example", 1);
    let with = |at: usize, byte: u8| {
        let mut message = asked.clone();
        if let Some(place) = message.get_mut(at) {
            *place = byte;
        }
        message
    };
    let mut answers = String::new();
    for (case, message) in [
        ("too short", asked.get(..11).unwrap_or_default().to_vec()),
        ("an answer", with(2, 0x81)),
        ("another kind of query", with(2, 0x09)),
        ("two questions", with(5, 2)),
        (
            "a name cut short",
            asked.get(..16).unwrap_or_default().to_vec(),
        ),
        ("a name compressed", with(12, 0xc0)),
        (
            "no type and class",
            asked.get(..asked.len() - 4).unwrap_or_default().to_vec(),
        ),
        ("another class", with(asked.len() - 1, 3)),
    ] {
        let answer = answer(&message, |_| Some(Ipv4Addr::new(240, 0, 0, 1)));
        writeln!(
            answers,
            "{case}: {}",
            answer.map_or("none".to_owned(), |answer| describe(&message, &answer))
        )?;
    }
    assert_snapshot!(answers, @"
    too short: none
    an answer: none
    another kind of query: code 5, 0 records, the question not echoed
    two questions: code 5, 0 records, the question not echoed
    a name cut short: code 1, 0 records, the question not echoed
    a name compressed: code 1, 0 records, the question not echoed
    no type and class: code 1, 0 records, the question not echoed
    another class: code 5, 0 records
    ");
    Ok(())
}

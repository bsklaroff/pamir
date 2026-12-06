use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netlink_messages::{
    Answer, Message, ReadError, Request, attributes,
    kernel::{AF_INET, NLMSG_DONE, NLMSG_ERROR, RTA_DST, RTA_OIF, RTM_NEWROUTE},
    messages,
    route::Route,
};

use crate::recorded;

/// The kernel's acknowledgement and its refusal of an address that exists,
/// as it gave them, and the end of a dump. A dump's end that carries an
/// error, as the kernel writes one for a dump it cut short, is an error and
/// not the end of a whole listing.
#[test]
fn reads_the_kernels_answers() -> Result<(), Box<dyn Error>> {
    let mut answers = String::new();
    let end = recorded(include_str!("recorded/rules.hex"))?
        .pop()
        .ok_or("the recording is empty")?;
    let mut cut_short = end.clone();
    cut_short[16..20].copy_from_slice(&(-4_i32).to_ne_bytes());
    for bytes in recorded(include_str!("recorded/answers.hex"))?
        .iter()
        .chain([&end, &cut_short])
    {
        for message in messages(bytes) {
            let message = message?;
            writeln!(
                answers,
                "type {} sequence {}: {:?}",
                message.kind,
                message.sequence,
                message.answer()?
            )?;
        }
    }
    assert_snapshot!(answers, @"
    type 2 sequence 5: Some(Error { errno: 17 })
    type 2 sequence 6: Some(Ack)
    type 3 sequence 4: Some(Done)
    type 3 sequence 4: Some(Error { errno: 4 })
    ");
    Ok(())
}

/// A reader refuses a length that lies: a message longer than its datagram, one
/// shorter than its header, a datagram shorter than a header, an attribute past
/// its message or shorter than its own header, and bytes too few for an
/// attribute's header. It reads each message that came before the lie. An error
/// shorter than its number is refused, and the end of a dump with no body is
/// the end. A route's destination of three bytes, and its device's index of
/// two, are refused for their size. A request refuses an attribute longer than
/// an attribute's length can say, and a nested attribute left open or closed
/// twice.
#[test]
fn refuses_lengths_that_lie() -> Result<(), Box<dyn Error>> {
    let mut request = Request::new(18, 1, &[0; 16]);
    request.attribute_text(3, "eth0");
    let whole = request.bytes(7)?;
    let mut outcomes = String::new();
    let mut longer = whole.clone();
    longer[0] += 4;
    let mut shorter = whole.clone();
    shorter[0] = 8;
    let mut attribute = whole.clone();
    attribute[32] = 200;
    let mut two = whole.clone();
    two.extend_from_slice(&longer);
    for (case, bytes) in [
        ("whole", &whole),
        ("longer than the datagram", &longer),
        ("shorter than its header", &shorter),
        ("a message, then a lie", &two),
    ] {
        let read: Vec<Result<u16, ReadError>> = messages(bytes)
            .map(|message| message.map(|message| message.kind))
            .collect();
        writeln!(outcomes, "{case}: {read:?}")?;
    }
    let message = messages(&attribute).next().ok_or("no message")??;
    let read: Vec<_> = attributes(&message.body[16..]).collect();
    writeln!(outcomes, "an attribute past its message: {read:?}")?;
    let mut tiny = whole.clone();
    tiny[32] = 2;
    let message = messages(&tiny).next().ok_or("no message")??;
    let read: Vec<_> = attributes(&message.body[16..]).collect();
    writeln!(outcomes, "an attribute shorter than its header: {read:?}")?;
    let read: Vec<_> = attributes(&[8, 0]).collect();
    writeln!(
        outcomes,
        "too few bytes for an attribute's header: {read:?}"
    )?;
    let read: Vec<Result<u16, ReadError>> = messages(&whole[..8])
        .map(|message| message.map(|message| message.kind))
        .collect();
    writeln!(outcomes, "a datagram shorter than a header: {read:?}")?;
    let short_error = Message {
        kind: NLMSG_ERROR,
        flags: 0,
        sequence: 1,
        body: &[0, 0],
    };
    writeln!(
        outcomes,
        "an error shorter than its number: {:?}",
        short_error.answer()
    )?;
    let empty_end = Message {
        kind: NLMSG_DONE,
        flags: 0,
        sequence: 1,
        body: &[],
    };
    writeln!(
        outcomes,
        "the end of a dump with no body: {:?}",
        empty_end.answer()
    )?;
    let mut route_header = [0; 12];
    route_header[0] = AF_INET;
    let mut destination = Request::new(RTM_NEWROUTE, 0, &route_header);
    destination.attribute(RTA_DST, &[10, 250, 0]);
    let bytes = destination.bytes(1)?;
    writeln!(
        outcomes,
        "a route's destination of three bytes: {:?}",
        Route::read(&messages(&bytes).next().ok_or("no message")??)
    )?;
    let mut device = Request::new(RTM_NEWROUTE, 0, &route_header);
    device.attribute(RTA_OIF, &[1, 0]);
    let bytes = device.bytes(1)?;
    writeln!(
        outcomes,
        "a route's device of two bytes: {:?}",
        Route::read(&messages(&bytes).next().ok_or("no message")??)
    )?;
    let mut too_long = Request::new(18, 1, &[0; 16]);
    too_long.attribute(3, &vec![0; 70_000]);
    writeln!(
        outcomes,
        "an attribute too long to say: {:?}",
        too_long.bytes(1)
    )?;
    let mut open = Request::new(18, 1, &[0; 16]);
    open.begin_nested(1).attribute_u32(1, 7);
    writeln!(outcomes, "a nest left open: {:?}", open.bytes(1))?;
    let mut closed_twice = Request::new(18, 1, &[0; 16]);
    closed_twice.begin_nested(1).end_nested().end_nested();
    writeln!(outcomes, "a nest closed twice: {:?}", closed_twice.bytes(1))?;
    assert_eq!(
        messages(&whole).next().ok_or("no message")??.answer()?,
        None::<Answer>
    );
    assert_snapshot!(outcomes, @r#"
    whole: [Ok(18)]
    longer than the datagram: [Err(Length("a message"))]
    shorter than its header: [Err(Length("a message"))]
    a message, then a lie: [Ok(18), Err(Length("a message"))]
    an attribute past its message: [Err(Length("an attribute"))]
    an attribute shorter than its header: [Err(Length("an attribute"))]
    too few bytes for an attribute's header: [Err(Short("an attribute's header"))]
    a datagram shorter than a header: [Err(Short("a message's header"))]
    an error shorter than its number: Err(Short("an error"))
    the end of a dump with no body: Ok(Some(Done))
    a route's destination of three bytes: Err(Size("an IPv4 address"))
    a route's device of two bytes: Err(Size("a number"))
    an attribute too long to say: Err(TooLong)
    a nest left open: Err(Unclosed)
    a nest closed twice: Err(Unopened)
    "#);
    Ok(())
}

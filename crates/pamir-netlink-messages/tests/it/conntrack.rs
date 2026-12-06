use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netlink_messages::{
    Request,
    conntrack::{Record, delete_record, list_records},
    kernel::{CTA_ID, CTA_TUPLE_ORIG, IPCTNL_MSG_CT_NEW, NFNL_SUBSYS_CTNETLINK},
    messages,
};

use crate::{hex, recorded};

/// The listing of an address's records as bytes, and the kernel's answer to
/// it, recorded from a namespace where `10.250.1.1` had sent a UDP datagram,
/// opened a TCP connection, and sent a datagram that a table put in zone 7:
/// each record's protocol, addresses, ports, and zone. Then the deletion of
/// the first, and the deletion of the one in zone 7, with its zone named.
/// Each deletion names the record's tuple and its id as the kernel gave them.
/// A record with no id is refused, since its deletion could not tell it from
/// a newer one. A record of the IPv6 family, 10, is none, since its
/// addresses are not IPv4 addresses, and a record with no header is refused.
#[test]
fn lists_and_deletes_records() -> Result<(), Box<dyn Error>> {
    let mut read = String::new();
    writeln!(
        read,
        "list_records 10.250.1.1:\n{}",
        hex(&list_records("10.250.1.1".parse()?).bytes(1)?)
    )?;
    let mut first = None;
    let mut zoned = None;
    for bytes in recorded(include_str!("recorded/conntrack.hex"))? {
        for message in messages(&bytes) {
            let message = message?;
            match Record::read(&message)? {
                Some(record) => {
                    writeln!(
                        read,
                        "record: {:?}, zone {:?}",
                        record.summary()?,
                        record.zone
                    )?;
                    if record.zone.is_some() {
                        zoned = Some(record.clone());
                    }
                    first.get_or_insert(record);
                }
                None => writeln!(read, "{:?}", message.answer()?)?,
            }
        }
    }
    let first = first.ok_or("no record")?;
    writeln!(
        read,
        "delete_record:\n{}",
        hex(&delete_record(&first).bytes(1)?)
    )?;
    let zoned = zoned.ok_or("no record in a zone")?;
    writeln!(
        read,
        "delete_record, of the record in zone 7:\n{}",
        hex(&delete_record(&zoned).bytes(1)?)
    )?;
    let mut tuple_only = Request::new(
        (NFNL_SUBSYS_CTNETLINK << 8) | IPCTNL_MSG_CT_NEW,
        0,
        &[2, 0, 0, 0],
    );
    tuple_only.begin_nested(CTA_TUPLE_ORIG).end_nested();
    let bytes = tuple_only.bytes(1)?;
    let message = messages(&bytes).next().ok_or("no message")??;
    writeln!(read, "a record with no id: {:?}", Record::read(&message))?;
    let mut six = Request::new(
        (NFNL_SUBSYS_CTNETLINK << 8) | IPCTNL_MSG_CT_NEW,
        0,
        &[10, 0, 0, 0],
    );
    six.begin_nested(CTA_TUPLE_ORIG).end_nested();
    six.attribute(CTA_ID, &[0, 0, 0, 1]);
    let bytes = six.bytes(1)?;
    let message = messages(&bytes).next().ok_or("no message")??;
    writeln!(read, "a record of IPv6: {:?}", Record::read(&message))?;
    let empty = Request::new((NFNL_SUBSYS_CTNETLINK << 8) | IPCTNL_MSG_CT_NEW, 0, &[]).bytes(1)?;
    let message = messages(&empty).next().ok_or("no message")??;
    writeln!(
        read,
        "a record with no header: {:?}",
        Record::read(&message)
    )?;
    assert_snapshot!(read, @r#"
    list_records 10.250.1.1:
    38 00 00 00 01 01 01 03 01 00 00 00 00 00 00 00
    02 00 00 00 10 00 01 80 0c 00 01 80 08 00 01 00
    0a fa 01 01 14 00 19 80 08 00 01 00 01 00 00 00
    08 00 02 00 00 00 00 00

    record: Summary { protocol: Some(17), source: Some(10.250.1.1), destination: Some(10.250.1.3), source_port: Some(4001), destination_port: Some(5300) }, zone None
    record: Summary { protocol: Some(6), source: Some(10.250.1.1), destination: Some(10.250.1.3), source_port: Some(4100), destination_port: Some(5301) }, zone None
    record: Summary { protocol: Some(17), source: Some(10.250.1.1), destination: Some(10.250.1.3), source_port: Some(4002), destination_port: Some(5302) }, zone Some([0, 7])
    Some(Done)
    delete_record:
    50 00 00 00 02 01 05 00 01 00 00 00 00 00 00 00
    02 00 00 00 34 00 01 80 14 00 01 80 08 00 01 00
    0a fa 01 01 08 00 02 00 0a fa 01 03 1c 00 02 80
    05 00 01 00 11 00 00 00 06 00 02 00 0f a1 00 00
    06 00 03 00 14 b4 00 00 08 00 0c 00 ce bd 19 17

    delete_record, of the record in zone 7:
    58 00 00 00 02 01 05 00 01 00 00 00 00 00 00 00
    02 00 00 00 34 00 01 80 14 00 01 80 08 00 01 00
    0a fa 01 01 08 00 02 00 0a fa 01 03 1c 00 02 80
    05 00 01 00 11 00 00 00 06 00 02 00 0f a2 00 00
    06 00 03 00 14 b6 00 00 08 00 0c 00 7f d1 fb d4
    06 00 12 00 00 07 00 00

    a record with no id: Err(Short("a record's tuple and id"))
    a record of IPv6: Ok(None)
    a record with no header: Err(Short("a record's header"))
    "#);
    Ok(())
}

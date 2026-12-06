//! Connection tracking's messages (`NETLINK_NETFILTER`): the listing of the
//! records whose source is one address, and the deletion of each. At a
//! pod's end pamird deletes its address's records, so that a late reply to
//! the dead pod reaches no pod given the address later.

use std::net::Ipv4Addr;

use crate::{
    Message, ReadError, Request, attributes,
    kernel::{
        AF_INET, CTA_FILTER, CTA_FILTER_F_CTA_IP_SRC, CTA_FILTER_ORIG_FLAGS,
        CTA_FILTER_REPLY_FLAGS, CTA_ID, CTA_IP_V4_DST, CTA_IP_V4_SRC, CTA_PROTO_DST_PORT,
        CTA_PROTO_NUM, CTA_PROTO_SRC_PORT, CTA_TUPLE_IP, CTA_TUPLE_ORIG, CTA_TUPLE_PROTO, CTA_ZONE,
        IPCTNL_MSG_CT_DELETE, IPCTNL_MSG_CT_GET, IPCTNL_MSG_CT_NEW, NFNL_SUBSYS_CTNETLINK,
        NLM_F_ACK, NLM_F_DUMP, NLM_F_REQUEST,
    },
};

/// Connection tracking's own header: the family, the version, and a zero.
const HEADER: [u8; 4] = [AF_INET, 0, 0, 0];

/// The type of a connection tracking message of number `number`.
fn kind(number: u16) -> u16 {
    (NFNL_SUBSYS_CTNETLINK << 8) | number
}

/// Asks for the records whose original source is `source`. The kernel
/// filters them itself, from Linux 5.8.
pub fn list_records(source: Ipv4Addr) -> Request {
    let mut request = Request::new(kind(IPCTNL_MSG_CT_GET), NLM_F_REQUEST | NLM_F_DUMP, &HEADER);
    request.begin_nested(CTA_TUPLE_ORIG);
    request.begin_nested(CTA_TUPLE_IP);
    request.attribute(CTA_IP_V4_SRC, &source.octets());
    request.end_nested();
    request.end_nested();
    request.begin_nested(CTA_FILTER);
    request.attribute_u32(CTA_FILTER_ORIG_FLAGS, CTA_FILTER_F_CTA_IP_SRC);
    request.attribute_u32(CTA_FILTER_REPLY_FLAGS, 0);
    request.end_nested();
    request
}

/// A connection's record, as much as its deletion needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// The original direction's attributes, as the kernel gave them.
    pub tuple: Vec<u8>,
    /// The record's id, as the kernel gave it.
    pub id: [u8; 4],
    /// The record's zone, where it is in one other than the default, as the
    /// kernel gave it. A deletion names it, or finds no record.
    pub zone: Option<Vec<u8>>,
}

impl Record {
    /// Reads a record from a listing. A message of another kind, or a
    /// record of another family than IPv4, is none.
    pub fn read(message: &Message<'_>) -> Result<Option<Record>, ReadError> {
        if message.kind != kind(IPCTNL_MSG_CT_NEW) {
            return Ok(None);
        }
        let family = message
            .body
            .first()
            .ok_or(ReadError::Short("a record's header"))?;
        if *family != AF_INET {
            return Ok(None);
        }
        let mut tuple = None;
        let mut id = None;
        let mut zone = None;
        for attribute in attributes(message.body.get(HEADER.len()..).unwrap_or(&[])) {
            let attribute = attribute?;
            match attribute.kind {
                CTA_TUPLE_ORIG => tuple = Some(attribute.value.to_vec()),
                CTA_ZONE => zone = Some(attribute.value.to_vec()),
                CTA_ID => {
                    id = Some(
                        attribute
                            .value
                            .try_into()
                            .map_err(|_| ReadError::Size("a record's id"))?,
                    );
                }
                _ => {}
            }
        }
        let (Some(tuple), Some(id)) = (tuple, id) else {
            return Err(ReadError::Short("a record's tuple and id"));
        };
        Ok(Some(Record { tuple, id, zone }))
    }

    /// The record's protocol, addresses, and ports, for a report or a test.
    pub fn summary(&self) -> Result<Summary, ReadError> {
        let mut summary = Summary::default();
        for attribute in attributes(&self.tuple) {
            let attribute = attribute?;
            match attribute.kind {
                CTA_TUPLE_IP => {
                    for address in attributes(attribute.value) {
                        let address = address?;
                        let octets = || -> Result<[u8; 4], ReadError> {
                            address
                                .value
                                .try_into()
                                .map_err(|_| ReadError::Size("an address"))
                        };
                        match address.kind {
                            CTA_IP_V4_SRC => summary.source = Some(Ipv4Addr::from(octets()?)),
                            CTA_IP_V4_DST => summary.destination = Some(Ipv4Addr::from(octets()?)),
                            _ => {}
                        }
                    }
                }
                CTA_TUPLE_PROTO => {
                    for field in attributes(attribute.value) {
                        let field = field?;
                        let port = || -> Result<u16, ReadError> {
                            let bytes: [u8; 2] = field
                                .value
                                .try_into()
                                .map_err(|_| ReadError::Size("a port"))?;
                            Ok(u16::from_be_bytes(bytes))
                        };
                        match field.kind {
                            CTA_PROTO_NUM => summary.protocol = field.value.first().copied(),
                            CTA_PROTO_SRC_PORT => summary.source_port = Some(port()?),
                            CTA_PROTO_DST_PORT => summary.destination_port = Some(port()?),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(summary)
    }
}

/// A record's protocol, addresses, and ports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// The protocol's number: 6 for TCP, 17 for UDP.
    pub protocol: Option<u8>,
    /// Who opened the connection.
    pub source: Option<Ipv4Addr>,
    /// To whom.
    pub destination: Option<Ipv4Addr>,
    /// The source port.
    pub source_port: Option<u16>,
    /// The destination port.
    pub destination_port: Option<u16>,
}

/// Deletes `record`. It names the record's id too, so a newer record with
/// the same addresses and ports is left alone: the kernel answers that one
/// with `ENOENT`.
pub fn delete_record(record: &Record) -> Request {
    let mut request = Request::new(
        kind(IPCTNL_MSG_CT_DELETE),
        NLM_F_REQUEST | NLM_F_ACK,
        &HEADER,
    );
    request.begin_nested(CTA_TUPLE_ORIG);
    request.raw(&record.tuple);
    request.end_nested();
    request.attribute(CTA_ID, &record.id);
    if let Some(zone) = &record.zone {
        request.attribute(CTA_ZONE, zone);
    }
    request
}

//! Pamir's wire format: names as every Pamir program reads them, the frames
//! netshim and the relay exchange, the stamp the relay writes at the start of
//! a connection it delivers, and the definitions pamird writes for a pod's
//! netshim.
//!
//! Nothing here reads a socket or waits: each reader takes bytes its caller
//! has read. netshim links this crate into a static program, so it depends
//! on nothing. See `docs/reference/internals/wire-format.md`.

pub mod definitions;
pub mod frame;
pub mod name;
pub mod stamp;

/// Encodes a length as two bytes. The types being written keep every length far
/// below the limit, so the cap is never reached.
fn two_bytes(length: usize) -> [u8; 2] {
    u16::try_from(length).unwrap_or(u16::MAX).to_be_bytes()
}

/// Writes a name as one byte holding its length, then its bytes. A name's type
/// limits it to 253 bytes.
fn write_name(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(u8::try_from(bytes.len()).unwrap_or(u8::MAX));
    out.extend_from_slice(bytes);
}

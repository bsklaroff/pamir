//! Pamir's wire protocol: the frames netshim and the relay exchange, the stamp
//! the relay writes at the start of a connection it delivers, the definitions
//! pamird writes for a pod's netshim, and the code that carries connections
//! for netshim and the relay.
//!
//! The readers of frames, stamps, and definitions read no socket and wait for
//! nothing: each takes bytes its caller has read. The pool, the carrying of a
//! connection, and the reading of a frame off a socket run on the single event
//! loop of netshim or the relay. See
//! `docs/reference/internals/wire-protocol.md`.

pub mod carry;
pub mod definitions;
pub mod frame;
pub mod pool;
pub mod socket;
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

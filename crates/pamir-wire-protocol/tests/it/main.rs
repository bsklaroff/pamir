//! Integration tests of `pamir-wire-protocol`, through the interface netshim, the
//! relay, and pamird use.

mod carry;
mod definitions;
mod frame;
mod pool;
mod socket;
mod stamp;

use std::io;

use tokio::net::{TcpListener, TcpStream};

/// Formats bytes for a snapshot: two hex digits each, sixteen to a line.
fn hex(bytes: &[u8]) -> String {
    let mut text = String::new();
    for line in bytes.chunks(16) {
        let line: Vec<String> = line.iter().map(|byte| format!("{byte:02x}")).collect();
        text.push_str(&line.join(" "));
        text.push('\n');
    }
    text
}

/// A connected pair of loopback TCP sockets, as netshim holds for a dialed
/// connection and for a port listener's delivery.
async fn tcp_pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let dialed = TcpStream::connect(listener.local_addr()?).await?;
    let (accepted, _) = listener.accept().await?;
    Ok((dialed, accepted))
}

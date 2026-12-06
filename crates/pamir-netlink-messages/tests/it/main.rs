//! Integration tests of `pamir-netlink-messages`: each request built as
//! bytes, and each reader on answers the kernel gave, recorded under
//! `recorded/` one message to a line.

mod conntrack;
mod message;
mod nftables;
mod recording;
mod route;

use recording::recorded;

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

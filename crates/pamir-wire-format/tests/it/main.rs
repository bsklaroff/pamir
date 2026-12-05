//! Integration tests of `pamir-wire-format`, through the interface netshim, the
//! relay, and pamird use.

mod definitions;
mod frame;
mod name;
mod stamp;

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

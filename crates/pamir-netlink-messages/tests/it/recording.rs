//! Reading the recordings under `recorded/`. The tests of `pamir-netwall`
//! read them too, and take this module by its path.

/// The messages of a recording, one written as hex on each line.
pub(crate) fn recorded(text: &str) -> Result<Vec<Vec<u8>>, String> {
    text.lines()
        .map(|line| {
            if line.len() % 2 != 0 {
                return Err(format!("{line}: an odd number of hex digits"));
            }
            line.as_bytes()
                .chunks(2)
                .map(|pair| {
                    let digits =
                        str::from_utf8(pair).map_err(|error| format!("{line}: {error}"))?;
                    u8::from_str_radix(digits, 16).map_err(|error| format!("{line}: {error}"))
                })
                .collect()
        })
        .collect()
}

use std::{error::Error, fmt::Write, fs::File};

use insta::assert_snapshot;
use pamir_image_store::reserve::{Free, Reserve, Writes, free_bytes, may_begin};

/// An operation may begin unless a filesystem that takes its writes has
/// less than the reserve free. A push writes content, an unpack snapshots,
/// and a pull from outside both.
#[test]
fn an_operation_begins_only_with_the_reserve_free() -> Result<(), Box<dyn Error>> {
    let reserve = Reserve::from_bytes(100);
    let mut outcomes = String::new();
    writeln!(outcomes, "default: {} bytes", Reserve::DEFAULT.bytes())?;
    for free in [
        Free {
            content: 101,
            snapshots: 101,
        },
        Free {
            content: 100,
            snapshots: 100,
        },
        Free {
            content: 99,
            snapshots: 100,
        },
        Free {
            content: 100,
            snapshots: 99,
        },
        Free {
            content: 99,
            snapshots: 99,
        },
    ] {
        writeln!(
            outcomes,
            "{free:?}: content {}, snapshots {}, both {}",
            may_begin(Writes::Content, free, reserve),
            may_begin(Writes::Snapshots, free, reserve),
            may_begin(Writes::Both, free, reserve)
        )?;
    }
    assert_snapshot!(outcomes, @"
    default: 5000000000 bytes
    Free { content: 101, snapshots: 101 }: content true, snapshots true, both true
    Free { content: 100, snapshots: 100 }: content true, snapshots true, both true
    Free { content: 99, snapshots: 100 }: content false, snapshots true, both false
    Free { content: 100, snapshots: 99 }: content true, snapshots false, both false
    Free { content: 99, snapshots: 99 }: content false, snapshots false, both false
    ");
    Ok(())
}

/// The free space of a directory's filesystem reads. The count depends on
/// the machine, so the test asks only that the call succeeds on a real
/// directory, and checks no count. The directory is under `target/`, since
/// `/tmp` may have a small quota.
#[test]
fn free_space_is_read_for_a_directory() -> Result<(), Box<dyn Error>> {
    free_bytes(File::open(env!("CARGO_TARGET_TMPDIR"))?)?;
    Ok(())
}

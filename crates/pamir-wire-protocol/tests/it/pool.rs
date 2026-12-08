use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_wire_protocol::pool::{Pool, PoolSettings};
use rustix::{
    io::{read, write},
    pipe::fcntl_getpipe_size,
};

/// A pool keeps one spare. A pipe given back while the spare is there is
/// closed, and a pipe dropped while it still holds bytes is closed too.
#[test]
fn a_pool_keeps_one_spare() -> Result<(), Box<dyn Error>> {
    let pool = Pool::new(PoolSettings {
        pipe_size: None,
        close_spare_when_idle: false,
    });
    let mut counts = String::new();
    writeln!(counts, "new: {:?}", pool.counts())?;
    let first = pool.take()?;
    let second = pool.take()?;
    writeln!(counts, "two lent: {:?}", pool.counts())?;
    first.give_back();
    writeln!(counts, "one back: {:?}", pool.counts())?;
    second.give_back();
    writeln!(counts, "both back: {:?}", pool.counts())?;
    let spare = pool.take()?;
    writeln!(counts, "the spare lent: {:?}", pool.counts())?;
    drop(spare);
    writeln!(counts, "dropped full: {:?}", pool.counts())?;
    assert_snapshot!(counts, @"
    new: PoolCounts { connections: 0, pipes_holding_bytes: 0, spare: false, pipes_made: 0, pipes_given_small: 0 }
    two lent: PoolCounts { connections: 0, pipes_holding_bytes: 2, spare: false, pipes_made: 2, pipes_given_small: 0 }
    one back: PoolCounts { connections: 0, pipes_holding_bytes: 1, spare: true, pipes_made: 2, pipes_given_small: 0 }
    both back: PoolCounts { connections: 0, pipes_holding_bytes: 0, spare: true, pipes_made: 2, pipes_given_small: 0 }
    the spare lent: PoolCounts { connections: 0, pipes_holding_bytes: 1, spare: false, pipes_made: 2, pipes_given_small: 0 }
    dropped full: PoolCounts { connections: 0, pipes_holding_bytes: 0, spare: false, pipes_made: 2, pipes_given_small: 0 }
    ");
    Ok(())
}

/// A pipe is grown to the size the settings name, and one that cannot be
/// grown is used as it is: no kernel grants a pipe of a terabyte to anyone.
#[test]
fn a_pipe_that_cannot_grow_is_used_as_it_is() -> Result<(), Box<dyn Error>> {
    let grown = Pool::new(PoolSettings {
        pipe_size: Some(256 * 1024),
        close_spare_when_idle: false,
    })
    .take()?;
    assert_eq!(fcntl_getpipe_size(grown.pipe().write_end())?, 256 * 1024);

    let refused = Pool::new(PoolSettings {
        pipe_size: Some(1 << 40),
        close_spare_when_idle: false,
    })
    .take()?;
    let pipe = refused.pipe();
    assert_eq!(pipe.size(), fcntl_getpipe_size(pipe.write_end())?);
    write(pipe.write_end(), b"moves")?;
    let mut moved = [0; 5];
    read(pipe.read_end(), &mut moved)?;
    assert_eq!(&moved, b"moves");
    Ok(())
}

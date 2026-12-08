//! The names netshim gives addresses, where the pod has an egress proxy. A
//! name is given an address of `240.0.0.0/8` once, and keeps it for the pod's
//! life, and no other name is ever given that address. So the names are a
//! list in the order they were given, where a name's place is its address,
//! and an index from a name to its place. The list and the index share each
//! name, so it is kept once.
//!
//! The names are kept in a file in the netshim directory too, a name to a line,
//! in the order given, so a netshim started again gives each name the address
//! it had. A new name's line is written after the last whole line before its
//! answer is sent, and no whole line is rewritten. A line written in part
//! has no end, and the next line is written over it.

use std::{
    collections::HashMap,
    fs::{File, OpenOptions, Permissions},
    io::{self, Read},
    net::Ipv4Addr,
    num::NonZeroU32,
    os::unix::fs::{FileExt, PermissionsExt},
    path::Path,
    rc::Rc,
};

use pamir_identifiers::Hostname;

/// The names file's name in the netshim directory.
pub const NAMES_FILE: &str = "names";

/// The first address given. `240.0.0.0` is never given, so a pod's network may
/// hold it.
const FIRST: u32 = u32::from_be_bytes([240, 0, 0, 1]);

/// The most names the block holds: every address of `240.0.0.0/8` but the
/// first and the last.
const MOST: u32 = (1 << 24) - 2;

/// The reason a new name was given no address.
#[derive(Debug)]
pub enum Refused {
    /// The pod has as many names as its limit.
    AtLimit { limit: u32 },
    /// The names file could not take the name.
    NotRecorded(io::Error),
}

/// The names given addresses, in the order given.
#[derive(Debug)]
pub struct Names {
    /// Each place's name. A line of the names file that does not read as a
    /// name keeps its place, with no name.
    given: Vec<Option<Rc<Hostname>>>,
    places: HashMap<Rc<Hostname>, u32>,
    limit: u32,
    file: NamesFile,
}

/// The names file, and the length of its whole lines.
#[derive(Debug)]
struct NamesFile {
    file: File,
    length: u64,
}

impl Names {
    /// The names in the file at `path`, kept there from here on. A file that
    /// is not there is made. A last line with no end, cut by a kill or
    /// written in part, is dropped, with the file cut back to the line before
    /// it. `limit` is the egress proxy's limit, held to what the block holds.
    pub fn open(path: &Path, limit: NonZeroU32) -> io::Result<Names> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.set_permissions(Permissions::from_mode(0o600))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let whole = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |end| end + 1);
        let length = u64::try_from(whole).unwrap_or(u64::MAX);
        if whole < bytes.len() {
            file.set_len(length)?;
        }
        let mut names = Names {
            given: Vec::new(),
            places: HashMap::new(),
            limit: limit.get().min(MOST),
            file: NamesFile { file, length },
        };
        for line in bytes
            .get(..whole)
            .unwrap_or_default()
            .split_inclusive(|byte| *byte == b'\n')
        {
            let name = line
                .strip_suffix(b"\n")
                .and_then(|line| Hostname::try_from(line).ok());
            names.record(name.map(Rc::new));
        }
        Ok(names)
    }

    /// The address of `name`, given now where it has none.
    pub fn address(&mut self, name: &Hostname) -> Result<Ipv4Addr, Refused> {
        if let Some(place) = self.places.get(name) {
            return Ok(address(*place));
        }
        if self.given.len() >= usize::try_from(self.limit).unwrap_or(usize::MAX) {
            return Err(Refused::AtLimit { limit: self.limit });
        }
        let NamesFile { file, length } = &mut self.file;
        let line = format!("{name}\n");
        // A line written in part is past `length`, so the next line is
        // written over it, and a netshim started again drops it.
        if let Err(error) = file.write_all_at(line.as_bytes(), *length) {
            return Err(Refused::NotRecorded(error));
        }
        *length += u64::try_from(line.len()).unwrap_or(u64::MAX);
        Ok(address(self.record(Some(Rc::new(name.clone())))))
    }

    /// The name given `address`, if any.
    pub fn name(&self, address: Ipv4Addr) -> Option<&Hostname> {
        let place = u32::from(address).checked_sub(FIRST)?;
        self.given.get(usize::try_from(place).ok()?)?.as_deref()
    }

    /// Gives the next place to `name`, and returns it.
    fn record(&mut self, name: Option<Rc<Hostname>>) -> u32 {
        let place = u32::try_from(self.given.len()).unwrap_or(u32::MAX);
        if let Some(name) = &name {
            self.places.entry(Rc::clone(name)).or_insert(place);
        }
        self.given.push(name);
        place
    }
}

/// The address of a place.
fn address(place: u32) -> Ipv4Addr {
    Ipv4Addr::from(FIRST.saturating_add(place))
}

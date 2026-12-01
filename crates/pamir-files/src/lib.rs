//! The formats of the files Pamir's services leave for each other under
//! `/run/pamir`: what pamird writes for the relay and for the registry, and
//! the status the relay writes back for each pod's start.
//!
//! The three are restarted apart, so one may run an older version than
//! another, and each file carries the version of its format.
//!
//! netshim reads none of these files, and does not depend on this crate.

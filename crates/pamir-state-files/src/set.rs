//! Lists that are sets. A writer writes one sorted, and a reader refuses one
//! that repeats an entry or is out of order, so one value has one sequence
//! of bytes. A reader refuses the first through a value's constructor, and
//! the second when what the value writes is not the file.

use std::cmp::Ordering;

use crate::ShapeError;

/// Sorts a set's entries. Fails if two are one.
pub(crate) fn sort<T>(
    entries: &mut [T],
    set: &'static str,
    order: impl Fn(&T, &T) -> Ordering,
    entry: impl Fn(&T) -> String,
) -> Result<(), ShapeError> {
    entries.sort_by(&order);
    for pair in entries.windows(2) {
        if let [first, second] = pair
            && order(first, second) == Ordering::Equal
        {
            return Err(ShapeError::Repeated {
                set,
                entry: entry(first),
            });
        }
    }
    Ok(())
}

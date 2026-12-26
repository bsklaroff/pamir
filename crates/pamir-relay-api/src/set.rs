//! Lists that are sets. A message's list is in any order, and a value holds it
//! sorted, so two messages that name the same set give equal values.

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

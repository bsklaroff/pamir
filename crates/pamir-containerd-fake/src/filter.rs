//! The part of containerd's filter syntax that Pamir writes (containerd's
//! source, `pkg/filters`): a field's path, `==`, and a value, with names and
//! values bare or in double quotes. A list of filters matches an object that
//! matches any. A path with an unquoted `/` or `|` and no second to end it
//! is refused as containerd refuses it. Every other form is unimplemented.

use tonic::Status;

use crate::state::Labels;

/// One filter: a field's path and the value the field has to have.
struct Filter {
    path: Vec<String>,
    value: String,
}

/// A list of filters, as a request carries them.
pub(crate) struct Filters(Vec<Filter>);

impl Filters {
    /// Reads the filters of a request, each on one of the `fields` the
    /// fake models for the request's records.
    pub(crate) fn parse(filters: &[String], fields: &[&str]) -> Result<Filters, Status> {
        let parsed = filters
            .iter()
            .map(|filter| parse(filter))
            .collect::<Result<Vec<Filter>, Status>>()?;
        let modeled = parsed.iter().all(|filter| {
            filter
                .path
                .first()
                .is_some_and(|name| fields.contains(&name.as_str()))
        });
        if !modeled {
            return Err(Status::unimplemented(format!(
                "the fake filters on {} alone",
                fields.join(", ")
            )));
        }
        Ok(Filters(parsed))
    }

    /// Returns `true` if an object matches. `field` gives the object's value
    /// at a path, or `None` where the object has no such field.
    pub(crate) fn matches(&self, field: impl Fn(&[String]) -> Option<String>) -> bool {
        self.0.is_empty()
            || self
                .0
                .iter()
                .any(|filter| field(&filter.path).as_ref() == Some(&filter.value))
    }
}

fn unmodeled_form() -> Status {
    Status::unimplemented("the fake reads a filter as `field==\"value\"` alone")
}

/// containerd's refusal of a filter whose quote at `place` has no end. A
/// filter with a second such quote reads otherwise in containerd, and is
/// unimplemented.
fn unterminated(filter: &str, place: usize, quote: char) -> Status {
    let (before, after) = filter.split_at(place);
    let after = after.get(quote.len_utf8()..).unwrap_or_default();
    if after.contains(quote) {
        return unmodeled_form();
    }
    Status::invalid_argument(format!(
        "filters: parse error: [{before} >|{quote}|< {after}]: quoted literal not terminated: \
         invalid argument: invalid argument"
    ))
}

/// Reads one filter.
fn parse(filter: &str) -> Result<Filter, Status> {
    let (path_text, value_text) = filter.split_once("==").ok_or_else(unmodeled_form)?;
    let mut path = Vec::new();
    let mut rest = path_text;
    loop {
        let (name, after) = if let Some(quoted) = rest.strip_prefix('"') {
            let (name, after) = quoted.split_once('"').ok_or_else(unmodeled_form)?;
            if name.contains('\\') {
                return Err(unmodeled_form());
            }
            (name, after)
        } else {
            let end = rest
                .find(|character: char| !character.is_ascii_alphanumeric() && character != '_')
                .unwrap_or(rest.len());
            let (name, after) = rest.split_at(end);
            if let Some(quote) = after
                .chars()
                .next()
                .filter(|next| matches!(next, '/' | '|'))
            {
                return Err(unterminated(filter, path_text.len() - after.len(), quote));
            }
            if name.is_empty() {
                return Err(unmodeled_form());
            }
            (name, after)
        };
        path.push(name.to_owned());
        match after.strip_prefix('.') {
            Some(after) => rest = after,
            None if after.is_empty() => break,
            None => return Err(unmodeled_form()),
        }
    }
    let bare = !value_text.is_empty()
        && !value_text.contains(|character: char| character == ',' || character.is_whitespace())
        && !value_text.starts_with(['"', '/', '|', '=', '!', '~', '.']);
    let value = match value_text.strip_prefix('"') {
        Some(quoted) => quoted
            .strip_suffix('"')
            .filter(|inner| !inner.contains(['"', '\\']))
            .ok_or_else(unmodeled_form)?,
        None if bare => value_text,
        None => return Err(unmodeled_form()),
    };
    Ok(Filter {
        path,
        value: value.to_owned(),
    })
}

/// Gives a label's value for a path that names one: `labels` and a key.
/// containerd joins the names after `labels` with dots, so `labels.a.b`
/// names the label `a.b`, and finds no label in a record with none
/// (containerd's source, `core/metadata/adaptors.go`, `checkMap`).
pub(crate) fn label(labels: &Labels, path: &[String]) -> Option<String> {
    labels
        .get(&path.get(1..).unwrap_or_default().join("."))
        .cloned()
}

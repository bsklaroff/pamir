//! The checks and the tools for pamird's records, which hold each role's
//! schema to the schemas its migrations registered: `check-records`,
//! `new-migration`, which appends a migration to a role's list and registers
//! the role's schema, and `register-schema`, which registers it again for the
//! latest migration. See `docs/reference/internals/records.md`.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};

use clap::ValueEnum;
use pamir_database::{Migration, Records};
use pamir_records::{control::Control, worker::Worker};
use prost_reflect::{prost::Message, prost_types::FileDescriptorSet};
use time::{OffsetDateTime, UtcOffset};

/// The records' `buf` module, from the repository's root.
const MODULE: &str = "crates/pamir-records/proto";

/// The rules under which one schema reads the records of another. Records are
/// only ever stored in protobuf's binary encoding, so a field may be renamed,
/// but a field's type never changes, even where the wire allows it: prost reads
/// a value stored as an `int64` into an `int32` by cutting it short, with no
/// error. A registered schema is an image, which carries no `buf.yaml`, so the
/// rules are given here.
const READS: &str = r#"{"version":"v2","breaking":{"use":["WIRE","FIELD_SAME_TYPE"]}}"#;

/// The rules under which one schema reads the records of another whole, to
/// write them back as they were: [`READS`], and a field's presence the same. A
/// field given `optional` tells a value of zero from no value, and a build
/// without it writes back zero as no value.
const READS_WHOLE: &str =
    r#"{"version":"v2","breaking":{"use":["WIRE","FIELD_SAME_TYPE","FIELD_SAME_CARDINALITY"]}}"#;

/// Where the tree's schemas are built for a check, from the repository's root.
const BUILT: &str = "target/pamir-dev";

/// A role of pamird, with records of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Role {
    Control,
    Worker,
}

impl Role {
    const ALL: [Role; 2] = [Role::Control, Role::Worker];

    fn name(self) -> &'static str {
        match self {
            Role::Control => "control",
            Role::Worker => "worker",
        }
    }

    /// The role's migrations, as this program was built with them.
    fn migrations(self) -> &'static [Migration] {
        match self {
            Role::Control => Control::MIGRATIONS,
            Role::Worker => Worker::MIGRATIONS,
        }
    }

    /// The directory of the role's `.proto` files, from the repository's root.
    fn schema(self) -> String {
        format!("{MODULE}/pamir/records/{}", self.name())
    }

    /// The role's list of migrations, from the repository's root.
    fn list(self) -> String {
        format!("crates/pamir-records/src/{}/migrations.rs", self.name())
    }

    /// The directory of the schemas the role's migrations registered, from
    /// the repository's root.
    fn registered(self) -> String {
        format!("crates/pamir-records/schemas/{}", self.name())
    }

    /// The schema a migration of the role registered, from the repository's
    /// root.
    fn image(self, id: &str) -> String {
        format!("{}/{id}.binpb", self.registered())
    }
}

/// The findings of the check for one role.
#[derive(Clone, Debug)]
struct Found {
    /// Registered schemas whose ids are not in the role's list.
    unlisted: Vec<String>,
    /// The latest migration's schema reads the records of the one before it,
    /// or it is the role's first.
    chained: bool,
    /// Kinds whose field in `Record` has another name than in the schema
    /// before, as `<number>: <before> to <after>`.
    renamed: Vec<String>,
    /// The tree's schema reads the records of the latest migration's.
    forward: bool,
    /// The latest migration's builds read the tree's records whole.
    swapped: bool,
}

/// A change to a role's records that `verdict` refuses.
#[derive(Debug)]
enum Refusal {
    /// A registered schema has no migration in the list.
    Unlisted,
    /// The latest migration's schema cannot read the records of the one
    /// before it.
    Unchained,
    /// A kind's field in `Record` was renamed, which renames the kind's table.
    Renamed,
    /// The tree cannot read the records of the latest migration's builds.
    Unreadable,
    /// The latest migration's builds could not read the tree's records whole.
    Unregistered,
}

/// Whether a role's records may stand as they do. Every registered schema has
/// its migration, each schema reads the records of the one before it, no kind
/// changes its name, and the tree's schema reads, and is read whole by, the
/// latest one, so a build at the latest schema version reads the records of
/// every other.
fn verdict(found: &Found) -> Result<(), Refusal> {
    if !found.unlisted.is_empty() {
        return Err(Refusal::Unlisted);
    }
    if !found.chained {
        return Err(Refusal::Unchained);
    }
    if !found.renamed.is_empty() {
        return Err(Refusal::Renamed);
    }
    if !found.forward {
        return Err(Refusal::Unreadable);
    }
    if !found.swapped {
        return Err(Refusal::Unregistered);
    }
    Ok(())
}

/// The ids of registered schemas that are not in the list.
fn unlisted(registered: &BTreeSet<String>, listed: &[&str]) -> Vec<String> {
    registered
        .iter()
        .filter(|id| !listed.contains(&id.as_str()))
        .cloned()
        .collect()
}

/// The kinds a role's schema image declares: the fields of the `Record`
/// message in the role's package, by number. A kind's field name is the name
/// of its table in the store.
fn kinds(root: &Path, role: Role, image: &str) -> Result<BTreeMap<i32, String>, Box<dyn Error>> {
    let package = format!("pamir.records.{}", role.name());
    let schema = FileDescriptorSet::decode(fs::read(root.join(image))?.as_slice())?;
    Ok(schema
        .file
        .iter()
        .filter(|file| file.package() == package)
        .flat_map(|file| &file.message_type)
        .filter(|message| message.name() == "Record")
        .flat_map(|message| &message.field)
        .map(|field| (field.number(), field.name().to_owned()))
        .collect())
}

/// The kinds whose number `before` and `after` both declare under other names.
fn renamed(before: &BTreeMap<i32, String>, after: &BTreeMap<i32, String>) -> Vec<String> {
    before
        .iter()
        .filter_map(|(number, was)| {
            let now = after.get(number)?;
            (now != was).then(|| format!("{number}: {was} to {now}"))
        })
        .collect()
}

/// One role's schemas compared: what was found, and what buf reported.
struct Compared {
    found: Found,
    chain: Option<Output>,
    forward: Output,
    swapped: Output,
}

/// Compares the tree's schema of a role, the image `tree`, with the schemas
/// the role's migrations registered, which `ids` lists in order: the latest
/// with the one before it, and the tree with the latest.
fn compare(root: &Path, role: Role, ids: &[&str], tree: &str) -> Result<Compared, Box<dyn Error>> {
    let latest = ids
        .last()
        .map(|latest| role.image(latest))
        .ok_or_else(|| format!("the {} role has no migration", role.name()))?;
    let previous = ids
        .len()
        .checked_sub(2)
        .and_then(|index| ids.get(index))
        .map(|previous| role.image(previous));
    let mut renamed_kinds = renamed(&kinds(root, role, &latest)?, &kinds(root, role, tree)?);
    let chain = match &previous {
        Some(previous) => {
            renamed_kinds.extend(renamed(
                &kinds(root, role, previous)?,
                &kinds(root, role, &latest)?,
            ));
            Some(reads(root, &latest, previous, READS)?)
        }
        None => None,
    };
    let (forward, swapped) = compared(root, tree, &latest)?;
    Ok(Compared {
        found: Found {
            unlisted: unlisted(&registered(root, role)?, ids),
            chained: chain.as_ref().map_or(Ok(true), answer)?,
            renamed: renamed_kinds,
            forward: answer(&forward)?,
            swapped: answer(&swapped)?,
        },
        chain,
        forward,
        swapped,
    })
}

/// Checks each role's records against the schemas its migrations registered,
/// and fails where `verdict` refuses them. The tree's schema is built as an
/// image, as the registered ones are, and `buf breaking` compares images.
pub(crate) fn check(root: &Path) -> Result<(), Box<dyn Error>> {
    for role in Role::ALL {
        let ids: Vec<&str> = role.migrations().iter().map(Migration::id).collect();
        let Some(&latest) = ids.last() else {
            continue;
        };
        let tree = built(root, role)?;
        let Compared {
            found,
            chain,
            forward,
            swapped,
        } = compare(root, role, &ids, &tree)?;
        let Err(refusal) = verdict(&found) else {
            continue;
        };
        let name = role.name();
        let reported = |output: &Output| String::from_utf8_lossy(&output.stdout).into_owned();
        return Err(match refusal {
            Refusal::Unlisted => format!(
                "{} holds schemas of no migration in {}: {:?}. A migration's schema is removed \
                 with its migration",
                role.registered(),
                role.list(),
                found.unlisted
            ),
            Refusal::Unchained => format!(
                "buf reported\n{}the {name} role's latest migration, {latest}, registered a \
                 schema that cannot read the records of the migration before it, as buf reports \
                 above. Change the schema by protobuf's rules, and register it again with \
                 `pamir-dev register-schema {name}`",
                chain.as_ref().map(reported).unwrap_or_default()
            ),
            Refusal::Renamed => format!(
                "the {name} role's `Record` renames kinds, by field number: {:?}. A kind's name \
                 is its table in the store, so a kind keeps its name. A renamed kind is a new \
                 kind under a new number, with a migration whose work moves the records, and \
                 the old number and name reserved",
                found.renamed
            ),
            Refusal::Unreadable => format!(
                "buf reported\n{}this tree's {name} schema cannot read the records of the role's \
                 latest migration, {latest}, as buf reports above: a field's number and type \
                 never change, and a field is added under a new number",
                reported(&forward)
            ),
            Refusal::Unregistered => format!(
                "buf reported\n{}the builds of the {name} role's latest migration, {latest}, \
                 could not read these records whole. buf compares this tree as the older schema \
                 here, and reports above what those builds would lose. Add a migration with \
                 `pamir-dev new-migration {name} <words>`, or, where {latest} is this change's \
                 own, register its schema again with `pamir-dev register-schema {name}`",
                reported(&swapped)
            ),
        }
        .into());
    }
    Ok(())
}

/// The ids of the schemas registered in the role's directory.
fn registered(root: &Path, role: Role) -> Result<BTreeSet<String>, Box<dyn Error>> {
    let mut ids = BTreeSet::new();
    for entry in fs::read_dir(root.join(role.registered()))? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "binpb")
            && let Some(id) = path.file_stem().and_then(|stem| stem.to_str())
        {
            ids.insert(id.to_owned());
        }
    }
    Ok(ids)
}

/// Builds the tree's schema of the role as an image, as a migration registers
/// it, and gives its path from the repository's root.
fn built(root: &Path, role: Role) -> Result<String, Box<dyn Error>> {
    fs::create_dir_all(root.join(BUILT))?;
    let path = format!("{BUILT}/{}.binpb", role.name());
    build(root, role, &path)?;
    Ok(path)
}

/// Builds the role's schema as an image at `output`, from the repository's
/// root, without its comments, which no rule reads.
fn build(root: &Path, role: Role, output: &str) -> Result<(), Box<dyn Error>> {
    let status = Command::new("buf")
        .args(["build", ".", "--path", &role.schema()])
        .args(["--exclude-source-info", "-o", output])
        .current_dir(root)
        .status()?;
    if !status.success() {
        return Err("buf build failed, as it says above".into());
    }
    Ok(())
}

/// Compares the tree's schema with the latest registered one, both images:
/// whether the tree reads the latest one's records, and whether the latest
/// one reads the tree's records whole.
fn compared(root: &Path, tree: &str, latest: &str) -> Result<(Output, Output), Box<dyn Error>> {
    Ok((
        reads(root, tree, latest, READS)?,
        reads(root, latest, tree, READS_WHOLE)?,
    ))
}

/// Runs `buf breaking` on the image `reader` against the image `writer`, under
/// `rules`, to say whether `reader`'s builds read `writer`'s records. An error
/// that stops buf from comparing shows as it happens.
fn reads(root: &Path, reader: &str, writer: &str, rules: &str) -> Result<Output, Box<dyn Error>> {
    Ok(Command::new("buf")
        .args(["breaking", reader, "--against", writer, "--config", rules])
        .current_dir(root)
        .stderr(Stdio::inherit())
        .output()?)
}

/// The answer of `buf breaking`: 0 for no breaking change, and 100 for one.
/// Any other exit is buf's failure.
fn answer(output: &Output) -> Result<bool, String> {
    match output.status.code() {
        Some(0) => Ok(true),
        Some(100) => Ok(false),
        Some(_) | None => Err("buf breaking failed, as it says above".to_owned()),
    }
}

/// Appends a migration to a role's list, with the time it is written in its id
/// and the comment above it, registers the role's schema for it, and gives the
/// id.
pub(crate) fn new_migration(
    root: &Path,
    role: Role,
    words: &str,
    comment: Option<&str>,
) -> Result<String, Box<dyn Error>> {
    let id = migration_id(OffsetDateTime::now_utc(), words)?;
    let list = role.list();
    let path = root.join(&list);
    let comment = comment.unwrap_or("Say what this migration changes.");
    let source = fs::read_to_string(&path)?;
    let appended = appended(&source, &id, comment).map_err(|reason| format!("{list}: {reason}"))?;
    build(root, role, &role.image(&id))?;
    fs::write(&path, appended)?;
    Ok(id)
}

/// Registers the role's schema again for its latest migration, as this program
/// was built with the list, and gives the migration's id.
pub(crate) fn register_schema(root: &Path, role: Role) -> Result<String, Box<dyn Error>> {
    let latest = role
        .migrations()
        .last()
        .map(Migration::id)
        .ok_or_else(|| format!("the {} role has no migration", role.name()))?;
    build(root, role, &role.image(latest))?;
    Ok(latest.to_owned())
}

/// A migration's id: the UTC time it is written, as `YYYYMMDDHHMMSS`, an
/// underscore, and the words, lowercase and joined by underscores.
fn migration_id(now: OffsetDateTime, words: &str) -> Result<String, String> {
    let words: Vec<_> = words
        .split(|character: char| character == '-' || character == '_' || character.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty()
        || words.iter().any(|word| {
            !word
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
    {
        return Err(
            "a migration's words are lowercase letters and digits, such as `pod-labels`".to_owned(),
        );
    }
    let now = now.to_offset(UtcOffset::UTC);
    Ok(format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}_{}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        words.join("_")
    ))
}

/// The width of a line in the list of migrations, as rustfmt keeps code.
const WIDTH: usize = 100;

/// The list of migrations with one more at its end, under the comment, wrapped
/// at [`WIDTH`].
fn appended(source: &str, id: &str, comment: &str) -> Result<String, String> {
    let end = source
        .rfind("\n];")
        .ok_or("it has no list of migrations ending in `];`")?;
    let mut lines = String::new();
    let mut line = String::new();
    for word in comment.split_whitespace() {
        if !line.is_empty() && "    // ".len() + line.len() + 1 + word.len() > WIDTH {
            lines.push_str(&format!("\n    // {line}"));
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if line.is_empty() {
        return Err("a migration's comment says what it changes".to_owned());
    }
    Ok(format!(
        "{}{lines}\n    // {line}\n    migration!(\"{id}\"),{}",
        &source[..end],
        &source[end..]
    ))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, error::Error, fmt::Write, fs};

    use insta::assert_snapshot;
    use tempfile::tempdir;
    use time::{Date, Month, PrimitiveDateTime, Time, UtcOffset};

    use super::{Found, MODULE, Role, appended, build, compare, migration_id, unlisted, verdict};

    /// A schema with a kind of each shape the changes below need: a field of
    /// each kind of value, and an enum.
    const BASE: &str = "syntax = \"proto3\";

package pamir.records.control;

message Record {
  Pod pod = 1;
  Node node = 2;
}

message Pod {
  string name = 1;
  int64 size = 2;
  State state = 3;
}

message Node {
  string name = 1;
}

enum State {
  STATE_UNSPECIFIED = 0;
  STATE_RUNNING = 1;
}
";

    /// The id under which the tests register `BASE`.
    const BASE_ID: &str = "20261213120000_base";

    /// Each change a role's schema may make meets the verdict the records'
    /// documentation gives it, when the check compares it with `BASE`,
    /// registered as the role's one migration: a field renamed passes, a
    /// change that older builds read but not whole takes a migration, and a
    /// change the tree cannot read, or a kind renamed, is refused. Each schema
    /// is built as an image, as a migration registers it. It runs `buf` 46
    /// times, so it takes several seconds, and needs `buf` installed, which
    /// `just proto` requires and runs it.
    #[test]
    #[ignore = "runs buf, which `just proto` requires"]
    fn holds_each_change_to_the_migration_it_takes() -> Result<(), Box<dyn Error>> {
        let directory = tempdir()?;
        let root = directory.path();
        fs::write(
            root.join("buf.yaml"),
            format!("version: v2\nmodules:\n  - path: {MODULE}\n"),
        )?;
        let schema = root.join(Role::Control.schema());
        fs::create_dir_all(&schema)?;
        fs::create_dir_all(root.join(Role::Control.registered()))?;
        let file = schema.join("control.proto");
        fs::write(&file, BASE)?;
        build(root, Role::Control, &Role::Control.image(BASE_ID))?;
        let mut seen = String::new();
        for (change, from, to) in [
            ("unchanged", "string name = 1;", "string name = 1;"),
            ("a field renamed", "int64 size = 2;", "int64 bytes = 2;"),
            (
                "a field added",
                "State state = 3;",
                "State state = 3;\n  string node = 4;",
            ),
            (
                "an enum value added",
                "STATE_RUNNING = 1;",
                "STATE_RUNNING = 1;\n  STATE_ENDED = 2;",
            ),
            (
                "a field removed, its number and name reserved",
                "  int64 size = 2;\n",
                "  reserved 2;\n  reserved \"size\";\n",
            ),
            (
                "a field removed, nothing reserved",
                "  int64 size = 2;\n",
                "",
            ),
            (
                "a field's type changed",
                "int64 size = 2;",
                "int32 size = 2;",
            ),
            (
                "a field's presence given",
                "int64 size = 2;",
                "optional int64 size = 2;",
            ),
            (
                "a field moved into a oneof",
                "  int64 size = 2;\n",
                "  oneof shape {\n    int64 size = 2;\n  }\n",
            ),
            (
                "a kind added",
                "  Node node = 2;\n",
                "  Node node = 2;\n  Pod spare = 3;\n",
            ),
            (
                "a kind removed, its number and name reserved",
                "  Node node = 2;\n",
                "  reserved 2;\n  reserved \"node\";\n",
            ),
            (
                "a kind's message changed",
                "  Node node = 2;",
                "  Pod node = 2;",
            ),
            ("a kind renamed", "  Node node = 2;", "  Node host = 2;"),
            (
                "a message renamed",
                "Node node = 2;\n}\n\nmessage Pod {",
                "Host node = 2;\n}\n\nmessage Pod {",
            ),
            ("an enum renamed", "State state = 3;", "Phase state = 3;"),
        ] {
            let changed = BASE.replace(from, to);
            let changed = match change {
                "a message renamed" => changed.replace("message Node {", "message Host {"),
                "an enum renamed" => changed.replace("enum State {", "enum Phase {"),
                _ => changed,
            };
            fs::write(&file, changed)?;
            build(root, Role::Control, "tree.binpb")?;
            let compared = compare(root, Role::Control, &[BASE_ID], "tree.binpb")?;
            writeln!(seen, "{change}: {:?}", verdict(&compared.found))?;
        }
        assert_snapshot!(seen, @"
        unchanged: Ok(())
        a field renamed: Ok(())
        a field added: Err(Unregistered)
        an enum value added: Err(Unregistered)
        a field removed, its number and name reserved: Err(Unregistered)
        a field removed, nothing reserved: Err(Unreadable)
        a field's type changed: Err(Unreadable)
        a field's presence given: Err(Unregistered)
        a field moved into a oneof: Err(Unreadable)
        a kind added: Err(Unregistered)
        a kind removed, its number and name reserved: Err(Unregistered)
        a kind's message changed: Err(Unreadable)
        a kind renamed: Err(Renamed)
        a message renamed: Err(Unreadable)
        an enum renamed: Err(Unreadable)
        ");
        Ok(())
    }

    /// The check compares the schemas the role's migrations registered: the
    /// latest with the one before it, and the registry with the list. A
    /// second migration whose schema reads the first's records passes, one
    /// that cannot is refused, so is one that renames a kind, and so is a
    /// registered schema with no migration in the list. The tree is the latest
    /// schema in each. It runs `buf` 23 times, and needs `buf` installed,
    /// which `just proto` requires and runs it.
    #[test]
    #[ignore = "runs buf, which `just proto` requires"]
    fn holds_the_registered_schemas_to_each_other() -> Result<(), Box<dyn Error>> {
        const SECOND: &str = "20261213130000_second";
        const STRAY: &str = "20261213140000_stray";
        let mut seen = String::new();
        for (case, second, stray) in [
            (
                "a second that reads the first",
                BASE.replace("State state = 3;", "State state = 3;\n  string node = 4;"),
                false,
            ),
            (
                "a second that cannot read the first",
                BASE.replace("int64 size = 2;", "int32 size = 2;"),
                false,
            ),
            (
                "a second that renames a kind",
                BASE.replace("  Node node = 2;", "  Node host = 2;"),
                false,
            ),
            ("a schema with no migration", BASE.to_owned(), true),
        ] {
            let directory = tempdir()?;
            let root = directory.path();
            fs::write(
                root.join("buf.yaml"),
                format!("version: v2\nmodules:\n  - path: {MODULE}\n"),
            )?;
            let schema = root.join(Role::Control.schema());
            fs::create_dir_all(&schema)?;
            fs::create_dir_all(root.join(Role::Control.registered()))?;
            let file = schema.join("control.proto");
            fs::write(&file, BASE)?;
            build(root, Role::Control, &Role::Control.image(BASE_ID))?;
            let ids = if stray {
                build(root, Role::Control, &Role::Control.image(STRAY))?;
                vec![BASE_ID]
            } else {
                fs::write(&file, &second)?;
                build(root, Role::Control, &Role::Control.image(SECOND))?;
                vec![BASE_ID, SECOND]
            };
            build(root, Role::Control, "tree.binpb")?;
            let compared = compare(root, Role::Control, &ids, "tree.binpb")?;
            writeln!(
                seen,
                "{case}: {:?}, renamed {:?}",
                verdict(&compared.found),
                compared.found.renamed
            )?;
        }
        assert_snapshot!(seen, @r#"
        a second that reads the first: Ok(()), renamed []
        a second that cannot read the first: Err(Unchained), renamed []
        a second that renames a kind: Err(Renamed), renamed ["2: node to host"]
        a schema with no migration: Err(Unlisted), renamed []
        "#);
        Ok(())
    }

    /// A registered schema with no migration is refused, and so is a latest
    /// schema that cannot read the one before it, and a kind renamed. A tree
    /// that cannot read the latest schema's records is refused, and so is one
    /// those builds could not read whole, until its schema is registered.
    #[test]
    fn refuses_records_their_migrations_do_not_hold() -> Result<(), Box<dyn Error>> {
        let registered = BTreeSet::from([
            "20261213120000_first".to_owned(),
            "20261213130000_pods".to_owned(),
            "20261213140000_stray".to_owned(),
        ]);
        let stray = unlisted(
            &registered,
            &["20261213120000_first", "20261213130000_pods"],
        );
        let mut seen = String::new();
        for (unlisted, chained, renamed, forward, swapped) in [
            (vec![], true, vec![], true, true),
            (stray, true, vec![], true, true),
            (vec![], false, vec![], true, true),
            (vec![], true, vec!["2: node to host".to_owned()], true, true),
            (vec![], true, vec![], false, true),
            (vec![], true, vec![], true, false),
        ] {
            let found = Found {
                unlisted,
                chained,
                renamed,
                forward,
                swapped,
            };
            writeln!(seen, "{found:?}: {:?}", verdict(&found))?;
        }
        assert_snapshot!(seen, @r#"
        Found { unlisted: [], chained: true, renamed: [], forward: true, swapped: true }: Ok(())
        Found { unlisted: ["20261213140000_stray"], chained: true, renamed: [], forward: true, swapped: true }: Err(Unlisted)
        Found { unlisted: [], chained: false, renamed: [], forward: true, swapped: true }: Err(Unchained)
        Found { unlisted: [], chained: true, renamed: ["2: node to host"], forward: true, swapped: true }: Err(Renamed)
        Found { unlisted: [], chained: true, renamed: [], forward: false, swapped: true }: Err(Unreadable)
        Found { unlisted: [], chained: true, renamed: [], forward: true, swapped: false }: Err(Unregistered)
        "#);
        Ok(())
    }

    /// A new migration's id is the UTC time and the words, and its entry goes
    /// at the end of the list, under its comment wrapped to the list's width.
    #[test]
    fn writes_a_migration_at_the_end_of_the_list() -> Result<(), Box<dyn Error>> {
        let now = PrimitiveDateTime::new(
            Date::from_calendar_date(2026, Month::December, 13)?,
            Time::from_hms(15, 4, 5)?,
        )
        .assume_offset(UtcOffset::from_hms(1, 0, 0)?);
        let id = migration_id(now, "pod-labels")?;
        let source = "pub const MIGRATIONS: &[Migration] = &[\n    // The first.\n    migration!(\"20261213120000_initial_empty_schema\"),\n];\n";
        let refused = migration_id(now, "Pod labels");
        let comment = "Adds a pod's labels as a map of strings. A pod made before this migration \
                       keeps an empty map, so the migration does no work.";
        let empty = appended(source, &id, " ");
        assert_snapshot!(format!("{id}\n{}\n{refused:?}\n{empty:?}", appended(source, &id, comment)?), @r#"
        20261213140405_pod_labels
        pub const MIGRATIONS: &[Migration] = &[
            // The first.
            migration!("20261213120000_initial_empty_schema"),
            // Adds a pod's labels as a map of strings. A pod made before this migration keeps an empty map,
            // so the migration does no work.
            migration!("20261213140405_pod_labels"),
        ];

        Err("a migration's words are lowercase letters and digits, such as `pod-labels`")
        Err("a migration's comment says what it changes")
        "#);
        Ok(())
    }
}

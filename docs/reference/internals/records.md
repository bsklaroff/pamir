# Records

The `pamir-records` crate holds the records of pamird's two roles, control and worker:
each role's schema, its migrations and the schemas they registered, its state, and its `decide` and
`apply`. The [database](database.md) stores the records and runs the decisions. The
crate has two modules:

- `control`: the control role's schema, migrations, state, and decisions
- `worker`: the same for the worker role

As in Pamir's other crates, the decisions are plain functions that read no file and call no one, so
every rule about records is tested with no store. Neither role keeps a kind of record yet, and
neither opens its store.

## The schema

Each role's records are protobuf messages, under `crates/pamir-records/proto`:

| Role | Package | Module of generated code |
|---|---|---|
| control | `pamir.records.control` | `control::schema` |
| worker | `pamir.records.worker` | `worker::schema` |

The crate's `build.rs` compiles them with protox and prost, so a build needs no `protoc`.

A record is one value of some kind, such as a pod, under its key, and each kind is a table of the
role's store. A role's schema declares its kinds in one message, `Record`, with a field for each
kind: the field's name is the kind's name, and the field's type is the kind's message.
FoundationDB's Record Layer declares its record types the same way, in one union message. So the
schema says which message each kind holds, and the checks below hold a kind's message as they hold
any field's type. A test of the crate holds the role's `KINDS` to the fields of `Record`.

Both roles' messages are one `buf` module, linted as the API is, except that their package names
take no version: a role's schema version comes from its migrations.

## Schema versions

A migration is a step in a role's schema history. Each role keeps its list of migrations in its own
module, in `src/control/migrations.rs` and `src/worker/migrations.rs`, and a migration of one role
runs only in that role's store. A store's schema version is the number of migrations it has had.

An open refuses a store that has had a migration the program does not know. prost drops a field it
does not know when it decodes, so an older pamird would write a newer record back without the
field. So a change that the builds at the latest schema version could not read whole takes a
migration, to keep those builds off the new stores:

| Change | Allowed | Takes a migration |
|---|---|---|
| a field renamed | yes | no |
| a field added, under a new number | yes | yes |
| a value added to an enum | yes | yes |
| a field removed, with its number and name reserved | yes | yes |
| a field's presence changed, with `optional` given or taken away | yes | yes, since a build without `optional` writes a zero back as no value |
| a kind added, as a field of `Record` under a new number | yes | yes, since an older pamird refuses a store with a kind it does not name |
| a kind removed, with its number and name reserved | yes | yes, with work that removes its records |
| a field's number or type changed, or a field moved into or out of a `oneof` | no | |
| a field removed with nothing reserved | no | |
| a kind renamed, or given another message | no: a kind with another name or message is a new kind, since a kind's name is its table | |
| a message or an enum renamed | no: every field of its type would change type | |

A downgrade after a migration is refused, and pamird keeps no copy of a store. The way back is the
operator's copy of the store's file, taken while pamird is stopped, before the upgrade.

## Registered schemas

Each migration registers its role's schema as it stands, as a schema registry such as Confluent's
keeps every version of a schema. A registered schema is a `buf` image, the schema compiled without
its comments, in `schemas/control/<id>.binpb` or `schemas/worker/<id>.binpb`. It never changes once
its migration reaches `main`, so the role's history of schemas is in the tree.

The crate's `build.rs` hashes each registered schema with SHA-256, and generates each role's
`migration!`. `migration!("<id>")` gives the migration with that id and its schema's hash, so a list
that names an id with no registered schema does not compile. The store keeps each migration's hash,
and an open refuses a store whose migration has another, as Flyway refuses an applied migration
whose checksum changed.

## Checking a change

`just proto` runs `pamir-dev check-records`. The check reads the tree alone: for each role, it
builds the tree's schema as an image, and compares images with `buf breaking` under these rules:

| Rule | Why |
|---|---|
| `WIRE` | records are only ever stored in protobuf's binary encoding, so a field may be renamed |
| `FIELD_SAME_TYPE` | a field's type never changes, even where the wire allows it: prost reads a value stored as an `int64` into an `int32` by cutting it short, with no error |
| `FIELD_SAME_CARDINALITY`, where one schema reads another's records whole | a field's presence stays the same |

`pamir-dev`'s `verdict` refuses a role's records in the first of these cases that applies:

| `Refusal` | When |
|---|---|
| `Unlisted` | a registered schema's id is not in the role's list |
| `Unchained` | the latest migration's schema cannot read the records of the one before it |
| `Renamed` | a field of `Record` has another name than in the schema before it |
| `Unreadable` | the tree's schema cannot read the records that the latest migration's builds write |
| `Unregistered` | the latest migration's schema cannot read the tree's records whole, so the change takes a new migration, or, where the latest migration is the change's own, its schema registered again |

Only the latest pair of registered schemas is compared, as Confluent's `BACKWARD` compares a new
version with the latest one: each schema was compared with the one before it when it was
registered, and a registered schema never changes.

## Adding a migration

`pamir-dev new-migration` adds a migration at the end of a role's list, and registers the role's
schema for it:

```console
$ cargo run --package pamir-dev -- new-migration control pod-labels --comment "Adds a pod's labels."
```

A migration's id is the UTC time it was written, as `YYYYMMDDHHMMSS`, an underscore, and the words,
such as `20261213140405_pod_labels`, in the form Rails and sqlx give theirs. The time keeps two
branches from giving two migrations one id, and a test of the crate holds each role's ids to the
form. The comment above the migration says what it changes.

Migrations run in the list's order. A migration merged to `main` is never edited or moved, and its
schema is never registered again: a later change is a later migration. Before a migration reaches
`main`, `pamir-dev register-schema <role>` registers its schema again, as after the schema changes
further, or after a rebase onto another branch's migration. A change to the records lands as one
commit, since the check holds the tree alone.

Most migrations do no work: they only raise the schema version. A migration does work where
protobuf's rules cannot carry the change:

- a key that changes, or a kind split in two
- a field whose type changes: the new type is a new field, and the old one stays, marked
  `deprecated`, while the migration that reads it ships
- a kind removed, or given another message: the work removes its records, or moves them to the new
  kind
- a field removed that could hold a secret: the store's rewrite copies records as bytes, so the work
  decodes and encodes every record of the kind, and the field's bytes go

`Migration::with` gives a migration its work, a function given the tables of the role's store
([Migrations](database.md#migrations)). The schema's hash covers the schema and not the work,
so review holds the work of a migration that has reached `main`.

## Testing

The crate's tests open each role's store, hold each role's `KINDS` to its `Record` message, and hold
each role's migration ids to their form.

`pamir-dev`'s tests hold `verdict` to its refusal in each case above, and `new-migration` to the
entry it writes. Two more tests run `buf`, so `just proto` runs them. One builds a schema and one
variant for each change in the table of schema versions, and holds each to its verdict. The other
registers two migrations' schemas, and holds the latest to the one before it.

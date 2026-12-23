# Records

The `pamir-records` crate holds the records of pamird's two roles, control and worker. It implements
the [database](database.md)'s `Records` for each role, in a module of its own:

- `control`: the control role's schema, migrations, state, and decisions
- `worker`: the same for the worker role

The database stores the records and runs the decisions. `pamir-records` only defines them, so it
reads no file and makes no call.

## The schema

A role's records are protobuf messages. The schema of both roles is under
`crates/pamir-records/proto`, and the crate's `build.rs` compiles it into Rust code:

| Role | Package | Module of generated code |
|---|---|---|
| control | `pamir.records.control` | `control::schema` |
| worker | `pamir.records.worker` | `worker::schema` |

Each role has one message named `Record` that lists its kinds of record. For example, a role that
kept pods and namespaces would have:

```proto
message Record {
  Pod pod = 1;
  Namespace namespace = 2;
}
```

The name of each field is the name of a kind, and of that kind's table in the store. The type of the
field is the message that holds a record of that kind. No `Record` is ever stored: the store holds
the kinds' own messages. The role lists the same names in Rust, in `Record::KINDS`, and a test
checks that the two agree.

## Schema versions

A role's schema changes in steps called migrations. Each role lists its migrations, in order, in
`src/control/migrations.rs` or `src/worker/migrations.rs`, and the store keeps the ones it has had.
The number of migrations a store has had is its schema version.

A migration keeps an older pamird from opening a store it would damage: pamird
[refuses a store](database.md#migrations) that has had a migration it does not know. So any change
that an older pamird could not read in full needs a migration, such as adding or removing a field or
a kind, or adding a value to an enum. Renaming a field needs none, since the store holds a field's
number and not its name.

`just proto` [refuses these changes](#checking-a-change), with or without a migration:

- changing a field's number or type, or moving a field into or out of a `oneof`, since stored
  records could no longer be read correctly
- removing a field or a kind without reserving its number, since a later one could take the number
  and read the old data
- renaming a kind, or giving it another message, since the kind's table keeps the old name and the
  old records
- renaming a message or an enum, since `buf` counts that as a new type for every field that uses it

Giving a field another type, or a kind another name, takes a new field or kind, and a migration that
moves the data into it.

pamird cannot be downgraded past a migration, and it keeps no copy of the store from before one. An
operator who wants a way back copies the store's file before the upgrade, while pamird is stopped.

## Registered schemas

Each migration registers the role's schema as it stood at that step. A registered schema is a file
named for the migration, `schemas/control/<id>.binpb` or `schemas/worker/<id>.binpb`: the schema as
`buf` compiles it, without comments. The repository therefore holds every version of each schema.

A registered schema never changes once its migration is on `main`. The crate's `build.rs` hashes
each one with SHA-256, and generates the macro `migration!`. Given an id, `migration!` makes the
migration with that id and the hash of its schema. The store keeps the hash too, so a store is
refused if one of its migrations had another schema under the same id.

## Adding a migration

`pamir-dev new-migration` adds a migration to the end of a role's list, and registers the role's
schema for it:

```console
$ cargo run --package pamir-dev -- new-migration control pod-labels --comment "Adds a pod's labels."
```

The migration's id is the time in UTC and the words given, such as `20261213140405_pod_labels`. The
time keeps migrations written on two branches from sharing an id.

If the schema changes again before the migration reaches `main`, the migration's registered schema
is out of date. `pamir-dev register-schema` replaces it with the current schema. Once a migration is
on `main`, it is never edited or moved, and any later change that needs a migration gets a new one.

Most migrations only raise the schema version. A migration that has to change stored records is
given a migration function, with `Migration::with_function`. These changes need one:

| Change | The migration function |
|---|---|
| a kind's keys change, or a kind is split in two | writes each record under its new key or kind |
| a field needs another type | copies the old field into a new one of the new type |
| a kind is removed or replaced | removes its records, or moves them to the new kind |
| a field that could hold a secret is removed | writes each record again, without the field |

A field that another replaces stays in the schema, marked `deprecated`, for as long as the migration
that reads it ships.

Removing a field from the schema leaves its bytes in the records already stored, and a
[rewrite of the store](database.md#rewriting-the-store) copies those bytes as they are. So when the
field could hold a secret, only a migration function clears the secret from the store.

The hash covers a migration's schema and not its migration function, so only review catches a change
to the function of a migration already on `main`.

## Checking a change

`just proto` (included in `just ci`) runs `pamir-dev check-records` to compare each role's schema
with its registered schemas. The check builds the current schema with `buf`, and compares schemas
two at a time with `buf breaking`. The function `verdict` then allows the change, or refuses it for
one of these reasons:

| Refusal | When | The fix |
|---|---|---|
| `Unlisted` | a registered schema has no migration in the list | remove the schema, or list its migration |
| `Unchained` | the latest migration's schema cannot read records written under the one before it | correct the schema, and run `register-schema` |
| `Renamed` | a kind was renamed | add a new kind instead |
| `Unreadable` | the current schema cannot read records written under the latest migration | undo the change |
| `Unregistered` | the latest migration's schema cannot read the current schema's records in full | add a migration, or, if the latest one is part of the same change, run `register-schema` |

Each registered schema was checked against the one before it when it was added, so the check
compares only the latest two.

## Testing

The crate's tests open a store for each role, and check that each role's `KINDS` match its `Record`
message and that its migrations' ids are well formed.

`pamir-dev`'s tests check when `verdict` gives each refusal above. Those that run `buf` are run by
`just proto`.

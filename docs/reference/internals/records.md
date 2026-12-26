# Records

The `pamir-records` crate holds the records of pamird's two roles, control and worker. It implements
the [database](database.md)'s `Records` for each role, in a module of its own:

- `control`: the control role's schema, migrations, state, and decisions
- `worker`: the same for the worker role

Four more modules serve both roles:

- `shared`: the messages that pass between the roles, and that one or both of them store
- `limits`: the [limits](#limits) on what a spec and the config can hold
- `messages`: functions that build the messages of the [relay API](relay-api.md) and the
  [registry API](registry-api.md) from the records
- `netwall`: a function that builds the netwall's openings and denied destinations from the records

The database stores the records and runs the decisions. `pamir-records` only defines them, so it
reads no file and makes no call. `pamir-control` and `pamir-worker`, the crates of the two roles,
ask the database for changes, and act on the ones it stores.

## The schema

A role's records are protobuf messages. The schema of both roles is under
`crates/pamir-records/proto`, and the crate's `build.rs` compiles it into Rust code. The build needs
no `protoc`, since it uses protox, a compiler written in Rust:

| Package | Holds | Module of generated code |
|---|---|---|
| `pamir.records.shared` | the messages that pass between the roles: pods, specs, runs, the config that a worker needs, and the statuses that a worker reports | `shared::schema` |
| `pamir.records.control` | the messages that only the control role stores, such as a namespace with its limits | `control::schema` |
| `pamir.records.worker` | the messages that only the worker role stores, such as its blocks of addresses and of host ids | `worker::schema` |

[Records schema](records-schema.md) describes every message and field. It is generated from the
comments in the schema.

Each role has one message named `Record` that lists its kinds of record. The control role's begins:

```proto
message Record {
  Namespace namespace = 1;
  pamir.records.shared.WorkerConfig worker_config = 2;
  pamir.records.shared.Pod pod = 3;
}
```

The name of each field is the name of a kind, and of that kind's table in the store. The type of the
field is the message that holds a record of that kind. No `Record` is ever stored: the store holds
the kinds' own messages. `Record` ties each table to its message, so that `just proto` can [refuse a
change](#checking-a-change) that would break stored records. The role lists the same names in Rust,
in `Record::KINDS`, and a test checks that the two agree.

The control role fills in every default before it sends a spec or a config to a worker, so a worker
never needs to know what the defaults are. It stores a config as it was sent, and a spec as filled
in.

## Each role's kinds

The control role stores what callers asked for, and the last status that the worker reported:

| Kind | Key | Holds |
|---|---|---|
| `namespace` | the namespace's name | a namespace's section of Pamir's config |
| `worker_config` | `worker` | the part of Pamir's config that belongs to no single namespace |
| `pod` | `<namespace>.<name>` | a pod, without its spec |
| `pod_spec` | the spec's id | a pod's current spec, with every default filled in |
| `pod_status` | the pod's id | the last status that the worker reported for a pod |
| `worker_status` | `worker` | the last status that the worker reported for itself |
| `namespace_status` | the namespace's name | the last status that the worker reported for a namespace's config |

A spec is filled in once, when it is accepted, so a later change to a namespace's limits does not
change a pod that already exists. When a caller starts a pod under a name that is taken, the control
role fills in the new spec and compares it with the stored one. If they are the same, it answers
with the pod as it stands. If they differ, it refuses the start.

A restart with a new spec replaces the spec before it. If several restarts come before the worker
answers, the newest is the one that counts.

The worker role stores what the control role sent it, and the runs that it started:

| Kind | Key | Holds |
|---|---|---|
| `machine` | `machine` | the worker's counters, and the settings of `pamird.conf` that it last applied |
| `namespace_config` | the namespace's name | a namespace's config, with every default filled in |
| `worker_config` | `worker` | the worker's config, with every default filled in |
| `pod` | the pod's id | a pod, as the control role last sent it |
| `pod_spec` | the spec's id | a filled-in spec: each pod's current one, and that of each run the worker keeps |
| `pod_run` | the run's number | one run of a pod |
| `address_block` | the block's number | a block of addresses that a namespace holds |
| `id_block` | the block's number | a [block of host ids](#per-namespace-host-id-blocks) that a namespace holds |

A pod has a generation, which starts at 1 and rises with each restart.
The worker acts on each generation once, so a restart that is sent twice restarts the pod once.

## Indexes and decisions

Each role's state holds every record in memory. Each time a record is written or removed, the
function `apply` updates the state, and with it these indexes:

| Role | Indexes |
|---|---|
| control | each pod by its id, and the pods that have ended for good, in the order they ended |
| worker | the pods of each name, each pod's runs and specs, the addresses and the blocks of host ids in use, and the runs that may be removed, in the order they ended |

Each role's [retention sweep](worker-api.md#retention-sweeps) uses the last of these to find what to
remove next without reading every record.

The function `decide` checks a change against the state. It returns either a refusal, or the records
to write and the change's effects. An effect is something for the rest of the role to do once the
records are stored, such as sending a message:

| Role | Changes | Effects |
|---|---|---|
| control | a change to the config, a caller's request for a pod, and what a worker reports | a message for the worker, such as a pod's removal, or an event for watchers, such as a pod's new status |
| worker | what the control role says the worker should hold, and what the pod runner, the code that runs the pods' containers, finds | a message for the control role, such as a pod's status, a step for the pod runner, such as a run to stop, or a run's output to delete |

### Asked for and confirmed

The control role keeps two records of each pod: `pod`, what callers asked for, and `pod_status`,
what the worker last reported. It never shows the first as if it were the second, and it frees
nothing until the worker confirms it:

- **A started or restarted pod is shown as starting** until the worker reports a run of that start.
  Each run records the generation it was started for, so the control role can tell the new run from
  the one before it.
- **A stopped pod is shown as it was** until the worker reports that it holds the stop, and that no
  run is left. If the worker lost the pod and is asked for it again, the pod is shown as starting
  until the worker has it.
- **A removed pod is shown as removing** until the worker says that the pod is gone. Only then does
  the control role remove its records and free its name. Until then, a start under the name, a stop,
  and a restart are refused, and so is the removal of the pod's namespace.

The function `phase` works out what to show by comparing the two records. If the worker has not yet
confirmed the last start, restart, or removal, the pod is `Starting` or `Removing`. Otherwise its
status decides, for example `Running` or `Ended`.

### Per-namespace host id blocks

The user and group ids inside a pod map to other ids on the host, so that root in a pod is not root
on the host. Each namespace has a block of 65,536 host ids for its pods, and no two namespaces share
a block. An operator pod can turn this mapping off by setting `host_users`. Its ids are then the
same on the host, so root in the pod is root on the host, and it does not use its namespace's block.

Block `n` is the 65,536 host ids that begin at `n * 65536`. The worker gives out the blocks in the
[`id_range`](../installer.md#pamirds-settings) of its machine. A namespace gets the lowest block
that is free when the worker first receives its config. It keeps the block for as long as the worker
has its config, or a run that uses the block is live.

If no block is free, the namespace's status says so, and its runs end with the reason `no-ids`. The
next block that is given up goes to the first namespace, by name, that has none. If the operator
changes `id_range`, each namespace keeps its block if the new range includes it, and gets another if
not.

### Why a run ended

Each run that has ended holds the reason, as one word. These are the reasons that the decisions
give, and each is a constant in the `worker` module:

| Reason | The run ended because |
|---|---|
| `replaced` | a restart of its pod replaced it |
| `stopped` | its pod was stopped or removed |
| `no-address` | no addresses were free for it |
| `no-ids` | its namespace has no block of host ids, or the namespace's workload user has a host id inside `id_range` |
| `interrupted` | pamird stopped while it was starting |
| `lost` | it was running, and its containers were gone when pamird started |
| `machine-restarted` | the machine restarted while it was live |

## Schema versions

A role's schema changes in steps called migrations. Each role lists its migrations, in order, in
`src/control/migrations.rs` or `src/worker/migrations.rs`, and the store keeps the ones it has had.
The number of migrations a store has had is its schema version.

A migration keeps an older pamird from opening a store it would damage: pamird
[refuses a store](database.md#migrations) that has had a migration it does not know. So any change
that an older pamird could not read in full needs a migration, such as adding or removing a field or
a kind, or adding a value to an enum. Renaming a field needs none, since the store holds a field's
number and not its name. A change to a message of `pamir.records.shared` needs a migration in each
role whose records hold it.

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
operator who wants a way back copies the files of both roles' stores before the upgrade, while
pamird is stopped, and puts both back together.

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
time keeps migrations written on two git branches from sharing an id.

If the schema changes again before the migration reaches `main`, the migration's registered schema
is out of date. `pamir-dev register-schema` replaces it with the current schema. Once a migration is
on `main`, it is never edited or moved, and any later change that needs a migration gets a new one.

Most migrations only raise the schema version. A migration that has to change stored records is also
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

`just proto` (included in `just ci`) runs `pamir-dev check-records`, which checks each role's
schema. It builds the current schema with `buf`, and uses `buf breaking` to compare it with the
latest registered schema, and that one with the one before it. It compares no older schemas, since
each was compared with the one before it when it was added. The function `verdict` then allows the
change, or refuses it for one of these reasons:

| Refusal | When | The fix |
|---|---|---|
| `Unlisted` | a registered schema has no migration in the list | remove the schema, or list its migration |
| `Unchained` | the latest migration's schema cannot read records written under the one before it | correct the schema, and run `register-schema` |
| `Renamed` | a kind was renamed | add a new kind instead |
| `Unreadable` | the current schema cannot read records written under the latest migration | undo the change |
| `Unregistered` | the latest migration's schema cannot read the current schema's records in full | add a migration, or, if the latest one is part of the same change, run `register-schema` |

## Limits

Pamir limits how much a spec and the config can hold. Everything built from them then fits its own
size limit too: the messages of the [worker API](worker-api.md), the [relay API](relay-api.md), and
the [registry API](registry-api.md). The control role checks the limits before it stores a spec or a
config, so a value that is too large is refused when a caller sends it, and never fails later.

The limits are constants in the `limits` module, the same for every namespace. These are the main
ones:

| What | Limit |
|---|---|
| a whole spec | 4 MiB |
| containers in a pod | 1,024 |
| labels on a pod | 256 |
| a label's key, and its value | 63 bytes each, of letters, digits, `-`, `_`, and `.` |
| listeners and upstreams of a pod, together | 512 |
| callers that a pod's listeners name, together | 1,024, which can name 3,072 labels between them |
| one command, argument, or environment variable | 128 KiB, the kernel's limit |
| a container's command, arguments, and environment, together | 1 MiB |
| a namespace's registry keys | 32, of 8 KiB each |
| published ports | 1,024 |
| a user or group id in a pod that does not set `host_users` | 65,535 |

A registry key can be 8 KiB so that it can be a post-quantum key. The largest of the ML-DSA keys,
ML-DSA-87, is about 3.6 KB as PEM.

Pamir also cuts text whose length it did not choose, such as the message that explains why a run
ended, to 4 KiB before it stores it.

The test `the_largest_records_fit` in `pamir-worker-api` builds the largest spec and config that the
limits allow, and checks that every message built from them fits.

## Testing

The crate's tests open a store for each role, and check that each role's `KINDS` match its `Record`
message and that its migrations' ids are well formed. A test of each role puts a record of each kind
in a store, opens the store again, and reads them back.

Each role's decisions are tested with no store: a test hands `decide` changes, applies the writes,
and snapshots the effects, the refusals, and the state. Another applies the writes in reverse, and
checks that they give the same state.

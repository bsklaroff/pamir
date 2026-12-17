# Database

The `pamir-database` crate defines `Records`, the interface that [`pamir-records`](records.md)
implements for each of pamird's two roles, control and worker. It stores those records in a
[redb](https://github.com/cberner/redb) store, with a dedicated
[job thread](service-lifecycle.md#job-threads) as its single writer. It has seven modules:

- `records`: `Records` and `Record`, the traits a role implements, and `Migration`
- `database`: `Database`, the event loop's handle on the job thread, handing it changes and reading
  the snapshots it publishes
- `changes`: `Changes`, a role's handle on its database, acting on each stored change in the order
  the changes were handed over
- `thread`: the job thread, deciding each change against the role's state in memory, storing each
  commit in redb, and publishing the new state as an immutable snapshot
- `store`: the redb store, the one module that calls redb
- `disk`: the storage under redb, noting whether a failure was a full disk
- `file`: the store's directory and its lock, the checks of the store's file, the open, and the
  rewrite

Writing to a store means waiting for the disk, sometimes for seconds, such as while an image unpacks
onto the same disk. The job thread does that waiting, so pamird's event loop never does. The loop
hands the thread each change, and reads the role's state from memory:

```text
event loop ── change ──▶ job thread: decide ── store in redb ── publish ──▶ snapshot ──▶ event loop
```

## What a role defines

A role's data is kept in two forms:

- **Records, on disk in redb.** redb is an embedded key-value store that keeps its keys and values
  in tables. A record is one key and its value, a protobuf message. Each kind of record, such as a
  pod, has a table of its own.
- **The state, in memory.** The state holds every record too, along with any indexes the role needs,
  such as the pods in each namespace. It is built of maps from the
  [`imbl`](https://github.com/jneem/imbl) crate, whose copies share their contents, so copying the
  whole state is cheap. When pamird asks for a change, such as starting a pod, the role's `decide`
  function reads the state, and not redb, to accept or refuse it.

Each role implements `Records` to define four things: the kinds of record it keeps and their
migrations, the type of its state, the changes it can be asked to make, and the rules that accept or
refuse each change.

| Item | Meaning |
|---|---|
| `NAME` | the role's name, kept in its store |
| `MIGRATIONS` | the history of the role's schema, as a list of [migrations](#migrations) |
| `Record` | the type of a record: its kind, its key, and its protobuf encoding |
| `State` | the type of the role's state |
| `Change` | a change the role can be asked to make |
| `Stored`, `Refusal` | the answers to a change that was stored, and to one the role refused |
| `decide` | takes the state and a change, and returns the records to write, or a refusal |
| `apply` | takes the state and one record written or removed, and updates the state |

`decide` enforces a role's constraints, since redb has none. It checks a change against the state,
and returns either the records to write or a refusal. For example, a role that keeps pods would
refuse to start one under an id that is taken.

redb has no indexes either, so the state holds them, and `apply` keeps them up to date. Given one
record written or removed, `apply` updates the state to match, and checks nothing. The state itself
is never stored: at each start, the job thread rebuilds it by calling `apply` on every record in
redb. redb returns records in the order of their keys, and not the order they were written in, so
`apply` must give the same state in any order.

`decide` and `apply` are plain functions that read no file and make no call, so a role's rules are
tested without a store.

## Making a change

A change is a small transaction: the role accepts or refuses it as a whole, and either all of its
records are stored or none are. The event loop uses a store through its `Database`:

| Call | Does |
|---|---|
| `Database::open` | starts the job thread, and returns once the store is open and its first state is published |
| `Database::change` | hands the thread a change, and returns a `ChangeFuture` at once |
| `Database::snapshot` | returns the latest published state, with the number of the commit that made it |
| `Database::watch` | returns a receiver that says when a new state is published, for a task that waits for the records to change |
| `Database::failed` | completes if the store fails |

A `ChangeFuture` completes with one of these outcomes:

| Outcome | Meaning |
|---|---|
| `Stored` | the change is on disk, and in the latest snapshot |
| `Refused` | the role refused the change, and nothing of it is on disk |
| `NotStored(Full)` | the disk is full, and nothing of the change is on disk |
| `NotStored(Stopping)` | pamird is stopping, and nothing of the change is on disk |
| `NotStored(Fault)` | the store failed, and the change may or may not be on disk |

Dropping a `ChangeFuture` does not cancel its change. A task that has to act on the outcome keeps
the `ChangeFuture` itself, rather than leaving it to an API call that may be canceled first.

When a change has waited five seconds and the thread has answered nothing, the loop logs a warning
that the disk is slow or has failed.

A role hands its changes through `Changes`, whose one task acts on each stored change, in the order
the store took them. Three things are built on it:

| Item | Does |
|---|---|
| `Role::act` | what the role does with a stored change |
| `Changes::sweep` | hands the store each change that falls due, such as a [retention sweep's](worker-api.md#retention-sweeps) removals |
| `answers`, `follow` | bound the changes that a stream brings, and end the stream at the first that is not stored |

## Commits

The job thread decides changes one at a time, and stores them with group commit: changes that wait
together share one commit. It makes each commit in five steps:

1. The thread takes a change, and copies the last published state.
2. It decides the change against the copy, and applies the records the change writes to the copy.
3. It does the same for each change waiting in its queue, up to 256 in one commit. Each is decided
   against a copy that already holds the changes before it.
4. It writes all of the records to redb in one transaction, with the commit's number. Commits are
   numbered from 1 over the store's whole life, and the store keeps the last number.
5. It publishes the copy: from then on, `Database::snapshot` returns the copy in place of the state
   before it. It then answers each change, in order.

A snapshot never changes. A task that took one before a commit goes on reading the older state until
it asks for another.

Changes are batched because syncing the store's file to disk (`fdatasync`) is the slow part of a
commit. Every commit is a [two-phase commit](#the-store), and takes two syncs however many changes
it holds.

Changes that share a commit are still decided one at a time. If two of them start a pod under the
same id, the first is stored and the second is refused. If every change is refused, no commit is
made.

## The store

redb is a Rust library that keeps a whole store in one file. It starts no thread of its own and maps
no memory. A store holds these tables:

| Table | Key | Value |
|---|---|---|
| one for each kind of record, named for the kind | the record's key, as text | the number of the commit that last wrote the record, then the record's protobuf |
| `meta` | `name`, `migrations`, and `commit` | the role's name, the migrations the store has had, and the last commit's number |

The commit number kept with a record serves as the record's version: it goes up with each commit
that writes the record.

The crate changes three of redb's settings from their defaults:

| Setting | Default | Value | Why |
|---|---|---|---|
| two-phase commit | off | on | a power cut leaves either the whole commit or none of it |
| integrity check at open | off | on | a damaged page is found before pamird acts on what it holds |
| cache | 1 GiB | 1 MiB | the cache stays [locked in memory](service-lifecycle.md#locked-memory), and the store is read only when it is opened or rewritten |

With two-phase commit, redb syncs a commit's data before it marks the commit as the current one, and
syncs again after. One-phase commit syncs once, and relies on a checksum to detect a commit that a
power cut left partly written. The checksum is not cryptographic, so a tenant could craft data that
makes a partial commit pass as whole, and corrupt the store.

## Failed commits

A full disk and a failed sync need different handling. After a full disk, the store is still known
to be good. After a failed sync, only reading the file again can show what it holds. redb's errors
do not tell the two apart, so the crate gives redb its own storage, `disk::Disk`, that notes which
kind of call failed:

| Failure | Each change in the commit is answered | The job thread |
|---|---|---|
| the disk is full, or its quota is used up | `NotStored(Full)` | opens the store again, and goes on |
| anything else, such as a failed sync | `NotStored(Fault)` | ends, and `Database::failed` completes |

When `Database::failed` completes, pamird is to exit, and its next start reads the store again.

## Rewriting the store

When a record is removed, redb frees the page of the file that held it, but does not erase the page.
The record's bytes stay there until a later commit reuses the page. A record can hold a secret, such
as a password in a pod's environment, so the job thread rewrites the store to clear out what was
removed or replaced:

1. It copies every record into a new store, under the store's name with `.new` after it.
2. It renames the new store over the old one, and syncs the directory.

It does this at these times:

- each time pamird starts
- when the records removed or replaced since the last rewrite add up to as many bytes as the records
  the store still holds
- 24 hours after a record is removed or replaced, if no rewrite has come sooner

Rewriting also keeps the file small. By itself, redb shrinks the file only by free space at its end,
and keeps the rest for later commits to reuse.

## Files

Each role's store is one file, in a directory of its own: `/var/lib/pamir/control/control.redb` and
`/var/lib/pamir/worker/worker.redb`. Only root can read them, since the directories have mode `0700`
and the files `0600`.

The store's job thread makes the directory if it is missing, and holds a lock on it (`flock`) until
the thread ends. A second pamird is refused the lock, and never touches the store. The lock must be
on the directory rather than the file, since each rewrite puts a new file in place, and a lock on
the old file would not cover the new one.

If there is no store, the thread makes an empty one. If the store is damaged, or is not the role's
own, the thread leaves it as it is, and pamird does not start.

## Migrations

A migration is one step in the history of a role's schema. It has an id, and the SHA-256 hash of the
schema at that step. If the records already stored have to change too, it also has a migration
function that changes them.

The store keeps the id and hash of every migration it has had. How many it has had is its schema
version. When the job thread opens a store, it compares the store's migrations with the program's:

| The store | The job thread |
|---|---|
| has had all of the program's migrations | uses it as it is |
| has had the first of them, but not all | runs the rest |
| has had more than the program knows, as after a downgrade | refuses it |
| has had one whose id or hash differs, as from a build of another branch | refuses it |

All the migrations a store still needs run in one redb transaction, so either all of them take
effect or none do. Before the transaction commits, the thread checks that the role can decode every
record. If a migration or that check fails, the store is left as it was, and the older pamird can
still open it.

A migration function reads and writes records as bytes, through `Tables`:

| Call | Does |
|---|---|
| `Tables::records` | returns every record of a kind, with its key and its commit's number |
| `Tables::put` | writes a record |
| `Tables::remove` | removes a record |
| `Tables::remove_kind` | removes a kind, with all of its records |

## Testing

The tests define records of their own, and open real stores in temporary directories, on threads
started with [`TestThreads`](service-lifecycle.md#testing).

`just test-database` runs the system test under `rootlesskit`. It fills a real filesystem under a
store, and checks that changes are stored again once there is room.

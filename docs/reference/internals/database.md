# Database

The `pamir-database` crate keeps the records of one of pamird's roles, control or worker, in
a [redb](https://github.com/cberner/redb) store, and runs the store's single writer on a job thread
of its own. It has six modules:

- `records`: `Records` and `Record`, the traits a role implements, and `Migration`
- `database`: `Database`, the event loop's handle on the thread: it hands the thread changes, and
  reads the snapshots the thread publishes
- `thread`: the thread: it decides each change against the role's state in memory, stores each
  commit in redb, and publishes the new state as an immutable snapshot
- `store`: the redb store, the one module that calls redb
- `disk`: the storage under redb, noting whether a write or a sync failed
- `file`: the store's directory and its lock, the checks of the store's file, the open, and the
  rewrite

The `test-disk` feature adds a seventh, `test_disk`, for tests. A role gives the crate its records,
its state, and its decisions, from [`pamir-records`](records.md). Neither role
opens its store yet.

The writes run on a [job thread](service-lifecycle.md#job-threads) because a commit waits for the
disk's syncs, for seconds at times while an image unpacks onto the same disk, and pamird's event
loop never waits on the disk:

```text
loop ── change ──▶ thread: decide ── store in redb ── publish ──▶ snapshot ──▶ loop
```

## Records and decisions

A role implements `Records`:

| Item | Is |
|---|---|
| `NAME` | the role's name, kept in the store, so that a store of the other role is refused |
| `MIGRATIONS` | every migration of the role's schema, in order ([Migrations](#migrations)) |
| `Record` | one record: its key, its kind, and its protobuf. `Record::KINDS` names every kind |
| `State` | the state the role's decisions read, built of `imbl`'s persistent maps, so that a copy costs a pointer |
| `Change`, `Stored`, `Refusal` | a change the role is asked to store, the value its answer holds once stored, and the role's reason for refusing one |
| `decide` | decides one change against the state, and names the records it writes, or refuses it |
| `apply` | writes one record into the state, with the number of the commit that wrote it |

`decide` holds the role's rules. It takes the state by reference, so it cannot change it, and it
reads no file and calls no one, so a role tests it with no store. `apply` builds the state from the
records alone. A start applies every stored record in the store's order, so `apply` gives the same
state in any order.

The loop calls the database through `Database`:

| Call | Does |
|---|---|
| `Database::open` | starts the thread. The thread opens or makes the store, runs the migrations that are due, reads every record into the first state, and rewrites the store, and the call resolves once the first state is published |
| `Database::change` | hands the thread a change, and never waits. It returns an `Answer` |
| `Database::snapshot` | the latest snapshot: the state, and the number of the commit it holds |
| `Database::failed` | resolves if the store fails |

An answer resolves only once its outcome is on disk, and from then on `Database::snapshot` holds the
change:

| `Outcome` | Means |
|---|---|
| `Stored` | the change is on disk |
| `Refused` | the role refused the change, and nothing of it is on disk |
| `NotStored(Full)` | the disk had no room, and nothing of the commit is on disk |
| `NotStored(Stopping)` | the thread has ended, as it does when pamird stops |
| `NotStored(Fault)` | the store failed, and the change may or may not be on disk until pamird's next start reads it |

The thread decides a change whether or not its answer is still held. So whatever acts on a change
holds its answer, and not a call that may end first.

## Commits

The thread makes a commit in four steps:

1. It takes a change, decides it against a copy of the last published state, and applies its
   records to the copy, so that the next change is decided against a state that holds it.
2. It does the same for every change already waiting, up to 256 changes
   (`Settings::largest_commit`). It never waits to gather more.
3. It stores every record of the commit in one write transaction, with the commit's number.
4. It publishes the copy as the new snapshot, and answers each change, in the order it was handed.

So changes handed while a commit's syncs run share the next commit, and fifty starts at once cost a
commit or two, not fifty. A change is decided against the state the changes before it left, so two
starts under one id in one commit are told apart: the second is refused. A commit of refusals alone
stores nothing.

## The store

redb is a key-value store of B-trees in one file, written in Rust. It starts no thread of its own,
maps no memory, and links no C.

| redb's setting | Value | Why |
|---|---|---|
| durability | `Immediate` | a commit is on disk before `commit` returns |
| two-phase commit | on | a power cut leaves the last whole commit current |
| check of every page at an open | on | damage is found before pamird acts on it |
| cache | 1 MiB a store, where redb's default is 1 GiB | what the thread allocates stays locked, and the store is read whole only when it is opened or rewritten |

redb never overwrites data in use: a commit writes its pages elsewhere in the file, and then flips
one byte to make the new commit current. With two-phase commit, redb syncs the new pages before it
writes that byte, and syncs again after. A power cut at any point leaves the current commit whole,
so redb never relies on a checksum to tell a torn commit from a whole one. Its checksum is not
cryptographic, and Pamir stores what tenants send. Two-phase commit is a setting of each write
transaction, and `Store::begin` begins every one the crate makes, and sets it. redb's own commits,
at an open and at a close, are two-phase too.

Each kind of record is a table, named for the kind. A table maps a record's key, as text, to the
number of the commit that last wrote the record, followed by the record's protobuf. The commit's
number gives each record a version, such as for an `etag`. A table named `meta` holds the role's
name, the migrations the store has had, and the number of the last commit.

## Failures

redb's errors do not say which call failed, so the crate gives redb a storage backend of its own,
`disk::Disk`, to note what failed. A full disk is noted only where nothing else failed:

| What failed | The thread | pamird |
|---|---|---|
| a write or a resize, with `ENOSPC` or `EDQUOT` | opens the store again, since redb refuses every call after a failed write until it is closed. Where the store holds the commit, the failure came after the commit's last sync, and the changes are answered as decided. Otherwise every change of the commit is answered `NotStored(Full)`, and the last snapshot stands | runs on, and room comes back through its own calls, such as removing images |
| a sync | answers the commit's changes `NotStored(Fault)`, since the commit may be on disk, and takes no more changes | ends, and its next start reads the store again |
| anything else | the same | the same |

A sync that never returns ends nothing: changes wait, and the loop reads the last snapshot. When a
change waits and the thread has answered nothing for five seconds, the loop logs it at `warn`.

## Rewriting the store

redb overwrites no freed page, so a removed value stays in the file until its page is used again.
A pod's spec may hold a secret in its environment, so the thread rewrites the store from its live
records, as etcd's defragmentation does:

1. Between commits, the thread writes every live record, and `meta`, into a new store under the
   name with `.new` after it.
2. It renames the new file over the old one, and syncs the directory.

A full disk before the rename leaves the old store as it was, and the rewrite is tried again later.
Any other failure is a fault.

The thread rewrites the store:

- at every start
- after a commit, once the bytes removed since the last rewrite reach the bytes live
- a day after a record is removed, unless a rewrite came first. The day is of tokio's clock, and
  that clock does not run while the machine is suspended

A rewrite that finds the disk full is tried again after a minute, then after a wait that doubles,
up to an hour. A copy-on-write filesystem or an SSD may still keep old blocks below the file, and
protecting those is the job of the host's full-disk encryption.

## The files

Each role's store is a directory of its own, holding one file:

| Path | Mode | Is |
|---|---|---|
| `/var/lib/pamir/control`, `/var/lib/pamir/worker` | `0700` | each role's store directory |
| `control.redb`, `worker.redb`, in the directory | `0600` | each role's store |
| `control.redb.new`, `worker.redb.new`, in the directory | `0600` | a store being written, removed by the next start |

The thread makes the directory where it is missing, syncs the directory's parent, and takes `flock`
on the directory before anything else, holding it until the thread ends. So a second pamird is
refused before it touches a file. The directory is the same for the store's whole life, unlike the
file, so the one lock covers the making of a store, every rewrite, and the reopening after a full
disk. The kernel releases the lock however the process ends.

`file::open` checks what it finds before redb opens it:

| At the path | Then |
|---|---|
| no store | a new store is written under `.new`, and renamed into place |
| a link, or anything but a directory, at the directory's path | refused |
| a directory or a store of another owner or mode | its owner and mode are put back, with a line at `warn` |
| an empty file, a link, a FIFO, or anything but a regular file, at the store's name | refused |
| a store with a damaged page, or not a redb store | refused |
| the other role's store | refused |
| a store whose migrations differ from the program's ([Migrations](#migrations)) | refused |
| a store with a kind the role does not name, or a record that does not decode | refused |

redb would take an empty file for a new store, so the thread opens the file itself, and only a
missing file is made a new store. A refused store is left as it was, and stops pamird's start, but
no pod.

## Migrations

A migration is a step in a role's schema history, made with `Migration::new` from a unique id and
the SHA-256 hash of the schema the migration registered. A migration that changes stored records is
given work, a function, with `Migration::with`. [Records](records.md) says when a
change takes a migration, and how to write one.

`meta` keeps every migration the store has had, in order, as its id and its schema's hash, as
Flyway's history table keeps each migration's checksum. The store's schema version is how many it
has had. An open refuses a store:

- whose migrations are not the program's first, in the same order, with the same ids and hashes,
  such as a store another branch's build wrote
- with more migrations than the program has, since prost drops a field it does not know
  ([Schema versions](records.md#schema-versions))

An open also refuses a program with a migration id that holds a line break, since `meta` keeps one
migration to a line. The rest of an id's form is the records' to set.

An open runs every migration that is due in one write transaction:

1. Each migration's work runs, in order.
2. The first state is read from the transaction, and every record's kind and value are checked.
3. `meta` takes the program's migrations.
4. The transaction commits.

So a migration that fails, or that leaves a record the role cannot read, changes nothing, and the
older pamird still opens the store.

A migration's work is given the transaction's `Tables`, and reads nothing but the store:

| `Tables` | Does |
|---|---|
| `records` | every record of a kind, as bytes, with its key and its commit's number |
| `put` | writes a record of a kind |
| `remove` | removes a record of a kind |
| `remove_kind` | removes a kind and every record in it |

## Memory

A database thread's stack is 256 KiB, as every job thread's stack is. What the thread allocates
stays locked at the largest it has been, so redb's cache is held to 1 MiB a store. A rewrite holds
two stores, so the caches reach 2 MiB. The state holds every record, so every record is in locked
memory.

## Testing

The integration tests open stores in temporary directories, with records of their own, on job
threads that `TestThreads` starts ([Testing](service-lifecycle.md#testing)).

The `test-disk` feature puts a test's own disk under the store. The test disk counts syncs, so a
test shows that a commit takes the two syncs of a two-phase commit. It also fills, fails its syncs,
or holds a new file's first sync, when the test says. `deny-shipped.toml` keeps `test-disk` out of
every program Pamir ships.

Three tests run themselves again as a child process, and kill it while it stores changes, or while
it rewrites, or limit the size of its files. The tests of a rewrite's deadline pause tokio's clock,
so the day passes at once.

`just test-database` runs the system test. It fills a real filesystem under a store, as root of a
user namespace that `rootlesskit` makes.

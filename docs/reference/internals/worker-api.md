# Worker API

The worker API is the gRPC API between [pamird](pamird.md)'s two roles, control and worker. The
worker role serves it, and the control role is its only client.

On the control node, both roles run in the same pamird, joined by a pipe in memory. Neither role
calls the other's code, so a network connection to a pamird on another node can take the pipe's
place.

The `pamir-worker-api` crate holds the API's schema, in `proto/pamir/worker`, and the code
generated from it. The worker API is internal, so its schema is kept apart from that of Pamir's
public [API](../api.md), in the repository's `proto/`. Most of the worker API's messages carry the
messages that the roles store as [records](records.md), from the shared package of the records'
schema. [Worker API schema](worker-api-schema.md) describes every call and message.

## The connection

The crate's `serve` serves the worker API on a connection, which can be anything that reads and
writes bytes. The other end is made a `Connection` by `pamir_grpc_transport::client`, and a client
by the crate's `client`. Both ends speak HTTP/2. `pamird::join` makes the pipe, with tokio's
`duplex`, and starts both ends.

The connection and the workings of the sync stream are in the `pamir-grpc-transport` crate, since
the [relay API](relay-api.md) and the [registry API](registry-api.md) use them too.

Both ends also use two constants:

- **`SCHEMA_HASH`** is the SHA-256 hash of the schema that a build was made with, including its
  comments and the parts of the records' schema that it imports. The control role refuses a worker
  whose hash differs, so two versions of the schema are never mixed, and `just proto` does not check
  the schema for breaking changes.
- **`LARGEST_MESSAGE`** is the most bytes that a message can have, 5 MiB. It is in
  `pamir-grpc-transport`, and is the same for the three APIs. The [records'
  limits](records.md#limits) keep every message within it, so none is refused for its size.

## gRPC methods

The worker role serves three methods, and the control role calls them:

| Method | Does |
|---|---|
| `GetWorker` | returns the worker's release and schema hash, and facts about its machine, such as where containerd keeps its store |
| `Sync` | opens the [sync stream](#the-sync-stream), which keeps the worker in step with the control role, and is how pods are started and stopped |
| `ListPodRuns` | returns the runs that the worker keeps for a pod, with their specs |

## The sync stream

The sync stream is one call of `Sync`, with a stream of messages in each direction. It stays open
for as long as the roles are joined, and pamird keeps one open at a time.

Each stream begins with a full sync, in which each side sends everything it has:

1. The control role calls `GetWorker`, and checks the worker's schema hash.
2. The worker sends the status of everything it has: itself, each namespace, and each pod, and then
   `Complete`. The control role stores them all as one change, `TakeAllStatuses`. That change also
   drops the status of each namespace whose config the worker does not hold. If the worker no longer
   has a pod that it once reported, the control role asks for the pod again if it has
   `restart: always`, and removes its records if not.
3. The control role sends everything the worker should have: the worker's config, each namespace's
   config, and each pod, and then `Complete`. The worker stores it all as one change,
   `TakeAllDesired`, and removes whatever it was not sent. After that, the control role asks again
   for the removal of each pod that is still being removed, and the worker answers for each.

After the full sync, each side sends each change as soon as it is stored.

### Sending

Each side sends through an `Outbox`, a queue of the things that changed, such as a pod by its id.
The message for each is built from the latest records at the moment it is sent. If a pod changes
five times before the other side reads, one message is sent, with its latest state. A side that
reads slowly therefore receives fewer messages, and each is up to date. Removals, and the `Complete`
that ends a full sync, are never merged, and a pod that changes both before and after one is sent
twice.

A pod is always sent in its latest state, but the latest config that it needs may still be further
back in the queue. So the control role remembers which version of each config it last sent on the
stream. Before it sends a pod, it looks at the worker's config and the config of the pod's
namespace. If the worker has not been sent the latest version of one, the control role sends that
config ahead of the pod.

### Receiving

Each side hands every message to its store as it is read, without waiting for the one before, so
that a burst of messages shares a few commits. It stops reading while about 64 of them wait for the
store. If a disk is slow, later changes therefore wait in the other side's outbox, and are merged
there.

In each role, a single task carries out the [effects](records.md#indexes-and-decisions) of every
stored change, one change at a time, in the order they were stored. The task acts on a change even
if its caller has gone, such as a client that disconnected after its request was stored.

### When the stream ends

The sync stream ends on any error, when the worker's statuses are cut short, when the worker leaves
10,000 changes unread, or when either side cannot store a change. pamird then waits, and opens a new
one. No single message is ever retried, because the new stream's full sync sends everything again.

pamird waits one second before the first new stream, and doubles the wait each time, up to a minute,
so a failure that repeats, such as a full disk, is not retried every second. Once a stream has
lasted more than a minute, the next wait is one second again.

A new stream takes the place of the one before it. The worker reads nothing more from the earlier
stream, even if its connection still seems open, because a message that was on its way there is
older than what the new stream says. For example, a pod's start that arrived late could otherwise
start the pod after the worker had said that it was gone.

pamird exits if the pipe is gone, if the schemas differ, if the registry's socket cannot be made, or
if a store fails.

## Retention sweeps

Pods and runs that have ended are kept for a while, so that callers can read how they ended. Each
namespace's config sets how long, in `ended_run_retention`, and the default is an hour. Each role
then removes them with a task called its retention sweep:

| Role | Sweep | Removes |
|---|---|---|
| control | `sweep_pods` | a pod with `restart: never`, once its time is up after its run ended |
| worker | `sweep_runs` | a run that has ended, once its time is up, along with the run's output |

A pod can be started or restarted, and then stopped before the new run begins. Its time then counts
from the end of its previous run, or from when the pod was created if it never ran. The worker never
sweeps a pod's latest run, which is kept as long as the pod, or a run that still holds a pair of
addresses.

A sweep polls nothing. It finds the record whose time is up first, from an index that [the role's
state](records.md#indexes-and-decisions) keeps, and sleeps until then, or until the records change.
If the store refuses a removal, the sweep waits for the records to change before it tries again. If
the disk is full, it tries again every minute, or as soon as the records change.

The output of a run is deleted on a [job thread](service-lifecycle.md#job-threads), `worker-files`,
because deleting files can wait for the disk.

Both roles read the time from `pamir-service-lifecycle`'s `Clock`. In a test, `Clock` follows
tokio's paused clock, so a test can move the time forward without waiting.

## Testing

Each crate tests its own part:

| Crate | Tests |
|---|---|
| `pamir-grpc-transport` | the outbox, the connection, and the workings of the sync stream |
| `pamir-worker-api` | the API over a pipe, the size of the largest messages, and a simulation of both roles |
| `pamir-worker` | the real worker role, with the test as its control role |
| `pamir-control` | the real control role, with a fake worker that the test serves from the generated service |
| `pamird` | both real roles together, on stores in temporary directories, including some whose disk is full or slow |

The simulation runs both roles' decisions against each other in memory, through hundreds of random
histories. Callers start, stop, and remove pods while streams break, disks are full or slow, the
worker refuses pods, pamird and the machine restart, and stores are lost or replaced by older
copies. The histories are the same each time the test runs.

After every step, the simulation checks these rules:

- Containers run only for a run that is recorded as live, and use host ids that its namespace holds.
- The control role keeps the spec of each of its pods.
- Nothing that the worker says changes whether a pod should be running, stopped, or removed, except
  that a pod whose spec sets `auto_remove` is removed at its end.
- No pod has a live run while the worker still has an earlier pod with its name.
- The control role keeps every pod that the worker has.
- The control role shows no pod as stopped or ended while a run of it is live.

After the control role's store is lost, or either store is replaced by an older copy, the last two
hold again only once the roles have resynced, and have nothing left to do. Whenever they reach that
point, the simulation also checks that both roles agree.

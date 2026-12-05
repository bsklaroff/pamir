# containerd

Pamir requires containerd, release 2.4 or newer, installed and running on every node. containerd
is responsible for:

- storing images: pulling them from registries, keeping their blobs, and unpacking their layers
- running pods: starting each container, and reporting when it exits or runs out of memory

Pamir's programs call containerd through containerd's own gRPC API. Two crates hold Pamir's code
for it:

- `pamir-containerd`: containerd's API as Rust code, and the client Pamir's programs use
- `pamir-containerd-fake`: a stand-in for the part of containerd's server that Pamir uses, kept in
  memory for tests

## The generated API

At build time, `pamir-containerd`'s `build.rs` compiles the `.proto` files copied from containerd's
source (API v1.12.0, the one containerd 2.4.1 uses, in `crates/pamir-containerd/proto`) into the
module `api`. For each of containerd's services that gives:

- message types: Rust structs for its requests and responses, such as `TransferRequest` and `Image`
- a client: such as `ImagesClient`, used to make calls
- a server trait: such as `Images`, which the fake implements to answer calls

## The `Containerd` client

`Containerd`, defined in `crates/pamir-containerd/src/client.rs`, is the client Pamir's programs
call containerd through. `pamird` and the registry each make one with `Containerd::new`, from
containerd's socket, and keep it for their whole life.

containerd reads an API call's namespace and lease from headers. A program never sets them itself:
it asks the client for a handle, and the handle puts them on every call made through it.

| Handle | Made by | Each call carries |
|---|---|---|
| `Namespaced` | `Containerd::namespace` | the namespace and the deadline |
| A leased `Namespaced` | `Namespaced::leased` | the namespace, the lease, and the deadline |
| `Unbounded` | `Namespaced::without_deadline` | the namespace, any lease, and no deadline |

A call not answered in full within the deadline (two minutes) fails as unknown. Only `Unbounded`
hands out the calls that can rightly take longer than that: applying a layer, a pull, and streaming
a layer's content.

For API calls that name no namespace, such as the subscription to events, a program calls a method
on `Containerd` itself instead of on a handle.

## The containerd API calls Pamir makes

Pamir's programs and the tests make these calls, and the fake serves these alone. Each call is made
on a client that a program's `Containerd` returns, itself or through a handle:

| Client | Calls | What they are for |
|---|---|---|
| `Containerd::namespaces` | `list`, `get`, `create` | finding a namespace's containerd namespace, reading its labels, and making it with Pamir's label |
| `Containerd::introspection` | `plugins` | finding where containerd keeps its content and snapshots, and how it shares content |
| `Containerd::subscription` | `subscribe` | following what changes in containerd, through `follow::follow` |
| `Namespaced::content` | `read`, `info`, `update`, `list_statuses`, `abort` | reading a small blob whole, reading a blob's record, setting its labels, listing uploads, and giving one up |
| `Unbounded::content` | `write`, `read` | writing a blob, and reading one as a stream |
| `Namespaced::images` | `create`, `get`, `list`, `delete` | image records |
| `Namespaced::leases` | `create`, `delete`, `list`, `list_resources`, `delete_resource` | the leases that keep blobs and snapshots from containerd's garbage collector, found by `pamir-image-store`'s [`lease::filter`](image-store.md#leases) |
| `Namespaced::snapshots` | `prepare`, `commit`, `stat` | layers' snapshots, and containers' writable layers |
| `Unbounded::diff` | `apply` | writing a layer's files into a snapshot |
| `Unbounded::transfer` | `transfer` | pulling an image from a registry, unpacked, with the request `transfer::pull` makes |
| `Namespaced::containers` | `create`, `list_stream`, `delete` | container records |
| `Namespaced::tasks` | `create`, `start`, `list`, `delete` | running a container's process, and removing it once it has ended |
| `Namespaced::events` | `publish` | publishing the follower's markers |

`pamir-containerd` also has functions of its own over these calls, and helpers that build a request
or interpret a response:

| Function | What it does | Calls it makes |
|---|---|---|
| `namespaces::found` | finds a containerd namespace's labels in containerd's listing | `Containerd::namespaces().list()` |
| `store::store` | finds where containerd keeps its content and snapshots, and how it shares content | `Containerd::introspection().plugins()` |
| `store::judge` | gives a verdict on the version containerd reports | none |
| `content::read_whole` | reads a small blob whole, up to a size limit the caller sets | `Namespaced::content().info()`, `Namespaced::content().read()` |
| `content::Writer` | writes a blob in pieces of up to 1 MiB, one per message, and commits it under a digest | `Unbounded::content().write()`, `Namespaced::content().abort()` |
| `follow::follow` | follows containerd's events, and subscribes again whenever containerd restarts | `Containerd::subscription().subscribe()`, `Namespaced::events().publish()` |
| `transfer::pull` | makes the request for a pull | none: its request is for `Unbounded::transfer().transfer()` |
| `failure::failure` | says which kind of failure a failed call's status is | none |

## Failed calls

The client never retries a failed call automatically, except that `follow::follow` subscribes again
after its subscription breaks. The function `failure::failure` takes a failed call's status and
returns a `Failure`, one of three kinds. The call also returns the status itself, with its code and
message, so the caller can act on a particular code such as `AlreadyExists`. The caller decides what
to do about each kind:

| Failure | Meaning | From |
|---|---|---|
| `Refused` | containerd answered with a refusal | the codes `InvalidArgument`, `NotFound`, `AlreadyExists`, `FailedPrecondition`, `OutOfRange`, `PermissionDenied`, `ResourceExhausted`, `Unimplemented`, `Unauthenticated` |
| `NotThere` | the connection was never made | containerd's socket could not be opened, whatever the code |
| `Unknown` | containerd may or may not have carried the call out | the codes `Unknown`, `Internal`, `Unavailable`, `Cancelled`, `DeadlineExceeded`, `Aborted`, `DataLoss`; a connection that broke during the call; an answer longer than the client takes |

A caller that receives `Unknown` makes the call again with the same name, so a retry is safe: if
containerd answers the retry with `AlreadyExists`, the first call succeeded. An `Unknown` can also
be a permanent failure, such as a bad spec, so a caller retries with a growing wait and a cap, and
reports the failure at the cap.

## Content

A blob is read in one of two ways:

- `content::read_whole` reads a manifest, an index, or a config into memory, up to a size its caller
  gives. A longer blob is refused before any of it is held.
- `Unbounded::content().read()` reads a layer as a stream, a message at a time, with no deadline.
  containerd sends at most 1 MiB in a message, and the bytes are handed on without a copy.

`Writer` writes a blob in three steps:

1. `Writer::open` starts an upload under a name the caller picks. It names no digest, so containerd
   takes every byte rather than answering from a blob it already holds.
2. `write` sends the bytes, at most 1 MiB to a message, and waits for containerd to take each
   message before it sends the next.
3. `commit` names the digest the caller computed. containerd checks the bytes against it and
   answers `Written`, or `AlreadyThere` where the namespace already held that blob.

A commit that containerd refuses gives the upload up, so its bytes are freed at once. containerd has
the client's deadline (two minutes) to answer each message: the open, each piece of a write, and
the commit. The upload as a whole has none.

containerd stores each blob's bytes once on disk, shared by every namespace, and each namespace
keeps its own record of which blobs it holds.

An upload has one writer at a time, and containerd refuses a second as unavailable. An upload
outlives containerd and a writer does not. After a write that failed as `Unknown`, a caller opens
the upload again by the same name, and `Writer::offset` gives the byte containerd holds.

## Following containerd's events

`follow::follow` returns a stream of messages, each one of three kinds:

| Message | Meaning |
|---|---|
| `Live` | a subscription is in place, and every change from now on arrives as an event |
| `Event` | one event, with its namespace and topic, and its body still encoded |
| `Lost` | nothing arrives until the next `Live`, and the status says why |

Following starts in three steps:

1. The follower subscribes, and publishes a sentinel marker event with the topic `/pamir/marker`, so
   that containerd will send it back as an event to prove the stream is live.
2. When the first event of any kind arrives, the subscription is proved, and the follower says
   `Live`. It filters its sentinel markers out of the events it passes on.
3. The calling program then generally lists containerd's current state once, such as with
   `Namespaced::tasks().list()`, for its starting state. Each `Event` received after `Live` updates
   that state.

The follower says `Lost` once when the stream ends or containerd refuses the subscription, and then
subscribes again, waiting longer after each failure. It also gives the subscription up and says
`Lost` when the calling program falls 1024 events behind, since containerd would otherwise queue
events for it without limit.

## Pulling an image

containerd pulls an image from a registry itself, in one call to its transfer service. It fetches
the image's manifest, config, and layers, stores them in its content store, unpacks the layers into
snapshots, and records the image under a name. The call returns once the image is there.

`transfer::pull` builds the request, for linux/amd64 and the snapshotter the caller names. A program
sends it with `Unbounded::transfer().transfer()`, since a pull takes as long as the image's size
requires. A pull made through a leased handle puts everything it fetches and unpacks on the lease.

The request carries no credentials and reports no progress. It names no resolver either, so
containerd ignores the node's registry configuration in `/etc/containerd/certs.d` (mirrors,
certificate authorities, and `skip_verify`) and trusts only the system's certificate authorities.

## Testing

### Against the fake

`pamir_containerd_fake::Fake` serves a containerd from memory on a unix socket, for tests. It mounts
nothing, runs nothing, and unpacks nothing. It keeps its own clock, except that a lease ends at the
wall clock's time, as in containerd.

The fake is trusted only where a test that runs against both it and a real containerd shows that it
matches. Three rules keep it that way:

1. The fake serves only the requests Pamir's code makes and the requests the tests make against
   both backends. It answers anything else as unimplemented.
2. A refusal carries containerd's code. Where Pamir can receive the refusal and a test against both
   backends makes it, the test snapshots the message, and the fake sends containerd's message.
   Every other refusal has a plain message the fake writes.
3. A test that passes against the fake but would fail against containerd is a bug in the fake. A
   behaviour of containerd that no such test checks is not.

Some tests check what Pamir's design assumes of containerd: how it answers for a blob it already
holds, what it puts on a lease, which manifests it picks from an index, and how it reads a label in
a filter. These run against the real containerd backend as well as the fake.

### Against a real containerd

The tests of `pamir-containerd` also run against a real containerd when `PAMIR_TEST_CONTAINERD`
names its binary.

The client under test reaches containerd through a proxy inside the test's process. The proxy
forwards every call, and injects faults by the call's method, as Envoy's fault filter does by route.

| The proxy | Effect |
|---|---|
| `hang`, `release` | holds every call of one method, unsent, until the test lets it go |
| `fail_once` | refuses the next call of one method with a status |
| `answer_too_long_once` | answers the next call of one method with a message longer than any client takes |
| `calls` | records each call, with its namespace and lease |
| `events` | records each event it passes back on a subscription |
| `subscribers` | counts the subscriptions to events still open |

Each test gets a containerd of its own, run under `rootlesskit` in a systemd user scope of its own.
`rootlesskit` gives containerd a user namespace, a mount namespace, and a delegated cgroup. The
tests refuse to run as root.

A real containerd also needs `runc`, a static `busybox`, and a user session of systemd.
`just test-containerd` fetches containerd 2.4.1 and its shim, checked against the hash containerd
publishes, puts the shim on `PATH`, and runs the tests.

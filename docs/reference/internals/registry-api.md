# Registry API

The registry serves each namespace's registry, backed by containerd's [image store](image-store.md)
on the control node. pamird tells it which namespaces to serve, and with which keys and limits. The
registry API is the gRPC API between them: the registry serves it, and pamird's control role is its
only client.

The `pamir-registry-api` crate holds the API's schema, in `proto/pamir/registry`, and the code
generated from it. [Registry API schema](registry-api-schema.md) describes every call and message.

The `registry` module of `pamir-control` is pamird's end of the API. The registry's end is not yet
built.

## The connection

The registry connects to pamird's socket, `/run/pamir/registry-api.sock`, which only root can open,
and serves the API on that connection. If the two were built with different versions of the API
(their `SCHEMA_HASH`es differ), pamird logs a warning and tells the registry nothing.

The registry keeps to the image store's [reserve](image-store.md#the-reserve) of free space, so it
needs to know the directories where containerd keeps its content and snapshots. pamird's worker role
looks them up and sends them to the control role, in the answer to
[`GetWorker`](worker-api.md#grpc-methods). The control role waits for them before it makes the
registry's socket, so that it can always send them to a registry that connects.

## The sync stream

The control role keeps one call of `Sync` open, which works as the worker API's
[sync stream](worker-api.md#the-sync-stream) does. pamird first sends everything the registry should
have, and then `Complete`, and after that sends each change:

| Message | Holds |
|---|---|
| `Machine` | the image store's [reserve](image-store.md#the-reserve), and where containerd keeps its content and snapshots |
| `Namespace` | a namespace's id, the public keys that verify its tokens, and the limits on what its registry stores |
| `NamespaceRemoved` | the name of a namespace that is gone |

The registry has no status to report, so it sends only `Complete`, as soon as the stream opens.

The registry serves a namespace on `/run/pamir/ns/<namespace>/registry.sock`, from the containerd
namespace `pamir-<namespace>`. It identifies a namespace by its id and not by its name, since a
namespace can be removed and another made with the same name.

## Testing

| Crate | Tests |
|---|---|
| `pamir-registry-api` | the checks on each message's values, and the API over a unix socket |
| `pamir-control` | the real control role, with a fake registry that the test serves from the generated service |
| `pamird` | that a restarted pamird sends the registry the same list |

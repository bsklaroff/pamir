# Crates

## [pamir](./pamir)

Pamir's one program on a host. It runs pamird, the relay, or the registry, as its first argument
names, writes their units with `install`, and is otherwise the operator's command, a client of
pamird's admin socket.

## [pamird](./pamird)

The node service. It joins its control and worker roles.

## [pamir-control](./pamir-control)

The control role of pamird: the API, namespaces, Pamir's config, and the control role's ends of the
worker API and the registry API.

## [pamir-worker](./pamir-worker)

The worker role of pamird: pods through containerd, the services' runtime directories, the `nft`
runner and the serving of the resolver's sockets, and the worker role's ends of the worker API and
the relay API.

## [pamir-worker-api](./pamir-worker-api)

The gRPC API between pamird's control role and its worker role, generated from the schema in the
crate's `proto/`.

## [pamir-relay-api](./pamir-relay-api)

The gRPC API between pamird and the relay, generated from the schema in the crate's `proto/`, and a
checked type for each pod, namespace, machine, and status.

## [pamir-registry-api](./pamir-registry-api)

The gRPC API between pamird and the registry, generated from the schema in the crate's `proto/`, and
a checked type for each namespace and for the machine.

## [pamir-grpc-transport](./pamir-grpc-transport)

What the worker, relay, and registry APIs share: serving and calling a gRPC service on a given
connection, and the stream that keeps the two ends in sync.

## [pamir-database](./pamir-database)

The database of each of pamird's roles, control and worker: `Records`, the interface a role
implements, and the job thread that decides every change against the role's state in memory, stores
it in a redb store, and publishes snapshots. `Changes` acts on what it stored, in order.

## [pamir-records](./pamir-records)

Both roles' records: their protobuf messages, and each role's migrations, the schemas they
registered, its state, and its decisions, which `pamir-database` runs. It also builds the messages
of the relay API and the registry API from the records.

## [pamir-netwall](./pamir-netwall)

The netwall's rules: a node's settings and range, the two nftables tables as text, the values
worked out for them, the netlink socket and the readings of the host, the reconcilers of the host
and of the tables, the making of the netwall's namespace, a pod's network, the resolver's sockets,
and what install decides.

## [pamir-netlink-messages](./pamir-netlink-messages)

Netlink messages, built and read as bytes: the route family's messages, nftables' events, and the
listing, reading, and deletion of connection records.

## [pamir-relay](./pamir-relay)

The relay. It carries every connection to and from pods.

## [pamir-registry](./pamir-registry)

The registry. It serves each namespace's registry, backed by containerd's image store.

## [pamir-service-lifecycle](./pamir-service-lifecycle)

What pamird, the relay, and the registry have in common as services: the event loop, job threads,
locked memory, systemd's readiness and watchdog, signals, logging, the watching of a directory, the
paths they share, the sockets that connect them, a clock, retry waits, and the making of
directories.

## [pamir-netshim](./pamir-netshim)

The program in a pod's netshim container: the pod's sockets and the connections it carries to and
from the relay, its names and DNS lookups, and the control connection.

## [pamir-api](./pamir-api)

The gRPC API, generated from the schema in `proto/`.

## [pamir-identifiers](./pamir-identifiers)

A type for each kind of name that comes from users and for a path on the host, the names of a run's
directories and FIFOs, and the socket names and ports Pamir reserves inside a pod.

## [pamir-wire-protocol](./pamir-wire-protocol)

Pamir's wire protocol: the frames netshim and the relay exchange, the stamp the relay writes ahead
of a connection it delivers, the definitions pamird writes for a pod's netshim, and the code that
carries connections for netshim and the relay.

## [pamir-image-store](./pamir-image-store)

The rules pamird and the registry share for writing containerd's image store.

## [pamir-containerd](./pamir-containerd)

containerd's gRPC API, generated from its own schema, and the client pamird and the registry call it
through.

## [pamir-containerd-fake](./pamir-containerd-fake)

A containerd for tests, served inside the test's process from the services containerd's schema
generates.

## [pamir-dev](./pamir-dev)

Development commands for the repository, run by the `justfile`, and `new-migration` and
`register-schema`, which add a migration of a role's records and register its schema.

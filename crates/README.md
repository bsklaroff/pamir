# Crates

## [pamir](./pamir)

Pamir's one program on a host. It runs `pamird`, the relay, or the registry, as its first argument
names, writes their units with `install`, and is otherwise the operator's command, a client of
`pamird`'s admin socket.

## [pamird](./pamird)

The node service, which joins its control and worker halves.

## [pamir-control](./pamir-control)

The control half of `pamird`: the API, namespaces, and Pamir's config.

## [pamir-worker](./pamir-worker)

The worker half of `pamird`: pods through containerd, the services' runtime directories, the
`nft` runner and the serving of the resolver's sockets, and the state files the relay and
the registry read.

## [pamir-netwall](./pamir-netwall)

The netwall's rules: a node's settings and range, the two nftables tables as text, the values
worked out for them, the netlink socket and the readings of the host, the reconcilers of the host
and of the tables, the making of the netwall's namespace, a pod's network, the resolver's sockets,
and what install decides.

## [pamir-netlink-messages](./pamir-netlink-messages)

Netlink messages, built and read as bytes: the route family's messages, nftables' events, and the
listing, reading, and deletion of connection records.

## [pamir-relay](./pamir-relay)

The relay, which carries every connection to and from pods.

## [pamir-registry](./pamir-registry)

The registry, which serves each namespace's registry over containerd's image
store.

## [pamir-service-lifecycle](./pamir-service-lifecycle)

What `pamird`, the relay, and the registry have in common as services: the event loop, job threads,
locked memory, systemd's readiness and watchdog, signals, logging, and the watching and reading of
a directory of state files.

## [pamir-netshim](./pamir-netshim)

The program in a pod's netshim container.

## [pamir-api](./pamir-api)

The gRPC API, generated from the schema in `proto/`.

## [pamir-wire-format](./pamir-wire-format)

Pamir's wire format: the type every program reads a name as, the frames netshim and the relay
exchange, the stamp the relay writes ahead of a connection it delivers, and the definitions `pamird`
writes for a pod's netshim.

## [pamir-state-files](./pamir-state-files)

The formats of the state files Pamir's services leave for each other under `/run/pamir`, and where
each run of a pod keeps its sockets, FIFOs, and output.

## [pamir-image-store](./pamir-image-store)

The rules `pamird` and the registry share for writing containerd's image store.

## [pamir-containerd](./pamir-containerd)

containerd's gRPC API, generated from its own schema, and the client `pamird` and the registry call
it through.

## [pamir-containerd-fake](./pamir-containerd-fake)

A containerd for tests, served inside the test's process from the services containerd's schema
generates.

## [pamir-dev](./pamir-dev)

Development commands for the repository, which the `justfile` runs.

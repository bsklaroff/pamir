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

The worker half of `pamird`: pods through containerd, the floor, and the state files the relay and
the registry read.

## [pamir-relay](./pamir-relay)

The relay, which carries every connection to and from pods.

## [pamir-registry](./pamir-registry)

The registry, which serves each namespace's registry over containerd's image
store.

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

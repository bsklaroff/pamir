# Wire format

The `pamir-wire-format` crate has four modules:

- `name`: the names every program reads
- `frame`: the frames netshim and the relay exchange
- `definitions`: the file of frames a pod's netshim reads at its start
- `stamp`: the stamp, a PROXY protocol v2 header at the start of a connection the relay delivers

## Frames and stamps

Frames are private to Pamir. A frame is a small binary message: a version, a kind, a length, and
that kind's fields. Only netshim, the relay, and `pamird` read or write frames. Frames are used in
three places:

- **At the start of a connection.** Every connection between netshim and the relay starts with one
  frame that states the connection's purpose.
- **On the control connection.** The relay and netshim keep each other up to date with frames sent
  on it.
- **In the file of definitions for netshim.** `pamird` writes one file for each pod, and the pod's
  netshim reads it at its start. The file tells netshim whether the pod has an egress proxy, and
  lists the pod's listeners and upstreams. Its kinds of frame are used nowhere else.

Stamps are public. A stamp is a PROXY protocol v2 header that the relay writes at the start of a
connection it delivers. It tells the receiving program who is calling. Any program can read a stamp,
including a stock proxy such as Envoy or HAProxy.

A connection from one pod to another uses both:

```text
program ── netshim ──[frame]──▶ relay ──[frame][stamp]──▶ netshim ──[stamp]──▶ program
```

The receiving netshim reads the frame to learn which listener should get the connection. It then
moves the stamp on to the program with the rest of the bytes, without reading it.

## Names

Namespaces, pods, containers, listeners, and upstreams are named by whoever uses Pamir: an operator,
or a program that starts pods through the API. Pamir puts each of these names into file paths, so
each must be a DNS label: lowercase letters, digits, and `-`, beginning and ending with a letter or
a digit. A label has no `/` and no `.`, so a name cannot lead out of its directory. A namespace's
name also has no two hyphens in a row, as containerd refuses a namespace with `--` in it.

| Type | Names | At most | Reserved for Pamir |
|---|---|---|---|
| `Namespace` | a namespace | 63 | |
| `PodName` | a dynamic pod's id, or a static pod's name | 63 | |
| `ContainerName` | a container of a pod | 63 | `netshim` |
| `SocketName` | a listener, or an upstream | 29 | `ingress`, `egress` |
| `Hostname` | a name a program looked up, as labels joined by dots | 253 | |

A program opens `/run/pod/<upstream>/<pod>.sock`. A unix socket's path holds 107 bytes, and an
upstream of 29 with a pod of 63 fills it exactly. The shorter limit is on the socket's name because
a person chooses it, while a pod's name is usually generated.

## Frames

```text
  1 byte    1 byte   2 bytes   `length` bytes
┌─────────┬────────┬─────────┬────────────────┐
│ version │ kind   │ length  │ fields         │
└─────────┴────────┴─────────┴────────────────┘
└───────── framing ──────────┘
```

Numbers are big-endian. An address, a count, an owner, and a group are 4 bytes each, and a port and
a mode are 2. A name field is one byte of length and then the name's bytes, and an absent name has a
length of 0.

| Number | Kind | From | Fields |
|---|---|---|---|
| `0x01` | `OpenEgressProxy` | netshim, opening | the address and port a program dialed, the port never 0; the name it looked up, if any |
| `0x02` | `OpenUpstream` | netshim, opening | the upstream; the pod whose file was opened, if it is a directory |
| `0x10` | `OpenListener` | the relay, opening | the listener |
| `0x11` | `OpenControl` | the relay, opening | none |
| `0x20` | `UpstreamPodsBegin` | the relay, on control | the upstream |
| `0x21` | `UpstreamPodAdd` | the relay, on control | the upstream; the pod |
| `0x22` | `UpstreamPodRemove` | the relay, on control | the upstream; the pod |
| `0x23` | `UpstreamPodsEnd` | the relay, on control | the upstream |
| `0x30` | `ListenerBound` | netshim, on control | the listener |
| `0x31` | `ListenerUnbound` | netshim, on control | the listener |
| `0x32` | `ListenersReported` | netshim, on control | none |
| `0x33` | `DnsLookupsRefused` | netshim, on control | a count, never 0 |
| `0x40` | `DefineEgressProxy` | `pamird`, in a pod's definitions | the most names netshim keeps, never 0 |
| `0x41` | `DefinePathListener` | `pamird`, in a pod's definitions | the listener |
| `0x42` | `DefinePortListener` | `pamird`, in a pod's definitions | the listener; its loopback port, never 0 |
| `0x43` | `DefineUpstreamFile` | `pamird`, in a pod's definitions | the upstream; its file's owner, group, and mode, where a mode is permission bits only |
| `0x44` | `DefineUpstreamFileAtStart` | `pamird`, in a pod's definitions | the same |
| `0x45` | `DefineUpstreamDirectory` | `pamird`, in a pod's definitions | the same, for each file in it |
| `0x4F` | `DefinitionsEnd` | `pamird`, in a pod's definitions | none |

A netshim speaks the version it was built with for as long as its pod runs, so a version stays in
the crate after a newer one is added. Any change to the bytes is a new version.

## Definitions

A pod's definitions are one file made of the `Define` frames above and ended by `DefinitionsEnd`.
They say whether the pod has an egress proxy, and list its listeners and upstreams. The reader
refuses the whole file if a frame cannot be read, if there is a second egress proxy, if two entries
share a name, if bytes follow `DefinitionsEnd`, or if `DefinitionsEnd` is missing.

The definitions come from `pamird` as a file, not from the relay as messages. That way the relay
does not control what a netshim does inside its pod: `OpenListener` names a listener, and never a
port or a file path.

## Stamps

A stamp is a PROXY protocol v2 header, so a stock proxy can read it. It uses version 2 with the
PROXY command, IPv4, and a stream. Pamir's custom fields follow the addresses. Each custom field is
a type, two bytes of length, and a value.

The relay writes a stamp when it delivers a connection to a path listener, or to the namespace's
management API or registry. A listener that is a port gets no stamp, since any program in the pod
could dial the port and write one. The control connection carries none either.

The relay stamps four kinds of connection:

| Origin of the connection | Source | Destination | Fields, in the order written |
|---|---|---|---|
| A program in a pod dialed an address, under transparent egress | `192.0.0.8:0` | the address and port the program dialed | `0xE1` the calling pod; `0xE2` the name the program looked up, if any |
| A peer connected to a published port on a loopback address | `192.0.0.8:0` | the local address and port the peer connected to | `0xE3`, with no value |
| A peer connected to a published port on any other address | the peer's address and port | the local address and port the peer connected to | `0xE3`, with no value |
| A program in a pod opened an upstream | `192.0.0.8:0` | `192.0.0.8:0` | `0xE1` the calling pod |

`192.0.0.8:0` is a placeholder for an address the stamp does not have, because a stock proxy closes
a connection whose header has no address.

Transparent egress is a setting in a pod's spec. With it, the pod's netshim takes every TCP
connection the pod's programs dial, and the relay delivers each one to the egress proxy the spec
names. An egress proxy is a user's program in another pod of the same namespace, and it reads the
stamp to decide what to do with the connection.

A published port is a port on the host that Pamir's config maps to a pod's listener or to the
namespace's registry. The relay binds the port and delivers each connection it accepts there,
stamped with the address and port that accepted it. The stamp also carries the peer's address,
unless the port is on loopback.

# Wire protocol

The `pamir-wire-protocol` crate defines the byte formats that netshim, the relay, and pamird
exchange, and holds the code that carries connections for netshim and the relay. It has six modules:

- `frame`: the frames netshim and the relay exchange
- `definitions`: the file of frames a pod's netshim reads at its start
- `stamp`: the stamp, a PROXY protocol v2 header at the start of a connection the relay delivers
- `socket`: reading a frame from a socket, writing bytes to one, and waiting until a socket is ready
- `pool`: the pool of pipes that netshim, or the relay, keeps for all its connections
- `carry`: moving a connection's bytes in both directions between two sockets

`frame`, `definitions`, and `stamp` only parse bytes into Rust types and write those types back as
bytes. They never touch a socket or wait, so their callers do the reading and writing. `socket`,
`pool`, and `carry` work with real sockets and pipes, on the single event loop of netshim or the
relay. The names inside frames and stamps use the types of [`pamir-identifiers`](identifiers.md).

## Frames and stamps

Frames are private to Pamir. A frame is a small binary message: a version, a kind, a length, and
that kind's fields. Only netshim, the relay, and pamird read or write frames. Frames are used in
three places:

- **At the start of a connection.** Every connection between netshim and the relay starts with one
  frame that states the connection's purpose.
- **On the control connection.** The relay and netshim keep each other up to date with frames sent
  on it.
- **In the file of definitions for netshim.** pamird writes one file for each pod, and the pod's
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

## Frames

```text
  1 byte    1 byte   2 bytes   `length` bytes
┌─────────┬────────┬─────────┬────────────────┐
│ version │ kind   │ length  │ fields         │
└─────────┴────────┴─────────┴────────────────┘
└───────── header ───────────┘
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
| `0x40` | `DefineEgressProxy` | pamird, in a pod's definitions | the most names netshim keeps, never 0 |
| `0x41` | `DefinePathListener` | pamird, in a pod's definitions | the listener |
| `0x42` | `DefinePortListener` | pamird, in a pod's definitions | the listener; its loopback port, never 0 |
| `0x43` | `DefineUpstreamFile` | pamird, in a pod's definitions | the upstream; its file's owner, group, and mode, where a mode is permission bits only |
| `0x44` | `DefineUpstreamFileAtStart` | pamird, in a pod's definitions | the same |
| `0x45` | `DefineUpstreamDirectory` | pamird, in a pod's definitions | the same, for each file in it |
| `0x4F` | `DefinitionsEnd` | pamird, in a pod's definitions | none |

A netshim speaks the version it was built with for as long as its pod runs, so a version stays in
the crate after a newer one is added. Any change to the bytes is a new version.

## Definitions

A pod's definitions are one file made of the `Define` frames above and ended by `DefinitionsEnd`.
They say whether the pod has an egress proxy, and list its listeners and upstreams. The reader
refuses the whole file if a frame cannot be read, if there is a second egress proxy, if two entries
share a name, if bytes follow `DefinitionsEnd`, or if `DefinitionsEnd` is missing.

The definitions come from pamird as a file, not from the relay as messages. That way the relay does
not control what a netshim does inside its pod: `OpenListener` names a listener, and never a port or
a file path.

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

## Carrying a connection

Most connections between netshim and the relay open with a single frame that says where the
connection goes. Every byte after that frame is passed on unmodified: netshim and the relay carry
the bytes between two sockets without reading them. The
[control connection](#the-control-connection) is the one exception, and carries only frames.

### The opening frame and the hops

The side that dials writes the opening frame with `socket::write_all`, and the side that accepts
reads it with `socket::read_frame`:

- **The frame has 15 seconds to arrive.** The deadline is `socket::FRAME_DEADLINE`. A connection
  whose frame is late is closed.
- **`read_frame` stops at the end of the frame.** A stamp, or the bytes of a program in the pod, may
  come right behind the frame. They stay in the socket, and are carried on to the next hop unread.
- **A frame that does not parse ends the connection**, whether its header or its fields fail.

Every hop carries its own part of the connection. The sending netshim accepts the program's
connection, dials the relay, and writes the frame. The relay reads that frame, dials the receiving
netshim, and writes a frame and a stamp. The receiving netshim reads its frame and dials the
listener. Each of them then calls `Connection::carry` with the socket it accepted and the socket it
dialed, and carries until the connection ends.

```text
         sending netshim           relay                 receiving netshim
program ──▶ ●═carry═● ─[frame]─▶ ●═carry═● ─[frame][stamp]─▶ ●═carry═● ─[stamp]─▶ listener
```

In each hop, the left `●` is the socket it accepted, and the right `●` is the socket it dialed.
Each arrow points the way its connection was dialed. Bytes travel both ways along the chain: the
program's bytes go right to the listener, and the listener's replies come back left to the program.

### Splicing

netshim and the relay must read the opening frame into their own memory, since they act on what it
says. Every byte after the frame is only passed on, so it never has to leave the kernel. `splice`
moves those bytes.

`splice` is a Linux system call that moves bytes between a pipe and another descriptor inside the
kernel. One end of every `splice` must be a pipe, so bytes cannot go straight from one socket to
another. Instead, each move takes two calls: one from the sending socket into a pipe, and one from
the pipe into the receiving socket. The bytes are never copied into the memory of netshim or the
relay, so carrying costs less than reading them into a buffer and writing them out again.

`Connection::carry` runs two such moves at once, one for each direction of the connection. When one
side closes its end, `carry` closes the other side for writing, and the reply direction keeps
going. The connection ends once both directions have ended, or at once when a read fails, and
`carry` then closes both sockets. The next hop sees that as a close, or as a reset where bytes were
left unread.

A direction waits only when a `splice` would block. netshim and the relay each run every task on
one thread, so a busy connection that never blocks would keep that thread from everything else.
After a direction writes 8 MiB without waiting (`carry::PAUSE_AFTER`), it lets the other tasks run
once before it carries on.

`splice` stops at a TCP sender's urgent byte, sent with `MSG_OOB`, and never steps over it. There,
the direction reads past the byte through memory once, and drops it, as a plain read drops it. Every
byte after it is carried.

A quiet connection is never timed out. The one deadline is for a receiver that stops reading: once
the sender has closed, the receiver has 60 seconds to take more bytes, or the whole connection is
closed. The deadline is `carry::HALF_CLOSED_DEADLINE`, and it starts again each time the receiver
takes some. Without it, a receiver that never reads would hold a pipe for good.

### The pipe pool

A pipe is a buffer in the kernel, 64 KiB by default, with a descriptor for each of its two ends.
Each pipe costs several system calls to make and two descriptors to keep. So no connection gets
pipes of its own. netshim keeps one pool of pipes, `pool::Pool`, for all its connections, and the
relay keeps another pool for its connections.

Under gVisor, netshim grows each new pipe to 1 MiB. gVisor runs a kernel of its own in user space,
and each system call netshim makes goes to that kernel instead of the host's kernel, so each call
costs far more than it would under runc. Each `splice` moves at most one pipe's worth of bytes, so a
megabyte takes 32 calls through a 64 KiB pipe, and 2 through a 1 MiB pipe. Under runc, calls are
cheap, and the pipes keep the kernel's default size.

## The control connection

The relay dials `ingress.sock` and opens the control connection with `OpenControl`. After that, both
ends send only frames, and nothing is carried:

- **The relay sends the pods behind each upstream**, with `UpstreamPodsBegin`, `UpstreamPodAdd`,
  `UpstreamPodRemove`, and `UpstreamPodsEnd`.
- **netshim reports its path listeners and refused DNS lookups**, with `ListenerBound`,
  `ListenerUnbound`, `ListenersReported`, and `DnsLookupsRefused`.

Each end reads the other's frames with `socket::read_frame`, one after another, with no deadline.
netshim holds one control connection at a time, and closes the older one when a newer one arrives. A
header that does not parse ends the connection, since the header's length is the only way to find
where the next frame begins. Fields that do not parse refuse only their frame, and the next frame is
read. netshim's side of the connection, and when it asks the relay for a new one, are in [netshim's
page](netshim.md#the-control-connection).

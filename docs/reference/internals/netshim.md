# netshim

netshim, built from the `pamir-netshim` crate, is the program in each pod that connects the pod to
the relay. It is responsible for:

- binding the pod's sockets: the files of its upstreams, and the socket that receives the relay's
  deliveries
- carrying each connection between a program in the pod and the relay
- serving as the pod's DNS resolver, under transparent egress

The relay decides who may reach whom. netshim carries connections both ways: the ones the relay
delivers into the pod, and the ones the pod's programs make to the outside. It uses the frames and
carrying code of [`pamir-wire-protocol`](wire-protocol.md).

netshim runs in the pod's `netshim` container, under the pod's runtime: runc or gVisor. Under gVisor
each system call is costly, so netshim runs on one thread, and makes no system call while idle. It
is statically linked, so its image holds that one file and nothing else.

## Settings

netshim takes two directories and one flag:

| Argument | Is |
|---|---|
| the netshim directory | a directory on the host, bind-mounted into the `netshim` container, that netshim shares with pamird and the relay ([The netshim directory](#the-netshim-directory)) |
| the pod's `/run/pod` | the directory where the pod's programs and netshim bind their sockets ([`/run/pod`](#runpod)) |
| `--own-kernel` | given where the pod's kernel is its own, as under gVisor |

Everything else comes from `definitions` in the netshim directory, a file of
[frames](wire-protocol.md#definitions) that pamird writes:

- **Transparent egress**, or none. Under transparent egress, every TCP connection a program in the
  pod dials goes to the egress proxy the pod's spec names, and netshim answers the pod's DNS
  lookups.
- **The pod's listeners.** A path listener is a socket file a program binds in `/run/pod`. A port
  listener is a TCP port on loopback where a program listens.
- **The pod's upstreams.** Each is a socket outside the pod, reached through a file netshim keeps
  in `/run/pod`, as one file or as a directory of a file for each pod ([`/run/pod`](#runpod)).

The flag changes three things:

| | `--own-kernel`, as under gVisor | Without it, as under runc |
|---|---|---|
| The route and rules of transparent egress | set by netshim ([The route and rules](#the-route-and-rules)) | set by pamird, before netshim starts |
| The size of a pipe | 1 MiB | the kernel's default |
| Capabilities netshim needs | `CAP_CHOWN` and `CAP_DAC_OVERRIDE`, and `CAP_NET_ADMIN` under transparent egress | `CAP_CHOWN` and `CAP_DAC_OVERRIDE` |

`CAP_CHOWN` lets netshim give an upstream's files their owner. netshim gives an upstream's directory
to the upstream's owner with no write permission for anyone, so no non-root program of the pod can
add or remove a file there. `CAP_DAC_OVERRIDE` lets netshim bind its files there all the same, and
connect to a path listener's file whatever its mode.

## Directories and files

### The netshim directory

pamird is to make the netshim directory on the host for each run of the pod, and bind-mount it into
the `netshim` container alone. The relay reaches it from the host. The pod's programs never see it.

| File | Made by | Mode |
|---|---|---|
| `definitions` | pamird, before netshim starts. netshim reads it once, at most 256 KiB | |
| `egress.sock` | the relay. The relay listens, and netshim connects for each connection out of the pod | |
| `ingress.sock` | netshim. netshim listens, and the relay connects for each delivery into the pod, and for the control connection | `0660` |
| `names` | netshim, under transparent egress ([Names](#names-and-dns-lookups)) | `0600` |

`ingress.sock` needs its group bits for the relay to connect, through the directory's default ACL.

### `/run/pod`

| File | Made by | Mode |
|---|---|---|
| `<listener>.sock` | the listener's program. netshim watches for it, and never removes it | the program's |
| `<upstream>.sock` | netshim, for an upstream that is one file | the owner, group, and mode the definitions give |
| `<upstream>/` | netshim, at its start, for an upstream that is a directory | the files' owner and group. Whoever may use the files may enter it, and no one may write it. Files of mode `0600` get a directory of mode `0500`, and files of `0660` one of `0550` |
| `<upstream>/<pod>.sock` | netshim, for each pod the relay names | the owner, group, and mode the definitions give |
| `.netshim/` | netshim, at its start: its staging directory | `0700`, owned by netshim |

`/run/pod` should be owned by netshim's user, with mode `1777`, as `/tmp` has. The pod's programs
then bind their listeners there, and no non-root program removes or renames a file another user
owns.

The modes in `/run/pod` hold against the pod's non-root programs. A program that runs as root in the
pod keeps `CAP_DAC_OVERRIDE` and `CAP_FOWNER` unless its spec drops them, and can then change any
file there.

netshim places each file a caller relies on in three steps. It binds the socket as
`.netshim/.netshim.sock`, gives it its mode and then its owner, and renames it into place. So a
watcher sees one file appear, already listening, with its mode and owner set. No non-root program of
the pod can reach the socket before then, since no other user may enter `.netshim/`.

## Serving

### Connections into the pod

The relay connects to `ingress.sock`, and writes one frame:

- **`OpenListener`**: netshim connects to the listener, to `/run/pod/<listener>.sock` or to its port
  on `127.0.0.1`, and carries the connection. A path listener's connection starts with the relay's
  [stamp](wire-protocol.md#stamps), and netshim passes the stamp on unread.
- **`OpenControl`**: the connection is the [control connection](#the-control-connection).

A connection whose frame does not come within 15 seconds, does not parse, or names a listener the
definitions lack is closed, and so is one whose listener refuses it.

### Connections out of the pod

netshim connects to `egress.sock` for each connection a program in the pod opens, and writes one
frame:

- **A program connects to an upstream's file**: `OpenUpstream`, with the upstream, and the pod where
  the upstream is a directory.
- **A program dials an address, under transparent egress**: the pod's rules send the connection to
  netshim's TCP port. netshim reads where it was going, and writes `OpenEgressProxy` with that
  address and port, and the name netshim gave that address, if any. A dial to port 53 is a DNS
  lookup over TCP, and netshim answers it itself. A dial whose destination netshim cannot read, or
  one to loopback or to port 0, is closed.

### The control connection

The relay opens the control connection, and netshim holds one at a time: a newer one replaces the
older one, and netshim closes the older one.

| netshim sends | When |
|---|---|
| `ListenerBound`, for each path listener bound, then `ListenersReported` | first, on every control connection |
| `ListenerBound` or `ListenerUnbound` | as each listener's file comes and goes |
| `DnsLookupsRefused`, with a count | when a DNS lookup was refused at the names' limit since the last count |

| The relay sends | netshim |
|---|---|
| `UpstreamPodsBegin` | starts a whole list for that upstream |
| `UpstreamPodAdd` | binds the pod's file, or an upstream's one file with its first pod |
| `UpstreamPodRemove` | removes the pod's file, or an upstream's one file with its last pod |
| `UpstreamPodsEnd` | removes each file of that upstream the list did not name |

netshim keeps no queue of messages. It keeps only what it last told the relay of each listener, and
sends what has changed since.

### Moving `ingress.sock` into place

Binding `ingress.sock` is the last step of netshim's startup sequence: netshim binds it under
another name, and renames it into place. That rename is netshim's signal that it is ready, so
everything a program in the pod relies on is in place before the rename. The relay is to dial once
it sees the file appear.

When the control connection ends, netshim asks the relay for a new one by moving a fresh socket into
place over `ingress.sock`. netshim relies on the relay watching the netshim directory, and dialing
when it sees the move. Deliveries and connections out of the pod go on meanwhile.

### Names and DNS lookups

Under transparent egress, netshim answers each DNS lookup the pod's rules send to its UDP port, or
that a program sends over TCP to port 53. It gives each new name the next address of `240.0.0.0/8`,
from `240.0.0.1`, and the name keeps it for the pod's life. A dial to that address then reaches the
egress proxy with the name the program looked up.

netshim keeps every name it has given in the names file, `names` in the netshim directory, one name
to a line in the order given. A netshim started again reads the file back, so each name keeps its
address for the life of the pod.

The definitions give the most names netshim keeps for a pod. Pamir's config is to set it to 131,072
by default, and an operator may raise it as far as 16,777,214, every address of `240.0.0.0/8` but
the first and the last. At the limit, a DNS lookup of a new name gets a server failure.

## Cooperative scheduling

netshim runs every task on one thread, in tokio's current-thread runtime, so its state needs no
lock. tokio switches tasks only where the running task awaits something that is not ready. A call
on a socket that succeeds returns at once, so a task whose sockets always have bytes or room never
awaits, and keeps the thread. Meanwhile no other connection moves a byte, no DNS lookup is answered,
and no `SIGTERM` is seen. Under gVisor, where each call is costly, one busy task held the thread
for over a second in a measurement.

netshim bounds that the way tokio's own sockets do. Before each unit of work that may go on without
a wait, a task spends one unit of tokio's budget, and once it has spent 128 it lets the other tasks
run before it goes on. A unit is:

- each read or write on a socket in `pamir-wire-protocol`: on the control connection, for an
  opening frame, or for a DNS lookup over TCP
- each event of the watch on `/run/pod`, and each listener netshim looks at after an overflow
- each upstream's file netshim binds again, and each one it removes at a list's end

A carried connection counts bytes instead, since one `splice` can move a megabyte. Each direction
lets the other tasks run once it has written 8 MiB without waiting
([Splicing](wire-protocol.md#splicing)).

## The route and rules

Under transparent egress with `--own-kernel`, netshim sets these itself, with `CAP_NET_ADMIN`:

- **A default route through loopback**, with one netlink message from `pamir-netlink-messages`.
- **Two rules in the `nat` table**: one sends each TCP connection not for `127.0.0.0/8` to port
  10301, and one sends each UDP datagram for port 53 not for `127.0.0.0/8` to port 10302.
  `rules::set_rules` replaces the whole table with the bytes `iptables-legacy-restore` writes for
  the same rules (`IPT_SO_SET_REPLACE`). It first reads how many entries the table has, since the
  kernel refuses a replacement without that count.

Without the flag, pamird is to put the same route and rules in place before netshim starts, with an
address of `240.0.0.0/8` on loopback as the route's source.

## Testing

The tests run netshim's library on the test's own loop, over real sockets in a temporary directory,
with the test standing in for the relay and the pod's programs. A deadline is tested with tokio's
clock stopped. The tests in `program` run the built program.

`just test-netshim` runs the system tests under `rootlesskit`, each in network namespaces of its
own. They carry a dial and its DNS lookup over the route and rules netshim needs, and check netshim
setting those itself, both in the kernel and in a rootless gVisor sandbox. The recipe fetches
gVisor's release 20261123.2, and checks it against the SHA-512 gVisor publishes.

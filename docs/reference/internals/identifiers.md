# Identifiers

The `pamir-identifiers` crate defines a type for each kind of name that comes from users, and a type
for a path on the host. It also holds the names of a run's directories and FIFOs, and the socket
names and ports that Pamir reserves inside a pod. Its types and constants are at its root.

## Naming rules

Namespaces, pods, containers, listeners, and upstreams are named by whoever uses Pamir: an operator,
or a program that starts pods through the API. Pamir puts each of these names into file paths, so
each must be a DNS label: lowercase letters, digits, and `-`, beginning and ending with a letter or
a digit. A label has no `/` and no `.`, so a name cannot lead out of its directory. A namespace's
name also has no two hyphens in a row, as containerd refuses a namespace with `--` in it.

| Type | Names | At most | Reserved for Pamir |
|---|---|---|---|
| `Namespace` | a namespace | 63 | |
| `PodName` | a pod | 63 | |
| `ContainerName` | a container of a pod | 63 | `netshim` |
| `SocketName` | a listener, or an upstream | 29 | `ingress`, `egress` |
| `Hostname` | a name a program looked up, as labels joined by dots | 253 | |

A program opens `/run/pod/<upstream>/<pod>.sock`. A unix socket's path holds 107 bytes, and an
upstream of 29 with a pod of 63 fills it exactly. The shorter limit is on the socket's name because
a person chooses it, while a pod's name is usually generated.

## Host paths

`HostPath` is the type of a path on the host that comes from outside Pamir's code, such as a pod's
host path mount, or a directory that a namespace's pods may mount from.

A host path is absolute, is UTF-8 with no NUL, and is at most 4,095 bytes long, as Linux allows.
None of its parts is empty, `.`, or `..`, and only `/` itself ends in a slash. So there is only one
way to write each path, and no path can climb out of a directory it begins with.

`HostPath::starts_with` tells whether one path is inside another. It compares whole parts, so
`/srv/shop/data` is inside `/srv/shop`, and `/srv/shopping` is not. It does not follow symbolic
links. The code that opens a path has to refuse a link that leads elsewhere.

## Names of a run

pamird makes the directories and named pipes (FIFOs) of each run of a pod, and the relay finds them
by name. Both work out the names with the types here, so the two cannot disagree.

`Run` is one run of a pod, and prints as `<namespace>.<pod>.<run_number>`, from the names of the
namespace and the pod. pamird takes the number from a counter it keeps for the whole node, so no two
runs share one.

| Path | Holds |
|---|---|
| `/run/pamir/sockets/<run>` | the run's sockets |
| `/run/pamir/output/<run>/<container>.stdout` and `.stderr` | the FIFOs that receive each container's output and errors, written by containerd's shim and read by the relay; netshim's are named `netshim` |
| `/var/lib/pamir/logs/<run>` | the log files the relay writes from those FIFOs |
| `/run/pamir/ns/<namespace>/api.sock` and `registry.sock` | the namespace's management API and registry |

The directories above these are constants in `pamir-service-lifecycle`'s `paths` module.

A unix socket's path holds at most 107 bytes, and with the longest names a run's socket directory
alone takes 167. So a socket there is bound and reached through the directory's file descriptor, as
`/proc/self/fd/<descriptor>/<socket>`, and never by its full path.

## Reserved names and ports

Pamir keeps a few names and ports in each pod for itself.

| Item | Value | Used by |
|---|---|---|
| `ContainerName`'s reserved name | `netshim` | the container Pamir adds to a pod |
| `RelaySocket::Egress` | `egress.sock` | the relay listens, and netshim connects for each connection a program in the pod opens |
| `RelaySocket::Ingress` | `ingress.sock` | netshim listens, and the relay connects for each delivery into the pod and for the control connection |
| `NETSHIM_DIAL_PORT` | 10301 on loopback | under transparent egress, the pod's rules send each TCP connection not for `127.0.0.0/8` to netshim here |
| `NETSHIM_LOOKUP_PORT` | 10302 on loopback | under transparent egress, the pod's rules send each UDP datagram for port 53 not for `127.0.0.0/8` to netshim here |

`SocketName` reserves each `RelaySocket`'s name, so no listener or upstream is named `egress` or
`ingress`.

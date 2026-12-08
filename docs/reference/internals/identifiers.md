# Identifiers

The `pamir-identifiers` crate defines a type for each kind of name that comes from users. It also
holds the socket names and ports that Pamir reserves inside a pod. It has no modules: its types and
constants are at its root.

## Naming rules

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

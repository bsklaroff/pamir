# State files

pamird, the relay, and the registry run as separate services, and each is restarted on its own.
While they run, they share nothing but state files under `/run/pamir`. pamird writes what the relay
and the registry should do, and the relay writes back what it did.

The `pamir-state-files` crate holds the format of each file, in four modules:

- `relay`: the files pamird writes for the relay
- `registry`: the files pamird writes for the registry
- `status`: the statuses the relay writes for pamird
- `paths`: where each run of a pod keeps its sockets, named pipes (FIFOs), and output

The crate turns values into bytes and bytes into values, and makes no system calls. The programs
that use it write each file atomically, under a temporary name, and then rename it into place. They
read and watch the directories themselves. netshim reads none of these files.

## The files

| Type | Directory | Name | Description |
|---|---|---|---|
| `relay::Pod` | `/run/pamir/relay` | `pod.<namespace>.<pod>.json` | from pamird to the relay: what the relay needs to carry one pod's connections |
| `relay::Namespace` | `/run/pamir/relay` | `namespace.<namespace>.json` | from pamird to the relay: who may open a namespace's sockets, and its pods' resolvers and connection limit |
| `relay::Machine` | `/run/pamir/relay` | `machine.json` | from pamird to the relay: the host's published ports, and the relay's connection and output limits |
| `registry::Namespace` | `/run/pamir/registry` | `namespace.<namespace>.json` | from pamird to the registry: the keys and limits of a namespace's registry |
| `registry::Machine` | `/run/pamir/registry` | `machine.json` | from pamird to the registry: the image store's reserve, and where containerd keeps its data |
| `status::Status` | `/run/pamir/relay-status` | `pod.<namespace>.<pod>.<run_number>.json` | from the relay to pamird: what the relay did with a run's pod file |
| `status::Machine` | `/run/pamir/relay-status` | `machine.json` | from the relay to pamird: the host's published ports the relay could not bind |

A `<run_number>` numbers one run of a pod. pamird takes it from a counter it keeps for the whole
node, so no two runs share one, even under a reused name.

## What each file holds

Each file below has an example, followed by a table of its fields.

Every file's `version` is the version of its format, `RELAY_VERSION` or `REGISTRY_VERSION`, and
both are currently 1.

Every field is required. A field that holds nothing is `null` or `[]`, and a reader refuses a
file with a field missing.

### `relay::Pod`

From pamird to the relay: what the relay needs to carry one pod's connections.

```json
{
  "version": 1,
  "run_number": "184",
  "namespace": "shop",
  "pod": "checkout-3",
  "manager": "tenant",
  "labels": [["app", "checkout"], ["tier", "backend"]],
  "netshim_wire_format": 1,
  "egress_proxy": { "pod": "gateway", "listener": "egress-in" },
  "listeners": [
    { "name": "metrics", "form": "path",
      "callers": [{ "manager": "operator", "name": "monitor" }] },
    { "name": "web", "form": "port",
      "callers": [{ "manager": "operator", "labels": [["role", "router"]] }] }
  ],
  "upstreams": [
    { "name": "api", "to": { "namespace": "api" } },
    { "name": "cache", "to": { "listeners": "cache" } },
    { "name": "db", "to": { "pod": "postgres", "listener": "sql" } }
  ],
  "containers": ["app", "migrate"],
  "address": null
}
```

| Field | Value | Meaning |
|---|---|---|
| `run_number` | decimal digits, as a string, so that a reader that holds numbers as doubles keeps all 64 bits | the run the file describes, and a file with another run number is a new run of the pod |
| `namespace`, `pod` | names | the pod's namespace and name, matching the file's name |
| `manager` | `operator` or `tenant` | an operator pod, managed through the admin socket, or a tenant pod, managed through its namespace's management API |
| `labels` | `[key, value]` pairs, sorted by key | the pod's labels, and a caller given by labels admits a pod that carries every label it names |
| `netshim_wire_format` | a number, or `null` | the wire format version the pod's netshim speaks, or `null` for a pod with no netshim and so no sockets |
| `egress_proxy` | `{"pod", "listener"}`, or `null` | the listener in another pod that receives this pod's outbound connections, under transparent egress |
| `listeners` | `{"name", "form", "callers"}` each, sorted by name | the sockets the pod serves, each a `path` or a `port`, and `callers` says which other pods may open each |
| a caller | `{"manager", "name"}` or `{"manager", "labels"}` | one pod by name, or every pod of that kind that carries all the labels |
| `upstreams` | `{"name", "to"}` each, sorted by name | the sockets the pod opens elsewhere |
| an upstream's `to` | `{"pod", "listener"}`, `{"listeners": <name>}`, `{"namespace": "api"}`, or `{"namespace": "registry"}` | one pod's listener, every listener of that name whose callers admit this pod, or the namespace's management API or registry |
| `containers` | names, sorted | the pod's containers, whose output and errors the relay reads from a named pipe each |
| `address` | an IPv4 address, or `null` | an `internet` pod's address, by which the relay tells whose DNS query it is |

A `path` listener is a socket file the pod's program binds in `/run/pod`, and each connection to it
starts with a [stamp](wire-protocol.md#stamps) naming the caller. A `port` listener is a loopback
TCP port, for a program that can only listen on TCP. Its connections carry no stamp, since any
program in the pod could dial the port and write one.

### `relay::Namespace`

From pamird to the relay: who may open a namespace's sockets, and its pods' resolvers and connection
limit.

```json
{
  "version": 1,
  "namespace": "shop",
  "api_callers": [{ "manager": "operator", "name": "deployer" }],
  "registry_callers": [
    { "manager": "operator", "name": "deployer" },
    { "manager": "tenant", "labels": [["role", "builder"]] }
  ],
  "resolvers": ["9.9.9.9", "2620:fe::fe"],
  "pod_connection_limit": 1024
}
```

| Field | Value | Meaning |
|---|---|---|
| `namespace` | a name | the namespace, matching the file's name |
| `api_callers` | callers | who may open the namespace's management API, always none for `system` |
| `registry_callers` | callers | who may open the namespace's registry |
| `resolvers` | IP addresses, in the order to try | the DNS resolvers of the namespace's `internet` pods, or the host's resolvers where the list is empty |
| `pod_connection_limit` | a count | the most connections one tenant pod of the namespace may hold open |

### `relay::Machine`

From pamird to the relay: the host's published ports, and the relay's connection and output limits.

```json
{
  "version": 1,
  "host_ports": [
    { "address": "127.0.0.1", "port": 5000, "namespace": "system",
      "to": { "namespace": "registry" } },
    { "address": "127.0.0.1", "port": 8080, "namespace": "shop",
      "to": { "pod": "storefront", "listener": "web" } }
  ],
  "connection_limits": { "connections": 150000, "tenant_connections": 128000,
                         "published_port_connections": 4096, "pipes": 37500 },
  "output_limits": { "rate_bytes": 1048576, "size_bytes": 10000000 }
}
```

| Field | Value | Meaning |
|---|---|---|
| `host_ports` | `{"address", "port", "namespace", "to"}` each, sorted by address, then port | the host's published ports: an IPv4 address and a port on the host, and where each leads |
| a port's `to` | `{"pod", "listener"}`, or `{"namespace": "registry"}` | a pod's listener in that namespace, or the namespace's registry |
| `connection_limits` | `{"connections", "tenant_connections", "published_port_connections", "pipes"}`, each a count | the most connections the relay carries in all, that tenant pods hold together, and that one published port holds off loopback; `pipes` limits how many of the relay's own pipes for connection bytes may hold bytes at once, and past it the relay buffers in its own memory |
| `output_limits` | `{"rate_bytes", "size_bytes"}`, each a number of bytes | the most bytes per second a container may print, past which the container waits, and how many bytes of its output are kept |

### `registry::Namespace`

From pamird to the registry: the keys and limits of a namespace's registry.

```json
{
  "version": 1,
  "namespace": "shop",
  "keys": [{ "id": "2026-11", "key": "-----BEGIN PUBLIC KEY-----\n…\n-----END PUBLIC KEY-----\n" }],
  "limits": { "push_bytes": null, "repository_bytes": 21474836480, "namespace_bytes": null }
}
```

| Field | Value | Meaning |
|---|---|---|
| `namespace` | a name | the namespace, matching the file's name |
| `keys` | `{"id", "key"}` each, sorted by id | the public keys that verify the namespace's tokens; with none, the registry answers every request `401` |
| `limits` | `{"push_bytes", "repository_bytes", "namespace_bytes"}`, each bytes, or `null` | the most one push may bring, one repository may hold, and the namespace's repositories may hold together, with `null` for no limit |

The registry serves the namespace on `/run/pamir/ns/<namespace>/registry.sock`, from the
containerd namespace `pamir-<namespace>`.

### `registry::Machine`

From pamird to the registry: the [image store's reserve](image-store.md#the-reserve), and where
containerd keeps its data.

```json
{
  "version": 1,
  "reserve_bytes": 5000000000,
  "content_directory": "/var/lib/containerd/io.containerd.content.v1.content",
  "snapshots_directory": "/var/lib/containerd/io.containerd.snapshotter.v1.overlayfs"
}
```

| Field | Value | Meaning |
|---|---|---|
| `reserve_bytes` | bytes | the free space the image store keeps back, and the registry refuses a push while less is free |
| `content_directory` | a [host path](identifiers.md#host-paths) | where containerd keeps its content |
| `snapshots_directory` | a [host path](identifiers.md#host-paths) | where containerd keeps its snapshots |

### `status::Status`

From the relay to pamird: what the relay did with a run's pod file.

```json
{
  "version": 1,
  "state": "failed",
  "reason": "the pod's netshim speaks version 2 of the wire format, and this relay speaks 1"
}
```

| Field | Value | Meaning |
|---|---|---|
| `state` | `applied`, `netshim-ready`, or `failed` | `applied` when everything the pod's file asks for is in place, `netshim-ready` when the relay also holds a control connection to the pod's netshim, and `failed` when the relay could not apply the file or later stopped carrying for the pod |
| `reason` | text, or `null` | why the run failed, given with `failed` alone |

### `status::Machine`

From the relay to pamird: the host's published ports the relay could not bind.

```json
{
  "version": 1,
  "machine_digest": "sha256:50fd68523817b7d1e9ee877e9b95de9e11935779cf06e3e2cf60724c50a15b5d",
  "unbound": [{ "address": "127.0.0.1", "port": 8080, "reason": "the address is in use" }]
}
```

| Field | Value | Meaning |
|---|---|---|
| `machine_digest` | `sha256:` and 64 lowercase hexadecimal digits | the SHA-256 digest of the `relay::Machine` file this answers |
| `unbound` | `{"address", "port", "reason"}` each, sorted by address, then port | the host's published ports the relay could not bind, and why; a port not listed is bound |

The relay sets `machine_digest` to the SHA-256 digest of the `relay::Machine` file it last read, as
pamird wrote it. pamird takes a status as the answer to the file it wrote only when the digests
match, so it never mistakes the answer to an older file for the answer to the current one.

## Callers

A caller list says which pods may open a socket. A pod's listeners each have one, and so do a
namespace's management API and registry. Each entry names a kind of pod, and then one pod of that
kind by its name, or every pod of that kind that carries a set of labels:

| Entry | Admits |
|---|---|
| `{"manager": "operator", "name": <name>}` | the operator pod with that name |
| `{"manager": "operator", "labels": [...]}` | every operator pod that carries all the labels |
| `{"manager": "tenant", "name": <name>}` | the tenant pod with that name |
| `{"manager": "tenant", "labels": [...]}` | every tenant pod that carries all the labels |

A pod is admitted if it matches any entry, so a list admits several pods by name with an entry for
each. Within one entry, the pod must carry every label.

The kind is part of every entry because whoever makes a pod chooses its name and labels. Only root
makes operator pods, through the admin socket. Whoever has access to a namespace's management API
makes tenant pods, with any name or labels. Without the kind, an entry for the pod named `server`
would admit a tenant pod given that name once the operator pod is gone, and an entry for pods
labeled `role=router` would admit any tenant pod given that label. With it, no tenant pod matches an
entry for operator pods. A socket that admits both kinds has an entry for each.

## Size limits

| File | At most |
|---|---|
| `relay::Pod`, `relay::Namespace`, `relay::Machine`, `registry::Namespace`, and `registry::Machine` | 1 MiB |
| `status::Status` | 4 KiB |
| `status::Machine` | 4 MiB, since the relay can report a reason for each of the 1,024 published ports |
| a status's reason | 1,024 bytes of printable ASCII |

A writer refuses to make a file over its limit, and a reader refuses to read one. Lists have no
limit of their own: a file holds as many entries as fit.

A reason is printable ASCII, since other characters could let the relay forge a line in root's log,
drive a terminal, reverse the direction of text, or hide text. `Reason::lossy` makes any text a
reason, by escaping every character that is not printable ASCII and cutting the text at 1,024 bytes.

## Paths

pamird makes a run's directories, and the relay finds them from the names in the pod's file. Both
work out each path with the functions in `paths`, so the two cannot disagree.

| Path | Holds |
|---|---|
| `/run/pamir/sockets/<namespace>.<pod>.<run_number>` | the run's sockets |
| `/run/pamir/output/<namespace>.<pod>.<run_number>/<container>.stdout` and `.stderr` | the named pipes (FIFOs) that receive each container's output and errors, written by containerd's shim and read by the relay; netshim's pipes are named `netshim`, a name [`pamir-identifiers`](identifiers.md) reserves |
| `/var/lib/pamir/logs/<namespace>.<pod>.<run_number>` | the log files the relay writes from those pipes |
| `/run/pamir/ns/<namespace>/api.sock` and `registry.sock` | the namespace's management API and registry |

A unix socket's path holds at most 107 bytes, and with the longest names a run's socket directory
alone takes 167. So a socket there is bound and reached through the directory's file descriptor, as
`/proc/self/fd/<descriptor>/<socket>`, and never by its full path.

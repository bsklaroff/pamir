<!-- This file is generated. DO NOT EDIT -->

# Relay API schema

The calls and messages of the relay API, generated from the comments in its schema.
[Relay API](relay-api.md) describes how pamird and the relay use them.

## pamir.relay

<a id="pamir.relay.RelayService"></a>

### RelayService

The service that the relay serves to pamird.

<a id="pamir.relay.RelayService.GetRelay"></a>

#### GetRelay

Returns which build the relay is. pamird calls it first, and goes no
further with a relay whose schema of this API differs from its own.

- Request: [`GetRelayRequest`](#pamir.relay.GetRelayRequest)
- Response: [`GetRelayResponse`](#pamir.relay.GetRelayResponse)

<a id="pamir.relay.RelayService.Sync"></a>

#### Sync

Keeps the relay in step with pamird, on one stream in each direction that
stays open while the two are connected. pamird sends everything the relay
should hold, and the relay sends the status of everything it holds. Each
side first sends everything, ends that with `Complete`, and then sends
each change as it happens.

- Request: a stream of [`SyncRequest`](#pamir.relay.SyncRequest)
- Response: a stream of [`SyncResponse`](#pamir.relay.SyncResponse)

<a id="pamir.relay.GetRelayRequest"></a>

### GetRelayRequest

The request for `GetRelay`.

| Field | Type | Description |
|---|---|---|
| `release` | `string` | The release of pamird that calls. |
| `schema_hash` | `bytes` | The SHA-256 hash of the schema of this API that pamird was built with, 32 bytes. |

<a id="pamir.relay.GetRelayResponse"></a>

### GetRelayResponse

The response to `GetRelay`.

| Field | Type | Description |
|---|---|---|
| `release` | `string` | The release that the relay is. |
| `schema_hash` | `bytes` | The SHA-256 hash of the schema of this API that the relay was built with, 32 bytes. |

<a id="pamir.relay.SyncRequest"></a>

### SyncRequest

One message from pamird on `Sync`.

| Field | Type | Description |
|---|---|---|
| `machine` | [`Machine`](#pamir.relay.Machine) | One of `statement`. The host's published ports, and the relay's limits. |
| `namespace` | [`Namespace`](#pamir.relay.Namespace) | One of `statement`. A namespace. |
| `pod` | [`Pod`](#pamir.relay.Pod) | One of `statement`. A pod's current run. The relay takes a run number that it does not hold under the pod's name as that pod removed and a new one added. It takes the run it holds, with anything else in it changed, the same way. |
| `complete` | [`Complete`](#pamir.relay.Complete) | One of `statement`. The end of pamird's list at a full sync. The relay takes the list as one change, and then removes every pod and every namespace that the list did not name. |
| `namespace_removed` | [`NamespaceRemoved`](#pamir.relay.NamespaceRemoved) | One of `statement`. A namespace that the relay should remove. |
| `pod_removed` | [`PodRemoved`](#pamir.relay.PodRemoved) | One of `statement`. A pod that the relay should remove, since its run ended. |

`statement`: A thing that the relay should hold, or the removal of one.

<a id="pamir.relay.Complete"></a>

### Complete

The end of what one side sends at a full sync. Each side sends it once on
`Sync`, after it has sent everything it holds.

<a id="pamir.relay.Machine"></a>

### Machine

The host's published ports, and the relay's limits. pamird always sends one.

| Field | Type | Description |
|---|---|---|
| `generation` | `uint64` | The generation of the config that this was worked out from, 0 for the defaults. The relay's answer names it, so that pamird never takes the answer to one config for the answer to another. |
| `published_ports` | repeated [`PublishedPort`](#pamir.relay.PublishedPort) | The host's published ports. No two have the same address and port. |
| `connection_limits` | [`ConnectionLimits`](#pamir.relay.ConnectionLimits) | The most the relay carries. It is always set. |
| `output_limits` | [`OutputLimits`](#pamir.relay.OutputLimits) | The limits on what a container prints. It is always set. |

<a id="pamir.relay.PublishedPort"></a>

### PublishedPort

A port on the host that the relay binds, and where each connection to it
leads.

| Field | Type | Description |
|---|---|---|
| `address` | `string` | The IPv4 address on the host. |
| `port` | `uint32` | The port on the host. |
| `namespace` | `string` | The namespace that holds the port's destination. |
| `pod_listener` | [`PodListener`](#pamir.relay.PodListener) | One of `to`. A listener of a pod in the namespace. |
| `registry` | [`NamespaceRegistry`](#pamir.relay.NamespaceRegistry) | One of `to`. The namespace's registry. |

`to`: The destination of a connection to the port. It is never a management
API, since a port on the host answers every process there.

<a id="pamir.relay.NamespaceRegistry"></a>

### NamespaceRegistry

A namespace's registry, as the destination of a published port.

<a id="pamir.relay.ConnectionLimits"></a>

### ConnectionLimits

The most the relay carries. Each limit is always set.

| Field | Type | Description |
|---|---|---|
| `connections` | optional `uint32` | The most connections in all. |
| `tenant_connections` | optional `uint32` | The most connections of all tenant pods together. |
| `published_port_connections` | optional `uint32` | The most connections to one published port whose address is not a loopback address. |
| `pipes` | optional `uint32` | The most pipes that may hold bytes at once. Past it, the relay buffers in its own memory. |

<a id="pamir.relay.OutputLimits"></a>

### OutputLimits

The limits on what a container prints. Each limit is always set.

| Field | Type | Description |
|---|---|---|
| `rate_bytes` | optional `uint64` | The most bytes a container may print each second. Past it, the container waits. |
| `size_bytes` | optional `uint64` | The bytes of a container's output that are kept. |

<a id="pamir.relay.Namespace"></a>

### Namespace

Who may open a namespace's own sockets, and what holds for its pods.

| Field | Type | Description |
|---|---|---|
| `namespace` | `string` | The namespace's name. |
| `api_callers` | repeated [`Caller`](#pamir.relay.Caller) | The pods that may open the namespace's management API. The namespace `system` has none. |
| `registry_callers` | repeated [`Caller`](#pamir.relay.Caller) | The pods that may open the namespace's registry. |
| `resolvers` | repeated `string` | The addresses of the DNS resolvers of the namespace's `internet` pods, in the order to try. If it is empty, the host's resolvers are used. |
| `pod_connection_limit` | optional `uint32` | The most connections that one tenant pod of the namespace may hold open. It is always set. |

<a id="pamir.relay.Caller"></a>

### Caller

An entry of a list of callers. It admits one pod by its name, or every pod
that carries a set of labels. Whoever makes a pod chooses its name and its
labels, so an entry also says which kind of pod it admits.

| Field | Type | Description |
|---|---|---|
| `manager` | [`Manager`](#pamir.relay.Manager) | The kind of pod. |
| `pod` | `string` | One of `who`. The pod with this name. |
| `labels` | [`LabelSet`](#pamir.relay.LabelSet) | One of `who`. Every pod that carries all of these labels. |

`who`: The pods of that kind.

<a id="pamir.relay.LabelSet"></a>

### LabelSet

A set of labels. It is never empty.

| Field | Type | Description |
|---|---|---|
| `labels` | map&lt;`string`, `string`&gt; | The labels, by key. |

<a id="pamir.relay.Pod"></a>

### Pod

What the relay needs to carry the connections of one run of a pod.

| Field | Type | Description |
|---|---|---|
| `namespace` | `string` | The pod's namespace. |
| `name` | `string` | The pod's name. |
| `run_number` | `uint64` | The number of the run. No two runs on a machine share one, even under a reused name. |
| `manager` | [`Manager`](#pamir.relay.Manager) | The kind of pod. |
| `labels` | map&lt;`string`, `string`&gt; | The pod's labels, by key. |
| `netshim_wire_format` | optional `uint32` | The version of the wire format that the pod's netshim speaks. It is unset for a pod with no netshim, which has no sockets. |
| `egress_proxy` | [`PodListener`](#pamir.relay.PodListener) | The listener that receives the pod's outbound connections, under transparent egress. |
| `listeners` | repeated [`Listener`](#pamir.relay.Listener) | The sockets that the pod serves. No two of these and of the upstreams have the same name. |
| `upstreams` | repeated [`Upstream`](#pamir.relay.Upstream) | The sockets that the pod opens elsewhere. |
| `containers` | repeated `string` | The names of the pod's containers, without netshim. The relay reads the output of each, and of netshim. |
| `address` | optional `string` | The IPv4 address of an `internet` pod. The relay tells by it which pod sent a DNS query. It is unset for any other pod. |

<a id="pamir.relay.PodListener"></a>

### PodListener

A listener of one pod, in the namespace of what names it.

| Field | Type | Description |
|---|---|---|
| `pod` | `string` | The pod's name. |
| `listener` | `string` | The listener's name. |

<a id="pamir.relay.Listener"></a>

### Listener

A socket that a pod serves.

| Field | Type | Description |
|---|---|---|
| `name` | `string` | The listener's name. |
| `form` | [`ListenerForm`](#pamir.relay.ListenerForm) | Its form. |
| `callers` | repeated [`Caller`](#pamir.relay.Caller) | The pods of the namespace that may open it. |

<a id="pamir.relay.Upstream"></a>

### Upstream

A socket that a pod opens elsewhere.

| Field | Type | Description |
|---|---|---|
| `name` | `string` | The upstream's name. |
| `pod_listener` | [`PodListener`](#pamir.relay.PodListener) | One of `to`. One pod's listener. |
| `listeners_named` | `string` | One of `to`. The listener of this name in every pod of the namespace that lists this pod as a caller. |
| `namespace_socket` | [`NamespaceSocket`](#pamir.relay.NamespaceSocket) | One of `to`. One of the namespace's own sockets. |

`to`: The destination of the upstream's connections.

<a id="pamir.relay.NamespaceRemoved"></a>

### NamespaceRemoved

A namespace that the relay should remove.

| Field | Type | Description |
|---|---|---|
| `namespace` | `string` | The namespace's name. |

<a id="pamir.relay.PodRemoved"></a>

### PodRemoved

A pod that the relay should remove.

| Field | Type | Description |
|---|---|---|
| `namespace` | `string` | The pod's namespace. |
| `name` | `string` | The pod's name. |

<a id="pamir.relay.SyncResponse"></a>

### SyncResponse

One message from the relay on `Sync`.

| Field | Type | Description |
|---|---|---|
| `run_status` | [`RunStatus`](#pamir.relay.RunStatus) | One of `statement`. The status of a run. |
| `machine_status` | [`MachineStatus`](#pamir.relay.MachineStatus) | One of `statement`. The answer to a `Machine`. |
| `complete` | [`Complete`](#pamir.relay.Complete) | One of `statement`. The end of the relay's statuses at a full sync. pamird then holds no status for a run that they did not name. |

`statement`: A status that the relay reports.

<a id="pamir.relay.RunStatus"></a>

### RunStatus

What the relay has done with a run. Each status of a run replaces the one
before. A relay that starts reports each run again from `applied`.

| Field | Type | Description |
|---|---|---|
| `run_number` | `uint64` | The number of the run. |
| `applied` | [`Applied`](#pamir.relay.Applied) | One of `state`. Everything the pod's message asks for is in place. |
| `netshim_ready` | [`NetshimReady`](#pamir.relay.NetshimReady) | One of `state`. The relay also holds a control connection to the pod's netshim. |
| `failed` | [`Failed`](#pamir.relay.Failed) | One of `state`. The relay could not apply the pod's message, or later stopped carrying for the run for good. |

`state`: The run's state.

<a id="pamir.relay.Applied"></a>

### Applied

The state of a run for which everything asked for is in place.

<a id="pamir.relay.NetshimReady"></a>

### NetshimReady

The state of a run whose netshim the relay also holds a control connection
to. The relay dials it only once the run is applied, so it says that too.

<a id="pamir.relay.Failed"></a>

### Failed

The state of a run that the relay does not carry for.

| Field | Type | Description |
|---|---|---|
| `reason` | `string` | The reason, as a sentence of 1 to 1,024 bytes of printable ASCII. |

<a id="pamir.relay.MachineStatus"></a>

### MachineStatus

The relay's answer to a `Machine`: the published ports it could not bind. A
port it does not name is bound.

| Field | Type | Description |
|---|---|---|
| `generation` | `uint64` | The generation of the `Machine` that this answers. |
| `unbound` | repeated [`UnboundPort`](#pamir.relay.UnboundPort) | The ports it could not bind. No two have the same address and port. |

<a id="pamir.relay.UnboundPort"></a>

### UnboundPort

A published port that the relay could not bind.

| Field | Type | Description |
|---|---|---|
| `address` | `string` | The port's IPv4 address. |
| `port` | `uint32` | The port. |
| `reason` | `string` | The reason, as a sentence of 1 to 1,024 bytes of printable ASCII. |

<a id="pamir.relay.Manager"></a>

### Manager

The kinds of pod, by who manages it.

| Name | Number | Description |
|---|---|---|
| `MANAGER_UNSPECIFIED` | 0 | No value was given. A reader refuses it. |
| `MANAGER_OPERATOR` | 1 | An operator pod, made through the admin socket. |
| `MANAGER_TENANT` | 2 | A tenant pod, held to its namespace's limits. |

<a id="pamir.relay.ListenerForm"></a>

### ListenerForm

The forms of a listener.

| Name | Number | Description |
|---|---|---|
| `LISTENER_FORM_UNSPECIFIED` | 0 | No value was given. A reader refuses it. |
| `LISTENER_FORM_PATH` | 1 | A socket file that the pod's program binds. Each connection to it starts with a stamp that names the caller. |
| `LISTENER_FORM_PORT` | 2 | A loopback port that the pod's program listens on. Its connections carry no stamp. |

<a id="pamir.relay.NamespaceSocket"></a>

### NamespaceSocket

The sockets of a namespace's own.

| Name | Number | Description |
|---|---|---|
| `NAMESPACE_SOCKET_UNSPECIFIED` | 0 | No value was given. A reader refuses it. |
| `NAMESPACE_SOCKET_API` | 1 | The namespace's management API. |
| `NAMESPACE_SOCKET_REGISTRY` | 2 | The namespace's registry. |

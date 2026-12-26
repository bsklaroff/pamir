<!-- This file is generated. DO NOT EDIT -->

# Registry API schema

The calls and messages of the registry API, generated from the comments in its schema.
[Registry API](registry-api.md) describes how pamird and the registry use them.

## pamir.registry

<a id="pamir.registry.RegistryService"></a>

### RegistryService

The service that the registry serves to pamird.

<a id="pamir.registry.RegistryService.GetRegistry"></a>

#### GetRegistry

Returns which build the registry is. pamird calls it first, and goes no
further with a registry whose schema of this API differs from its own.

- Request: [`GetRegistryRequest`](#pamir.registry.GetRegistryRequest)
- Response: [`GetRegistryResponse`](#pamir.registry.GetRegistryResponse)

<a id="pamir.registry.RegistryService.Sync"></a>

#### Sync

Keeps the registry in step with pamird, on one stream in each direction
that stays open while the two are connected. pamird first sends everything
the registry should hold, ends that with `Complete`, and then sends each
change as it happens. The registry has no status to report, and sends
`Complete` alone.

- Request: a stream of [`SyncRequest`](#pamir.registry.SyncRequest)
- Response: a stream of [`SyncResponse`](#pamir.registry.SyncResponse)

<a id="pamir.registry.GetRegistryRequest"></a>

### GetRegistryRequest

The request for `GetRegistry`.

| Field | Type | Description |
|---|---|---|
| `release` | `string` | The release of pamird that calls. |
| `schema_hash` | `bytes` | The SHA-256 hash of the schema of this API that pamird was built with, 32 bytes. |

<a id="pamir.registry.GetRegistryResponse"></a>

### GetRegistryResponse

The response to `GetRegistry`.

| Field | Type | Description |
|---|---|---|
| `release` | `string` | The release that the registry is. |
| `schema_hash` | `bytes` | The SHA-256 hash of the schema of this API that the registry was built with, 32 bytes. |

<a id="pamir.registry.SyncRequest"></a>

### SyncRequest

One message from pamird on `Sync`.

| Field | Type | Description |
|---|---|---|
| `machine` | [`Machine`](#pamir.registry.Machine) | One of `statement`. The machine's image store. |
| `namespace` | [`Namespace`](#pamir.registry.Namespace) | One of `statement`. A namespace whose registry is served. The registry looks again for what it needs to serve the namespace at each of these, also where nothing in it changed. |
| `complete` | [`Complete`](#pamir.registry.Complete) | One of `statement`. The end of pamird's list at a full sync, which always names the machine. The registry then serves no namespace that the list did not name. |
| `namespace_removed` | [`NamespaceRemoved`](#pamir.registry.NamespaceRemoved) | One of `statement`. A namespace that the registry should stop serving. |

`statement`: A thing that the registry should hold, or the removal of one.

<a id="pamir.registry.Complete"></a>

### Complete

The end of what one side sends at a full sync. Each side sends it once on
`Sync`, after it has sent everything it holds.

<a id="pamir.registry.Machine"></a>

### Machine

The machine's image store.

| Field | Type | Description |
|---|---|---|
| `reserve_bytes` | optional `uint64` | The free space that the image store keeps in reserve, in bytes. The registry refuses a push while less is free. It is always set. |
| `content_directory` | `string` | The directory in which containerd keeps its content. |
| `snapshots_directory` | `string` | The directory in which containerd keeps its snapshots. |

<a id="pamir.registry.Namespace"></a>

### Namespace

A namespace's registry.

| Field | Type | Description |
|---|---|---|
| `namespace` | `string` | The namespace's name. |
| `keys` | repeated [`Key`](#pamir.registry.Key) | The public keys that verify the namespace's tokens. If there is none, no token opens the registry. No two have the same id. |
| `limits` | [`Limits`](#pamir.registry.Limits) | The limits on what the registry stores. It is always set. |
| `id` | `string` | The namespace's id. If a namespace is removed and another is made with its name, the new one has another id. The registry then stops serving the old one before it serves the new one. The namespace's socket directory may be a new one, or may still hold the old one's socket. |

<a id="pamir.registry.Key"></a>

### Key

A public key that verifies tokens.

| Field | Type | Description |
|---|---|---|
| `id` | `string` | The id by which a token names the key that signed it. |
| `public_key` | `string` | The public key. |

<a id="pamir.registry.Limits"></a>

### Limits

The limits on what a namespace's registry stores. A limit that is unset does
not limit anything.

| Field | Type | Description |
|---|---|---|
| `push_bytes` | optional `uint64` | The largest single push, in bytes. |
| `repository_bytes` | optional `uint64` | The most one repository may hold, in bytes. |
| `namespace_bytes` | optional `uint64` | The most all of the namespace's repositories may hold together, in bytes. |

<a id="pamir.registry.NamespaceRemoved"></a>

### NamespaceRemoved

A namespace that the registry should stop serving.

| Field | Type | Description |
|---|---|---|
| `namespace` | `string` | The namespace's name. |

<a id="pamir.registry.SyncResponse"></a>

### SyncResponse

One message from the registry on `Sync`.

| Field | Type | Description |
|---|---|---|
| `complete` | [`Complete`](#pamir.registry.Complete) | One of `statement`. The end of the registry's side of a full sync. |

`statement`: What the registry reports.

<!-- This file is generated. DO NOT EDIT -->

# Worker API schema

The calls and messages of the worker API, generated from the comments in its schema.
[Worker API](worker-api.md) describes how the two roles use them. The records that they carry are in
[Records schema](records-schema.md).

## pamir.worker

<a id="pamir.worker.WorkerService"></a>

### WorkerService

The service that a worker serves to the control role.

<a id="pamir.worker.WorkerService.GetWorker"></a>

#### GetWorker

Returns the worker's versions and what its host has. The control role
calls it first, and goes no further with a worker whose schema of this API
differs from its own.

- Request: [`GetWorkerRequest`](#pamir.worker.GetWorkerRequest)
- Response: [`GetWorkerResponse`](#pamir.worker.GetWorkerResponse)

<a id="pamir.worker.WorkerService.Sync"></a>

#### Sync

Keeps a worker in step with the control role, on one stream in each
direction that stays open while the two are connected. The control role
sends every record the worker should hold, and the worker sends the
status of everything it has. Each side first sends everything, ends that
with `Complete`, and then sends each change as it happens.

- Request: a stream of [`SyncRequest`](#pamir.worker.SyncRequest)
- Response: a stream of [`SyncResponse`](#pamir.worker.SyncResponse)

<a id="pamir.worker.WorkerService.ListPodRuns"></a>

#### ListPodRuns

Lists the runs that the worker keeps for one pod, with each run's spec.

- Request: [`ListPodRunsRequest`](#pamir.worker.ListPodRunsRequest)
- Response: a stream of [`ListPodRunsResponse`](#pamir.worker.ListPodRunsResponse)

<a id="pamir.worker.GetWorkerRequest"></a>

### GetWorkerRequest

The request for `GetWorker`.

| Field | Type | Description |
|---|---|---|
| `release` | `string` | The release of pamird that the control role is. |
| `schema_hash` | `bytes` | The SHA-256 hash of the schema of this API that the control role was built with, 32 bytes. |

<a id="pamir.worker.GetWorkerResponse"></a>

### GetWorkerResponse

The response to `GetWorker`.

| Field | Type | Description |
|---|---|---|
| `release` | `string` | The release of pamird that the worker is. |
| `schema_hash` | `bytes` | The SHA-256 hash of the schema of this API that the worker was built with, 32 bytes. |
| `records_version` | `uint32` | The number of migrations that the worker's store has had. It is the version of every record the worker sends. |
| `netshim_wire_format` | `uint32` | The version of the wire format that the worker's netshim uses. |
| `enforces_runc_root_size` | `bool` | Whether the worker can enforce a size limit on the root filesystem of a runc container. |
| `memory_bytes` | `uint64` | The host's memory, in bytes. |
| `swap_bytes` | `uint64` | The host's swap, in bytes. |
| `content_directory` | `string` | The directory in which containerd keeps its content. |
| `snapshots_directory` | `string` | The directory in which containerd keeps its snapshots. |

<a id="pamir.worker.SyncRequest"></a>

### SyncRequest

One message from the control role on `Sync`.

| Field | Type | Description |
|---|---|---|
| `worker_config` | [`pamir.records.shared.WorkerConfig`](records-schema.md#pamir.records.shared.WorkerConfig) | One of `statement`. The worker's config. The worker stores it and applies it. |
| `namespace_config` | [`pamir.records.shared.NamespaceConfig`](records-schema.md#pamir.records.shared.NamespaceConfig) | One of `statement`. A namespace's config. The worker stores it and applies it. |
| `desired_pod` | [`DesiredPod`](#pamir.worker.DesiredPod) | One of `statement`. A pod the worker should have. |
| `complete` | [`Complete`](#pamir.worker.Complete) | One of `statement`. The end of the control role's list at a full sync. The worker then removes every pod and every namespace's config that the list did not name. |
| `namespace_removed` | [`NamespaceRemoved`](#pamir.worker.NamespaceRemoved) | One of `statement`. A namespace whose config the worker should remove. |
| `pod_removed` | [`PodRemoved`](#pamir.worker.PodRemoved) | One of `statement`. A pod the worker should remove. |

`statement`: A record that the worker should hold, or the removal of one.

<a id="pamir.worker.DesiredPod"></a>

### DesiredPod

A pod that a worker should have. The message says how the pod should be,
and not what to do. A worker that receives the same message twice starts
nothing the second time.

| Field | Type | Description |
|---|---|---|
| `pod` | [`pamir.records.shared.Pod`](records-schema.md#pamir.records.shared.Pod) | The control role's record of the pod: as its caller asked for it, with the id, the generation, and the desired state that Pamir sets. The worker stores it as its record of the pod. |
| `spec` | [`pamir.records.shared.PodSpec`](records-schema.md#pamir.records.shared.PodSpec) | The pod's current spec, with every default filled in. It is unset if the worker's last status of the pod names that spec, since the worker then holds it. |

<a id="pamir.worker.Complete"></a>

### Complete

The end of what one side sends at a full sync. Each side sends it once on
`Sync`, after it has sent everything it holds.

<a id="pamir.worker.NamespaceRemoved"></a>

### NamespaceRemoved

A namespace whose config a worker should remove.

| Field | Type | Description |
|---|---|---|
| `namespace` | `string` | The namespace's name. |

<a id="pamir.worker.PodRemoved"></a>

### PodRemoved

A pod that a worker should remove.

| Field | Type | Description |
|---|---|---|
| `pod_id` | `string` | The id of the pod. |

<a id="pamir.worker.SyncResponse"></a>

### SyncResponse

One message from a worker on `Sync`.

| Field | Type | Description |
|---|---|---|
| `worker_status` | [`pamir.records.shared.WorkerStatus`](records-schema.md#pamir.records.shared.WorkerStatus) | One of `statement`. The worker's own status, with the generation of the `WorkerConfig` it holds. |
| `namespace_status` | [`pamir.records.shared.NamespaceStatus`](records-schema.md#pamir.records.shared.NamespaceStatus) | One of `statement`. The status of a namespace's config, with the generation the worker holds. |
| `pod_status` | [`pamir.records.shared.PodStatus`](records-schema.md#pamir.records.shared.PodStatus) | One of `statement`. The status of a pod. |
| `complete` | [`Complete`](#pamir.worker.Complete) | One of `statement`. The end of the worker's statuses at a full sync. |
| `pod_gone` | [`PodGone`](#pamir.worker.PodGone) | One of `statement`. A pod that the worker has finished removing. |

`statement`: A status that the worker reports, or a notice about one pod.

<a id="pamir.worker.PodGone"></a>

### PodGone

A pod that a worker has finished removing.

| Field | Type | Description |
|---|---|---|
| `pod_id` | `string` | The id of the pod. |

<a id="pamir.worker.ListPodRunsRequest"></a>

### ListPodRunsRequest

The request for `ListPodRuns`.

| Field | Type | Description |
|---|---|---|
| `pod_id` | `string` | The id of the pod. |

<a id="pamir.worker.ListPodRunsResponse"></a>

### ListPodRunsResponse

One message in the response to `ListPodRuns`.

| Field | Type | Description |
|---|---|---|
| `pod_spec` | [`pamir.records.shared.PodSpec`](records-schema.md#pamir.records.shared.PodSpec) | One of `record`. A spec, with every default filled in. The worker sends each spec once, before the runs that use it. |
| `pod_run` | [`pamir.records.shared.PodRun`](records-schema.md#pamir.records.shared.PodRun) | One of `record`. A run. |

`record`: A record the worker keeps for the pod.

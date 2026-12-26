<!-- This file is generated. DO NOT EDIT -->

# Records schema

The messages of pamird's records, generated from the comments in their schema.
[Records](records.md) describes how each role stores them.

## pamir.records.control

<a id="pamir.records.control.Record"></a>

### Record

Every kind of record the control role stores. Each field is one kind: the
field's name is the kind's name, and its type is the message that holds a
record of the kind. To add a kind, add a field under a new number. To
remove one, reserve its number and its name.

| Field | Type | Description |
|---|---|---|
| `namespace` | [`Namespace`](#pamir.records.control.Namespace) | A namespace's section of Pamir's config. Its key is the namespace's name. |
| `worker_config` | [`pamir.records.shared.WorkerConfig`](#pamir.records.shared.WorkerConfig) | The part of Pamir's config that belongs to no single namespace, as the admin socket sent it. There is one, and its key is `worker`. |
| `pod` | [`pamir.records.shared.Pod`](#pamir.records.shared.Pod) | A pod as its caller requested it, without its spec. Its key is `<namespace>.<name>`. |
| `pod_spec` | [`pamir.records.shared.PodSpec`](#pamir.records.shared.PodSpec) | A pod's current spec, with every default filled in. The control role fills it in when it accepts the spec. Its key is the spec's id. |
| `pod_status` | [`pamir.records.shared.PodStatus`](#pamir.records.shared.PodStatus) | The last status the worker reported for a pod. Its key is the pod's id. |
| `worker_status` | [`pamir.records.shared.WorkerStatus`](#pamir.records.shared.WorkerStatus) | The last status the worker reported for itself. There is one, and its key is `worker`. |
| `namespace_status` | [`pamir.records.shared.NamespaceStatus`](#pamir.records.shared.NamespaceStatus) | The last status a worker reported for a namespace's config. Its key is the namespace's name. |

<a id="pamir.records.control.Namespace"></a>

### Namespace

A namespace's section of Pamir's config. It holds the part that is sent to
workers, and the settings that only the control role uses.

| Field | Type | Description |
|---|---|---|
| `namespace_config` | [`pamir.records.shared.NamespaceConfig`](#pamir.records.shared.NamespaceConfig) | The part of the namespace's config that is sent to workers, as the admin socket sent it. It holds the namespace's name, id, and generation. |
| `tenant_limits` | [`TenantLimits`](#pamir.records.control.TenantLimits) | The limits that the control role checks a tenant pod's spec against. |
| `host_group` | `string` | The host group that may open the namespace's socket on the host. If it is empty, the namespace has no socket on the host. |
| `registry_keys` | repeated [`RegistryKey`](#pamir.records.control.RegistryKey) | The public keys that verify the tokens for the namespace's registry. |
| `registry_limits` | [`RegistryLimits`](#pamir.records.control.RegistryLimits) | The limits on what the namespace's registry stores. |

<a id="pamir.records.control.TenantLimits"></a>

### TenantLimits

The limits on a namespace's tenant pods. The control role refuses a tenant
pod's spec that exceeds one. A size limit that is unset does not limit
anything, and neither does a root size limit of 0. The limits on memory,
swap, and root size are also the defaults for a pod that gives none. Two more
tenant limits, the host path prefixes and the connection limit, are in the
namespace's `NamespaceConfig`, because workers are sent them too.

| Field | Type | Description |
|---|---|---|
| `runtimes` | repeated `string` | The containerd runtime handlers that a tenant pod may use. |
| `network_modes` | repeated [`pamir.records.shared.NetworkMode`](#pamir.records.shared.NetworkMode) | The networks that a tenant pod may use. |
| `capabilities` | repeated `string` | The Linux capabilities that a container of a tenant pod may add. |
| `gvisor_root_size_bytes` | optional `uint64` | The largest root filesystem a container may have under gVisor, in bytes. |
| `runc_root_size_bytes` | optional `uint64` | The largest root filesystem a container may have under runc, in bytes. |
| `scratch_size_bytes` | optional `uint64` | The largest scratch mount a container may have, in bytes. |
| `memory_bytes` | optional `uint64` | The most memory a tenant pod may have, in bytes. A limit of 0 is refused. |
| `swap_bytes` | optional `uint64` | The most swap a tenant pod may have, in bytes. |

<a id="pamir.records.control.RegistryKey"></a>

### RegistryKey

A public key that verifies the tokens for a namespace's registry.

| Field | Type | Description |
|---|---|---|
| `id` | `string` | The key's id. A token names the key that signed it by this id. |
| `public_key` | `string` | The public key. |

<a id="pamir.records.control.RegistryLimits"></a>

### RegistryLimits

The limits on what a namespace's registry stores. A limit that is unset
does not limit anything.

| Field | Type | Description |
|---|---|---|
| `push_bytes` | optional `uint64` | The largest single push, in bytes. |
| `repository_bytes` | optional `uint64` | The most one repository may hold, in bytes. |
| `namespace_bytes` | optional `uint64` | The most all of the namespace's repositories may hold together, in bytes. |

## pamir.records.shared

<a id="pamir.records.shared.NamespaceConfig"></a>

### NamespaceConfig

The part of a namespace's config that a worker needs. A worker stores it
as a record, and the control role stores it inside the namespace's record.
The control role stores it as the admin socket sent it, and leaves unset
any field that was left unset. Before it sends the config to a worker, it
fills in every default.

| Field | Type | Description |
|---|---|---|
| `namespace` | `string` | The namespace's name. |
| `id` | `string` | The namespace's id, a UUID that the control role generates when it creates the namespace. It tells this namespace apart from an earlier namespace with the same name. Pamir sets it, and refuses a config in which a caller set it. |
| `generation` | `uint64` | The config's generation, which starts at 1 and rises each time the config changes, to above any that a worker reported. A worker reports the generation it holds. Pamir sets it, and refuses a config in which a caller set it. |
| `api_callers` | repeated [`Caller`](#pamir.records.shared.Caller) | The pods that may connect to the namespace's management API. |
| `registry_callers` | repeated [`Caller`](#pamir.records.shared.Caller) | The pods that may connect to the namespace's registry. |
| `resolvers` | repeated `string` | The DNS resolvers that the namespace's `internet` pods use. If it is empty, they use the host's resolvers. |
| `pod_connection_limit` | optional `uint32` | The most connections the relay carries at once for one of the namespace's tenant pods. It defaults to 1,024. |
| `ended_run_retention` | `google.protobuf.Duration` | The length of time a worker keeps a run after the run ends. The control role keeps a pod whose restart policy is `RESTART_POLICY_NEVER` for the same time after it ends. It defaults to one hour. |
| `host_path_prefixes` | repeated `string` | The host directories beneath which the namespace's tenant pods may mount host paths. The filesystem of each one must be mounted `nosuid` and `nodev`. |
| `workload_user` | [`WorkloadUser`](#pamir.records.shared.WorkloadUser) | The host user that the namespace's workloads run as. A worker applies it to each run it starts. If it is unset, every id in a pod maps into the namespace's block of host ids. It does not apply to a pod that sets `host_users`. |

<a id="pamir.records.shared.WorkerConfig"></a>

### WorkerConfig

The part of Pamir's config that a worker needs and that belongs to no
single namespace. Both roles store it as a record. The control role stores
it as the admin socket sent it, and leaves unset any field that was left
unset. Before it sends the config to a worker, it fills in every default.

| Field | Type | Description |
|---|---|---|
| `generation` | `uint64` | The config's generation, which rises each time the config changes, to above any that a worker reported. A worker reports the generation it holds. Pamir sets it, and refuses a config in which a caller set it. |
| `openings` | repeated [`Opening`](#pamir.records.shared.Opening) | The destinations that the netwall lets pods reach. No two openings have the same name. |
| `denied_destinations` | repeated `string` | Destinations that the netwall blocks, in addition to its built-in list. |
| `disable_forward_rule` | `bool` | Whether Pamir leaves out its rule that stops the host from forwarding packets between its other networks. Pamir adds that rule only on a host where pamird turned on IPv4 forwarding itself. |
| `published_ports` | repeated [`PublishedPort`](#pamir.records.shared.PublishedPort) | The ports on the host that lead to a pod or to a registry. No two published ports have the same address and port. |
| `relay_limits` | [`RelayLimits`](#pamir.records.shared.RelayLimits) | The relay's limits. |
| `output_bytes_per_second` | optional `uint64` | The most output a container may write each second, in bytes. It defaults to 1 MiB. |
| `output_size_bytes` | optional `uint64` | The amount of a container's output that is kept, in bytes. It defaults to 10 MB. |
| `store_reserve_bytes` | optional `uint64` | The free space that the image store keeps in reserve, in bytes. It defaults to 5 GB. |
| `pod_directory_size_bytes` | optional `uint64` | The size of a pod's shared directory, `/run/pod`, in bytes. A worker applies it to each run it starts. It defaults to 16 MiB. A size of 0 is refused. |
| `lookup_name_limit` | optional `uint32` | The largest number of hostnames for which a pod's netshim holds an address. A worker applies it to each run it starts. It defaults to 131,072. |

<a id="pamir.records.shared.PublishedPort"></a>

### PublishedPort

A port on the host that leads to a socket in a namespace.

| Field | Type | Description |
|---|---|---|
| `address` | `string` | The host address on which the relay listens. |
| `port` | `uint32` | The host port on which the relay listens. |
| `namespace` | `string` | The namespace that holds the port's destination. |
| `pod_listener` | [`PodListener`](#pamir.records.shared.PodListener) | One of `to`. A listener of a pod in the namespace. |
| `registry` | [`NamespaceRegistry`](#pamir.records.shared.NamespaceRegistry) | One of `to`. The namespace's registry. |

`to`: The destination of a connection to the port.

<a id="pamir.records.shared.NamespaceRegistry"></a>

### NamespaceRegistry

A namespace's registry, as the destination of a published port.

<a id="pamir.records.shared.Opening"></a>

### Opening

A destination that the netwall lets some pods reach.

| Field | Type | Description |
|---|---|---|
| `name` | `string` | The opening's name. |
| `operator_pod` | [`PodReference`](#pamir.records.shared.PodReference) | One of `serves`. One operator pod. |
| `namespace` | `string` | One of `serves`. Every `internet` pod in the namespace with this name. |
| `every_pod` | [`EveryPod`](#pamir.records.shared.EveryPod) | One of `serves`. Every `internet` pod. |
| `destination` | `string` | The address or the prefix that is opened. |
| `port` | `uint32` | The TCP port that is opened. |

`serves`: The pods that may reach the destination.

<a id="pamir.records.shared.PodReference"></a>

### PodReference

A reference to a pod by its namespace and its name.

| Field | Type | Description |
|---|---|---|
| `namespace` | `string` | The pod's namespace. |
| `name` | `string` | The pod's name. |

<a id="pamir.records.shared.EveryPod"></a>

### EveryPod

Every `internet` pod, as the pods an opening serves.

<a id="pamir.records.shared.RelayLimits"></a>

### RelayLimits

The relay's limits. The control role fills in Pamir's default for each
limit that is unset.

| Field | Type | Description |
|---|---|---|
| `connections` | optional `uint32` | The most connections the relay carries at once. |
| `tenant_connections` | optional `uint32` | The most connections the relay carries at once for all tenant pods together. |
| `published_port_connections` | optional `uint32` | The most connections the relay carries at once for one published port whose address is not a loopback address. |
| `pipes` | optional `uint32` | The most pipes that may hold buffered bytes at once. |

<a id="pamir.records.shared.WorkloadUser"></a>

### WorkloadUser

The user that a namespace's workloads run as. The uid and the gid inside a
pod map to a uid and a gid on the host, so that files in a mounted host
directory have the same owner on both sides. Every other id in a pod maps
into the namespace's block of host ids. The host ids must therefore be
outside each worker's range of host ids, and a worker reports a problem in
the namespace's status if they are not.

| Field | Type | Description |
|---|---|---|
| `uid` | optional `uint32` | The user id inside a pod. A config must set it, since an id of 0 is root. |
| `gid` | optional `uint32` | The group id inside a pod. A config must set it, since an id of 0 is root's group. |
| `host_uid` | `uint32` | The user id on the host. It is the owner of the host directories that the namespace's pods mount. The control role refuses a value of 0, so a namespace's workloads never run as the host's root. |
| `host_gid` | `uint32` | The group id on the host. The control role refuses a value of 0. |

<a id="pamir.records.shared.Pod"></a>

### Pod

A pod as its caller requested it, without its spec. Both roles store it
as a record. The control role creates it and sends it to the pod's
worker, and the worker stores the copy it was sent.

| Field | Type | Description |
|---|---|---|
| `namespace` | `string` | The pod's namespace. |
| `name` | `string` | The pod's name, chosen by the caller that started it. It is unique in the namespace for as long as the pod exists. |
| `id` | `string` | The pod's id, a UUID that the control role generates when it creates the pod. It tells this pod apart from an earlier pod with the same name. |
| `manager` | [`Manager`](#pamir.records.shared.Manager) | Whether the pod is an operator pod or a tenant pod. It is set by the socket the pod was started through, and never changes. |
| `generation` | `uint64` | The pod's generation, which starts at 1 and rises with each restart that a caller requests. If a worker reports a higher generation, it rises above that one. A worker acts on each generation once, so a request that arrives twice starts one run. |
| `spec_id` | `string` | The id of the pod's current spec. |
| `desired_state` | [`DesiredState`](#pamir.records.shared.DesiredState) | Whether the pod should be running. A stop sets it to stopped, and a restart sets it back to running. |
| `created_at` | `google.protobuf.Timestamp` | The time the control role created the pod. |

<a id="pamir.records.shared.PodRun"></a>

### PodRun

One run of a pod: its containers started together, from start to exit. A
worker stores every run as a record. The control role keeps only the
latest run of each pod, inside the pod's status. A run belongs to its pod,
and is removed when the pod is.

| Field | Type | Description |
|---|---|---|
| `number` | `uint64` | The run's number. A worker takes it from a counter for the whole worker, so no two runs on a worker share a number, and a later run of a pod has a higher number. |
| `pod_id` | `string` | The id of the run's pod. |
| `generation` | `uint64` | The pod's generation when the run started. |
| `spec_id` | `string` | The id of the run's spec. |
| `state` | [`PodRunState`](#pamir.records.shared.PodRunState) | The run's state. |
| `began_at` | `google.protobuf.Timestamp` | The time the run was created, before any of its containers started. |
| `running_at` | `google.protobuf.Timestamp` | The time all of the caller's containers were running. |
| `ended_at` | `google.protobuf.Timestamp` | The time the run ended. |
| `end_reason` | `string` | The reason the run ended, as one word, such as `stopped`, `replaced`, or `no-ids`. It is empty until the run ends. New reasons may be added, so a reader passes on a word it does not recognize. |
| `end_message` | `string` | A sentence that explains the end reason in more detail, such as the error that the relay or containerd reported. |
| `netshim_wire_format` | optional `uint32` | The version of the wire format that the run's netshim uses. It is unset for a pod that has no netshim. |
| `address` | [`AddressPair`](#pamir.records.shared.AddressPair) | The pair of addresses the run holds, for a pod on the `internet` network. It is unset once the pair has been released. |
| `containers` | repeated [`PodRunContainer`](#pamir.records.shared.PodRunContainer) | The run's containers, including netshim. |
| `id_block` | optional `uint32` | The number of the block of host ids that the run's ids map into. It is the block that the run's namespace held when the run began. It is unset for a pod that sets `host_users`. |

<a id="pamir.records.shared.AddressPair"></a>

### AddressPair

The pair of addresses that a run of an `internet` pod holds.

| Field | Type | Description |
|---|---|---|
| `block` | `uint32` | The number of the pair's address block. |
| `pair` | `uint32` | The pair's position in that block. |

<a id="pamir.records.shared.PodRunContainer"></a>

### PodRunContainer

The state of one container in a run.

| Field | Type | Description |
|---|---|---|
| `name` | `string` | The container's name. Pamir's own container is named `netshim`. |
| `state` | [`PodRunContainerState`](#pamir.records.shared.PodRunContainerState) | The container's state. |
| `starts` | `uint32` | The number of times the container has been started in this run. It is 1 for most containers. Under runc, Pamir restarts a netshim that exits, so the count for netshim can be higher. |
| `started_at` | `google.protobuf.Timestamp` | The time the container last started. |
| `exited_at` | `google.protobuf.Timestamp` | The time the container exited. A container that was running when its run ended has the time the run ended. |
| `exit_status` | optional `uint32` | The container's exit status. It is unset until the container exits, and stays unset for a container whose exit the worker did not see, such as one that a restart of the machine ended. |
| `out_of_memory` | `bool` | Whether the kernel killed the container because its pod ran out of memory. |
| `project_id` | optional `uint32` | The filesystem project id that limits the size of the container's root filesystem. It is set only for a runc container that has a size limit. |

<a id="pamir.records.shared.PodSpec"></a>

### PodSpec

A pod's spec: what the pod consists of, and how it runs. The control role
fills in every default when it accepts a spec, and both roles store the spec
filled in, as a record. A restart with a new spec creates a new record. The
control role then removes the record of the spec before it, and the worker
keeps that record for as long as it keeps a run that ran the spec. A spec
belongs to its pod, and is removed when the pod is.

| Field | Type | Description |
|---|---|---|
| `id` | `string` | The spec's id, a UUID that the control role generates when it stores the spec. A pod and a run each refer to their spec by this id. Pamir sets it, and refuses a spec in which a caller set it. |
| `pod_id` | `string` | The id of the spec's pod. Pamir sets it, and refuses a spec in which a caller set it. |
| `labels` | map&lt;`string`, `string`&gt; | The pod's labels. A caller list can admit pods by their labels. |
| `runtime` | `string` | The name of the containerd runtime handler that runs the pod. |
| `network` | [`NetworkMode`](#pamir.records.shared.NetworkMode) | The pod's network. It defaults to none. |
| `egress_proxy` | [`PodListener`](#pamir.records.shared.PodListener) | The listener that receives every TCP connection the pod's containers open. It is unset for a pod that has no egress proxy. |
| `listeners` | repeated [`Listener`](#pamir.records.shared.Listener) | The sockets the pod serves to other pods. |
| `upstreams` | repeated [`Upstream`](#pamir.records.shared.Upstream) | The pod's upstreams: the sockets through which its programs reach other pods and the namespace's own sockets. |
| `containers` | repeated [`Container`](#pamir.records.shared.Container) | The pod's containers. A spec has at least one. Pamir adds netshim itself, so netshim is not listed here. |
| `resources` | [`PodResources`](#pamir.records.shared.PodResources) | The pod's resource limits. |
| `restart` | [`RestartPolicy`](#pamir.records.shared.RestartPolicy) | Whether Pamir restarts the pod by itself. A spec must set it. |
| `auto_remove` | `bool` | Whether Pamir removes the pod when it ends. The pod's records, its output, and its name are then released as soon as its run ends. It is refused for a pod that restarts by itself, which has no such end. |
| `stop_grace_period` | `google.protobuf.Duration` | The time a container has to exit after Pamir sends it SIGTERM, before Pamir kills it. It defaults to ten seconds. |
| `host_users` | `bool` | Whether the pod runs without a user namespace. Each id in the pod is then the same id on the host, so root in the pod is root on the host. Only an operator pod may set it. |
| `host_pid` | `bool` | Whether the pod's containers share the host's process namespace. Only an operator pod may set it. |

<a id="pamir.records.shared.PodResources"></a>

### PodResources

A pod's resource limits.

| Field | Type | Description |
|---|---|---|
| `memory_limit_bytes` | optional `uint64` | The most memory the pod may use, in bytes. The kernel kills the whole pod when it uses more. It defaults to the namespace's memory limit. A limit of 0 is refused. |
| `swap_limit_bytes` | optional `uint64` | The most swap the pod may use, in bytes. A value of 0 allows no swap. It defaults to the namespace's swap limit. |
| `process_limit` | optional `uint64` | The most processes the pod may have. When the pod is at the limit, a fork fails and the pod keeps running. A limit of 0 is refused. |

<a id="pamir.records.shared.Container"></a>

### Container

One container of a pod.

| Field | Type | Description |
|---|---|---|
| `name` | `string` | The container's name. The name `netshim` is reserved. |
| `image` | `string` | The digest of the container's image. |
| `command` | repeated `string` | The command to run. If it is empty, the image's command is used. |
| `arguments` | repeated `string` | The command's arguments. If it is empty, the image's arguments are used. |
| `environment` | map&lt;`string`, `string`&gt; | Environment variables. Each is added to the image's variables, and replaces one with the same name. |
| `working_directory` | `string` | The command's working directory. If it is empty, the image's working directory is used. |
| `user` | [`ContainerUser`](#pamir.records.shared.ContainerUser) | The user and group the command runs as. If it is unset, the image's user is used. |
| `mounts` | repeated [`Mount`](#pamir.records.shared.Mount) | The host paths and scratch space mounted into the container. |
| `mounts_pod_directory` | `bool` | Whether the pod's shared directory, `/run/pod`, is mounted into the container. |
| `root_size_bytes` | optional `uint64` | The most the container may write to its root filesystem, outside its mounts, in bytes. It defaults to the namespace's limit for the pod's runtime. A size of 0 means no limit. A tenant pod may set 0 only if its namespace has no limit either. |
| `file_limit` | [`FileLimit`](#pamir.records.shared.FileLimit) | The container's limit on open files. It defaults to a soft limit of 1,024 and a hard limit of 524,288. |
| `added_capabilities` | repeated `string` | Linux capabilities that the container has in addition to the default set. |
| `privileged` | `bool` | Whether the container has every capability and every device. Only an operator pod may set it. |
| `seccomp_unconfined` | `bool` | Whether a runc container runs without Pamir's seccomp filter. Only an operator pod may set it. |
| `allow_privilege_escalation` | `bool` | Whether a program in the container can gain privileges, for example by running a setuid binary. Only an operator pod may set it. |

<a id="pamir.records.shared.ContainerUser"></a>

### ContainerUser

The user and group that a container's command runs as. Both are ids inside
the pod, not on the host.

| Field | Type | Description |
|---|---|---|
| `uid` | optional `uint32` | The user id. A spec must set it, since an id of 0 is root. |
| `gid` | optional `uint32` | The group id. A spec must set it, since an id of 0 is root's group. |

<a id="pamir.records.shared.FileLimit"></a>

### FileLimit

A container's limit on open files.

| Field | Type | Description |
|---|---|---|
| `soft` | `uint64` | The soft limit. A program can raise it as far as the hard limit. A limit of 0 is refused. |
| `hard` | `uint64` | The hard limit. |

<a id="pamir.records.shared.Mount"></a>

### Mount

One mount in a container.

| Field | Type | Description |
|---|---|---|
| `destination` | `string` | The path of the mount inside the container. |
| `read_only` | `bool` | Whether the mount is read-only in the container. |
| `host_path` | [`HostPath`](#pamir.records.shared.HostPath) | One of `source`. A directory on the host. |
| `scratch` | [`Scratch`](#pamir.records.shared.Scratch) | One of `source`. Empty scratch space of a fixed size. |

`source`: The source of the mount.

<a id="pamir.records.shared.HostPath"></a>

### HostPath

A directory on the host that is mounted into a container.

| Field | Type | Description |
|---|---|---|
| `path` | `string` | The directory's path on the host. |
| `propagation` | [`MountPropagation`](#pamir.records.shared.MountPropagation) | Whether a mount made later on one side appears on the other. |

<a id="pamir.records.shared.Scratch"></a>

### Scratch

Empty scratch space that is mounted into a container.

| Field | Type | Description |
|---|---|---|
| `size_bytes` | `uint64` | The size of the scratch space, in bytes. A size of 0 is refused. |

<a id="pamir.records.shared.Listener"></a>

### Listener

A socket that a pod serves to other pods, and the pods that may connect to
it.

| Field | Type | Description |
|---|---|---|
| `name` | `string` | The listener's name. |
| `path` | [`PathListener`](#pamir.records.shared.PathListener) | One of `form`. The program listens on a socket file in `/run/pod`. Each connection begins with a stamp that names the calling pod. |
| `port` | `uint32` | One of `form`. The program listens on this loopback port. netshim connects to the port for each connection, and no stamp is sent. |
| `callers` | repeated [`Caller`](#pamir.records.shared.Caller) | The pods that may connect to the listener. |

`form`: The way the pod's program accepts connections.

<a id="pamir.records.shared.PathListener"></a>

### PathListener

A listener that the pod's program serves on a socket file in `/run/pod`.

<a id="pamir.records.shared.Caller"></a>

### Caller

One entry in a caller list. A caller list names the pods that may connect
to a socket.

| Field | Type | Description |
|---|---|---|
| `manager` | [`Manager`](#pamir.records.shared.Manager) | Whether the entry admits operator pods or tenant pods. |
| `pod` | `string` | One of `who`. The one pod with this name. |
| `labels` | [`LabelSet`](#pamir.records.shared.LabelSet) | One of `who`. Every pod that has all of these labels. |

`who`: The pods of that kind that the entry admits.

<a id="pamir.records.shared.LabelSet"></a>

### LabelSet

A set of labels. A pod matches the set if it has every label in it.

| Field | Type | Description |
|---|---|---|
| `labels` | map&lt;`string`, `string`&gt; | The labels. The set has at least one. |

<a id="pamir.records.shared.Upstream"></a>

### Upstream

A socket through which a pod's programs reach another pod's listener, or
one of the namespace's own sockets.

| Field | Type | Description |
|---|---|---|
| `name` | `string` | The upstream's name. Its socket file or directory in `/run/pod` has the same name. |
| `pod_listener` | [`PodListener`](#pamir.records.shared.PodListener) | One of `to`. One listener of one pod. |
| `listeners_named` | `string` | One of `to`. Every listener with this name whose caller list admits the pod. |
| `namespace_socket` | [`NamespaceSocket`](#pamir.records.shared.NamespaceSocket) | One of `to`. The namespace's management API or its registry. |
| `file` | [`SocketFile`](#pamir.records.shared.SocketFile) | The owner and permissions of each socket file that netshim creates for the upstream. It defaults to root, and to the permissions 0600. |

`to`: The destination of a connection to the upstream.

<a id="pamir.records.shared.PodListener"></a>

### PodListener

A listener of a pod in the same namespace.

| Field | Type | Description |
|---|---|---|
| `pod` | `string` | The pod's name. |
| `listener` | `string` | The listener's name. |

<a id="pamir.records.shared.SocketFile"></a>

### SocketFile

The owner and permissions of an upstream's socket files. The ids are ids
inside the pod.

| Field | Type | Description |
|---|---|---|
| `uid` | `uint32` | The user id that owns each file. It defaults to root. |
| `gid` | `uint32` | The group id that owns each file. It defaults to root's group. |
| `mode` | optional `uint32` | The permission bits of each file. It defaults to 0600. A value of 0 is refused, since it lets no user but root connect. |

<a id="pamir.records.shared.DesiredState"></a>

### DesiredState

Whether a pod should be running.

| Name | Number | Description |
|---|---|---|
| `DESIRED_STATE_UNSPECIFIED` | 0 | No value was given. A record with this value is refused. |
| `DESIRED_STATE_RUNNING` | 1 | The pod should run, and is restarted as its restart policy says. |
| `DESIRED_STATE_STOPPED` | 2 | The pod should have no run in progress. |
| `DESIRED_STATE_REMOVED` | 3 | The pod is being removed. Each role stores this value from the time it is asked to remove the pod until the pod is gone. For the worker, the pod is gone once everything it had is taken down. For the control role, it is gone once the worker says so. The control role never sends this value. It sends the pod's removal instead. |

<a id="pamir.records.shared.PodRunState"></a>

### PodRunState

The state of a run.

| Name | Number | Description |
|---|---|---|
| `POD_RUN_STATE_UNSPECIFIED` | 0 | No value was given. A worker never stores it. |
| `POD_RUN_STATE_STARTING` | 1 | The run's record is stored, and its containers are not all running yet. |
| `POD_RUN_STATE_RUNNING` | 2 | All of the caller's containers are running. |
| `POD_RUN_STATE_ENDED` | 3 | The run has ended. |

<a id="pamir.records.shared.PodRunContainerState"></a>

### PodRunContainerState

The state of a container in a run.

| Name | Number | Description |
|---|---|---|
| `POD_RUN_CONTAINER_STATE_UNSPECIFIED` | 0 | No value was given. A worker never stores it. |
| `POD_RUN_CONTAINER_STATE_CREATED` | 1 | The container has been created and has not started. |
| `POD_RUN_CONTAINER_STATE_RUNNING` | 2 | The container is running. |
| `POD_RUN_CONTAINER_STATE_EXITED` | 3 | The container has exited. |

<a id="pamir.records.shared.NetworkMode"></a>

### NetworkMode

A pod's network.

| Name | Number | Description |
|---|---|---|
| `NETWORK_MODE_UNSPECIFIED` | 0 | No value was given. The control role fills it in as none. |
| `NETWORK_MODE_NONE` | 1 | The pod has a loopback interface and nothing else. |
| `NETWORK_MODE_INTERNET` | 2 | The pod has one interface to the internet, behind the netwall. |

<a id="pamir.records.shared.RestartPolicy"></a>

### RestartPolicy

Whether Pamir restarts a pod by itself.

| Name | Number | Description |
|---|---|---|
| `RESTART_POLICY_UNSPECIFIED` | 0 | No value was given. A spec with this value is refused. |
| `RESTART_POLICY_ALWAYS` | 1 | Pamir starts a new run whenever a container exits, and after the host reboots, unless the pod is stopped. |
| `RESTART_POLICY_NEVER` | 2 | Pamir starts one run for each start or restart that a caller requests. |

<a id="pamir.records.shared.Manager"></a>

### Manager

Whether a pod is an operator pod or a tenant pod.

| Name | Number | Description |
|---|---|---|
| `MANAGER_UNSPECIFIED` | 0 | No value was given. A record with this value is refused. |
| `MANAGER_OPERATOR` | 1 | An operator pod, started through the admin socket. It is not held to its namespace's limits, but it takes the limits on memory, swap, and the size of a root filesystem as its defaults. |
| `MANAGER_TENANT` | 2 | A tenant pod. It is held to its namespace's limits. |

<a id="pamir.records.shared.MountPropagation"></a>

### MountPropagation

Whether a mount made later under a host path, on the host or in the
container, appears on the other side.

| Name | Number | Description |
|---|---|---|
| `MOUNT_PROPAGATION_UNSPECIFIED` | 0 | No value was given. It is treated as none. |
| `MOUNT_PROPAGATION_NONE` | 1 | A later mount appears on neither side. |
| `MOUNT_PROPAGATION_FROM_HOST` | 2 | A later mount on the host appears in the container. |
| `MOUNT_PROPAGATION_BOTH` | 3 | A later mount on either side appears on the other. It is allowed only for a privileged container of an operator pod that sets `host_users` and does not run under gVisor. |

<a id="pamir.records.shared.NamespaceSocket"></a>

### NamespaceSocket

A socket that a namespace itself serves.

| Name | Number | Description |
|---|---|---|
| `NAMESPACE_SOCKET_UNSPECIFIED` | 0 | No value was given. A record with this value is refused. |
| `NAMESPACE_SOCKET_API` | 1 | The namespace's management API. |
| `NAMESPACE_SOCKET_REGISTRY` | 2 | The namespace's registry. |

<a id="pamir.records.shared.PodStatus"></a>

### PodStatus

The status of a pod. The worker builds the status from its own records and
sends it whenever the pod changes. The worker does not store it. The control
role stores the status as the worker sent it.

| Field | Type | Description |
|---|---|---|
| `pod_id` | `string` | The id of the pod. |
| `generation` | `uint64` | The generation of the pod that the worker holds. The worker has acted on every request up to this generation. |
| `desired_state` | [`DesiredState`](#pamir.records.shared.DesiredState) | The desired state of the pod that the worker holds. |
| `spec_id` | `string` | The id of the spec that the worker holds as the pod's current spec. The control role sends the pod's spec when this id differs from the pod's `spec_id`. It only compares the id, and may hold no spec with this id, because it keeps only a pod's current spec. |
| `run` | [`PodRun`](#pamir.records.shared.PodRun) | The pod's latest run, as the worker's record of it. It is unset for a pod that has had no run. |
| `relay_failure` | `string` | The reason the relay stopped carrying connections for the run, as a sentence. It is empty unless the relay stopped. |
| `waiting_until` | `google.protobuf.Timestamp` | The time the worker starts the pod's next run. It is set only while a pod that restarts by itself waits between runs. |

<a id="pamir.records.shared.WorkerStatus"></a>

### WorkerStatus

The status of a worker and its host, as the worker reports it. The worker
does not store it. The control role stores the status as the worker sent
it.

| Field | Type | Description |
|---|---|---|
| `generation` | `uint64` | The generation of the `WorkerConfig` that the worker holds. It is 0 if the worker holds none. |
| `problems` | repeated `string` | The problems the worker found with that config, one sentence for each. |
| `unbound_ports` | repeated [`UnboundPort`](#pamir.records.shared.UnboundPort) | The published ports that the relay could not bind. It is empty until `ports_answered` is set. |
| `ports_answered` | `bool` | Whether the relay that is connected has answered for the published ports of the config that the worker holds. While it is set, every port that `unbound_ports` does not name is bound. While it is not, whether any port is bound is not known. |

<a id="pamir.records.shared.NamespaceStatus"></a>

### NamespaceStatus

The status of a namespace's config on a worker, as the worker reports it.
The worker does not store it. The control role stores the status as the
worker sent it.

| Field | Type | Description |
|---|---|---|
| `namespace` | `string` | The namespace's name. |
| `namespace_id` | `string` | The id of the namespace whose config the worker holds. The control role ignores a status with the id of a namespace that was removed. |
| `generation` | `uint64` | The generation of the namespace's `NamespaceConfig` that the worker holds. |
| `problems` | repeated `string` | The problems the worker found with that config, one sentence for each. |
| `id_block` | optional `uint32` | The number of the block of host ids that the worker gave the namespace. Block `n` is the 65,536 host ids from `n * 65536`. The ids of the namespace's pods map into it on that worker. |

<a id="pamir.records.shared.UnboundPort"></a>

### UnboundPort

A published port that the relay could not bind.

| Field | Type | Description |
|---|---|---|
| `address` | `string` | The address of the published port. |
| `port` | `uint32` | The port of the published port. |
| `message` | `string` | The reason the relay could not bind the port, as a sentence. |

## pamir.records.worker

<a id="pamir.records.worker.Record"></a>

### Record

Every kind of record the worker role stores. Each field is one kind: the
field's name is the kind's name, and its type is the message that holds a
record of the kind. To add a kind, add a field under a new number. To
remove one, reserve its number and its name.

| Field | Type | Description |
|---|---|---|
| `machine` | [`Machine`](#pamir.records.worker.Machine) | The worker's counters, and the host's settings as the worker last applied them. There is one, and its key is `machine`. |
| `address_block` | [`AddressBlock`](#pamir.records.worker.AddressBlock) | A block of addresses that a namespace holds. Its key is the block's number. |
| `namespace_config` | [`pamir.records.shared.NamespaceConfig`](#pamir.records.shared.NamespaceConfig) | A namespace's config, with every default filled in. Its key is the namespace's name. |
| `worker_config` | [`pamir.records.shared.WorkerConfig`](#pamir.records.shared.WorkerConfig) | The part of Pamir's config that belongs to no single namespace, with every default filled in. There is one, and its key is `worker`. |
| `pod` | [`pamir.records.shared.Pod`](#pamir.records.shared.Pod) | A pod as the control role last sent it, without its spec. Its key is the pod's id, since a worker can have a new pod while it still removes an earlier one with the same name. |
| `pod_spec` | [`pamir.records.shared.PodSpec`](#pamir.records.shared.PodSpec) | A pod's spec, with every default filled in. The worker keeps a pod's current spec, and the spec of every run it keeps. Its key is the spec's id. |
| `pod_run` | [`pamir.records.shared.PodRun`](#pamir.records.shared.PodRun) | One run of a pod. Its key is the run's number. |
| `id_block` | [`IdBlock`](#pamir.records.worker.IdBlock) | A block of host ids that a namespace holds. Its key is the block's number. |

<a id="pamir.records.worker.Machine"></a>

### Machine

The worker's counters, and the settings from `/etc/pamir/pamird.conf` as
the worker last applied them. The worker keeps the applied settings so
that, at its next start, it can refuse a change that would break a
running pod.

| Field | Type | Description |
|---|---|---|
| `next_run_number` | `uint64` | The number that the next run takes. |
| `next_project_id` | `uint32` | The filesystem project id that the next size-limited root filesystem takes. |
| `address_blocks_taken` | `uint64` | The number of address blocks the worker has given to namespaces since its store was created. |
| `last_address_block` | optional `uint32` | The number of the address block the worker gave out last. The worker looks for the next free block after it. It is unset until the worker gives out a block. |
| `forwarding_was_off` | optional `bool` | Whether IPv4 forwarding was off on the host when pamird first started. It is unset until pamird has started once. |
| `applied_address_range` | `string` | The pods' address range, as `pamird.conf` gave it when the worker last applied it. |
| `applied_uplinks` | `string` | The uplinks, as `pamird.conf` gave them when the worker last applied them. |
| `applied_id_range` | `string` | The range of host ids that namespaces' blocks of ids are taken from, as `pamird.conf` gave it when the worker last applied it. |

<a id="pamir.records.worker.IdBlock"></a>

### IdBlock

A block of 65,536 host ids that a namespace holds. The ids of the
namespace's pods map into it, except those of a pod that sets
`host_users`. The worker gives a namespace the lowest free block when it
first receives the namespace's config. It takes the block back once it no
longer has the config and no live run uses the block, so two namespaces
never use one block at the same time.

| Field | Type | Description |
|---|---|---|
| `number` | `uint32` | The block's number. Block `n` is the 65,536 host ids from `n * 65536`, so the number does not depend on the worker's range of host ids. |
| `namespace` | `string` | The namespace that holds the block. |

<a id="pamir.records.worker.AddressBlock"></a>

### AddressBlock

A block of 128 pairs of addresses that a namespace holds. Each run of an
`internet` pod in the namespace takes one pair from a block.

| Field | Type | Description |
|---|---|---|
| `number` | `uint32` | The block's number: its position in the pods' address range. |
| `namespace` | `string` | The namespace that holds the block. |
| `last_pair` | optional `uint32` | The pair that the worker gave out last. The worker looks for the next free pair after it. It is unset until the worker gives out a pair. |
| `sequence` | `uint64` | The value of the worker's count of blocks taken when the namespace took this block. A namespace's oldest block has the lowest value, and a run takes its pair from the oldest block that has one free. |
| `releasing` | `bool` | Whether the block is empty and the worker is giving it up. |

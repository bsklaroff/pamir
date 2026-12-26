# Relay API

The relay carries every connection to and from pods. pamird tells it which pods, namespaces, and
published ports there are, and the relay reports what it did with each. The relay API is the gRPC
API between them: the relay serves it, and pamird's worker role is its only client.

The `pamir-relay-api` crate holds the API's schema, in `proto/pamir/relay`, and the code generated
from it. [Relay API schema](relay-api-schema.md) describes every call and message.

The `relay` module of `pamir-worker` is pamird's end of the API. The relay's end is not yet built.

## The connection

The relay connects to pamird's socket, `/run/pamir/relay-api.sock`, which only root and the relay's
group can open, and serves the API on that connection. It is the relay that connects, so that
pamird, which is root, never opens a socket that the relay made. If the two were built with
different versions of the API (their `SCHEMA_HASH`es differ), pamird logs a warning and tells the
relay nothing.

pamird sends the relay the [resolver's sockets](pamird.md#the-start) over a separate socket, since
gRPC cannot carry a file descriptor. It sends its `SCHEMA_HASH` with them, and the relay refuses
them if its own differs.

## The sync stream

The worker role keeps one call of `Sync` open, which works as the worker API's [sync
stream](worker-api.md#the-sync-stream) does. Each side first sends everything it has, and then
`Complete`, and after that sends each change. pamird sends these messages:

| Message | Holds |
|---|---|
| `Machine` | the host's published ports, and the relay's limits on connections and output |
| `Namespace` | who may open a namespace's management API and registry, and its pods' resolvers and connection limit |
| `Pod` | one run of a pod: its listeners, upstreams, containers, and address |
| `NamespaceRemoved`, `PodRemoved` | the name of a namespace or a pod that is gone |

The relay sends these:

| Message | Holds |
|---|---|
| `RunStatus` | the state of a run: `applied`, `netshim_ready` once the relay is also connected to the pod's netshim, or `failed`, with a reason |
| `MachineStatus` | the published ports that the relay could not bind, each with a reason |

pamird builds each message from the worker role's [records](records.md) when it sends it. A message
holds only what the relay needs, so a pod's environment is never sent.

Each side takes the other's list as one change, once `Complete` arrives. The relay removes any pod
and any namespace that the list does not name, and pamird forgets the status of any run that the
relay's list does not name.

### Runs

The relay opens a run's sockets and FIFOs, but it is not root and cannot make the directories that
hold them. So pamird makes the directories, and only then sends the run to the relay.

When pamird starts, it sends every run that its records show as running. If the machine restarted,
it sends none, since every run ended with the machine.

### Published ports

The published ports are part of the worker's config, and each change to the config has a new
generation. `Machine` holds that generation, and `MachineStatus` repeats it, so pamird can tell
which config the relay is answering.

The worker's status lists the ports that the relay could not bind, and its field `ports_answered`
says whether the relay has answered for the current config. If the list is empty and
`ports_answered` is set, every port is bound.

## Checking the relay's messages

The relay handles bytes from every pod, and pamird is root, so pamird does not trust what the relay
sends. It checks every message:

| pamird receives | It |
|---|---|
| a message over 5 MiB (`LARGEST_MESSAGE`), or one that does not decode | closes the connection |
| a message that holds nothing | drops it, and logs a warning |
| a status with no state, or with a reason that is not 1 to 1,024 bytes of printable ASCII | drops it, and logs a warning |
| an unbound port that is not valid, not published, or listed twice | drops the message, and logs a warning |
| a status of a run that pamird has not sent or has since removed, or an answer to an earlier config | drops it |

A relay that works could send the last kind too, such as when a run ends while its status is on the
way, so pamird logs those at `debug`.

pamird also limits what the relay can cost it:

- **Time.** pamird's other tasks get a turn at least once in 128 of the relay's messages, so a relay
  that sends without end cannot make pamird miss its watchdog.
- **Memory.** If the relay leaves 10,000 changes unread (`MOST_CHANGES`), pamird closes the
  connection.
- **The log.** pamird logs each kind of warning
  [once a minute](service-lifecycle.md#repeated-warnings) at most.

A compromised relay could still cause issues. For example, it could keep the disk busy by changing a
status over and over, since pamird does not limit how often a status changes and the control role
stores each change. It could also fill the disk without using the API, since it writes the
containers' logs.

## Testing

| Crate | Tests |
|---|---|
| `pamir-relay-api` | the checks on each message's values, and the API over a unix socket |
| `pamir-worker` | the real worker role, with a fake relay that the test serves from the generated service |
| `pamird` | that a restarted pamird sends the relay the same list |

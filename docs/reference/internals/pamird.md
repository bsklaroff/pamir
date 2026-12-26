# pamird

pamird is Pamir's main daemon. It runs on every node, as root, and has two roles:

- The **control role** runs only on the control node. It holds what callers asked for: the
  namespaces, their pods, and Pamir's config. It tells the worker role which pods to run over the
  [worker API](worker-api.md), and keeps the registry up to date over the
  [registry API](registry-api.md).
- The **worker role** runs on every node, including the control node. It runs the node's pods, and
  keeps the relay up to date over the [relay API](relay-api.md).

Each role keeps its [records](records.md) in a [database](database.md) of its own.

## Tasks

pamird runs on one [event loop](service-lifecycle.md#the-event-loop). It spawns these tasks, besides
those that the HTTP/2 library spawns for each connection. The tasks of the control role exist only
on the control node, and those of the worker role on every node:

| Task | Role | Does |
|---|---|---|
| the worker API's client | control | keeps the worker role up to date over the [worker API](worker-api.md): it opens the [sync stream](worker-api.md#the-sync-stream), and opens a new one after it ends |
| the registry API's client | control | keeps the registry up to date over the [registry API](registry-api.md), and starts once pamird [makes the registry's socket](#the-services-sockets) |
| the directory task | control | makes the namespaces' directories again after a failure |
| the worker API's server | worker | answers the control role's calls, the sync stream among them, on the connection between the two roles |
| the sync stream's receiver | worker | reads what the control role sends, and hands it to the role's store |
| the sync stream's sender | worker | sends the control role what changes at the worker |
| the relay API's client | worker | keeps the relay up to date over the [relay API](relay-api.md) |
| the pod runner | worker | receives the steps that the worker role's changes ask for, and for now only logs them |
| the settling task | each | acts on each change that the role's store has taken |
| the [retention sweep](worker-api.md#retention-sweeps) | each | removes ended pods, in the control role, or ended runs, in the worker role, once their time is up |
| the database's stall watch | each | logs a warning when a change has waited five seconds and the [job thread](#job-threads) has answered nothing |
| the database's rewrite task | each | asks the job thread to [rewrite the store](database.md#rewriting-the-store) once a rewrite is due |

## Job threads

pamird starts three [job threads](service-lifecycle.md#job-threads):

| Thread | Does |
|---|---|
| `control-db` | decides and stores the changes to the control role's records |
| `worker-db` | decides and stores the changes to the worker role's records |
| `worker-files` | deletes the [output](identifiers.md#names-of-a-run) of runs that were removed |

## The start

systemd starts pamird at boot, and again after a crash or an upgrade. Each start runs the same
steps, and each step finds what an earlier start left and corrects it, so a second start in a row
changes nothing. The relay's and the registry's units start after pamird's unit.

The steps are:

1. Make the [runtime directories](#the-runtime-directories), or correct them.
2. Read its settings from [`pamird.conf`](../installer.md#pamirds-settings).
3. Make the [netwall's namespace](#the-netwalls-namespace), or find it and correct its loopback.
4. Subscribe to the host's devices, addresses, routes, and rules, and then read them all.
5. Apply the [netwall's nftables table](netwall.md#the-netwalls-table). Then make `pamir0` and `up`
   where neither exists, and refuse to start where a `pamir0` is there that pamird did not make.
   Address both, set both up, give the netwall its default route by `up`, and turn on the netwall's
   forwarding.
6. Apply the [host's nftables table](netwall.md#the-hosts-table). Then turn on the host's
   [IPv4 forwarding](#ipv4-forwarding), and add the
   [pods' return route and rule](netwall.md#the-pods-return-route-and-rule) where the reading
   lacks them.
7. Remove each pod's veth in the netwall that no running pod holds.
8. Warn where the host's connection table is too small for its pods' connections.
9. Serve the relay's request for the resolver's sockets.
10. Open the [stores](database.md) of the control role and the worker role, and record the settings
    in the worker role's. pamird does not start if a range changed that a running pod depends on.
11. Remove the [output](identifiers.md#names-of-a-run) of runs that the worker role's records do not
    hold. Make each namespace's socket directory, from the control role's records. Then make the
    [relay's socket](#the-services-sockets).
12. Join the two roles by the [worker API](worker-api.md). pamird tells systemd that it is ready
    once the control role has taken the worker's statuses, and queued everything the worker should
    have, in the [first full sync](worker-api.md#the-sync-stream). systemd stops and restarts a
    pamird that is not ready within 90 seconds, its default limit.

Steps 3 to 9 are not yet part of the start. Until they are, pamird reads its settings in step 10.

The order matters in three places. Subscribing before reading means no change slips in between. Each
table is applied before the forwarding it guards is turned on, so no packet passes unchecked. The
relay's socket is made only once pamird knows which [runs](relay-api.md#runs) are running, so the
relay never receives a list without them.

## The runtime directories

`/run` is emptied at every boot, and the relay is not root, so pamird makes the services' runtime
directories as the first act of each start.

| Directory | Owner | Mode |
|---|---|---|
| `/run/pamir` | root | `0755` |
| `/run/pamir/ns` | root | `0755` |

`pamir-worker`'s `directories::changes` decides what to make or correct, and a link at any of the
paths is refused. Nothing is removed. If `/run/pamir` is missing, pamird has not run since the
machine started, so every run in the worker role's records has ended.

### Each namespace's directory

The control role makes a directory for each namespace's sockets, `/run/pamir/ns/<namespace>`, owned
by root and the group `pamir-relay`, with mode `2751`. The mode does two things:

- The setgid bit gives each socket made in the directory the relay's group, such as the registry's
  `registry.sock`, so that the relay can connect to it.
- Users outside the group cannot list the directory, but they can open a socket in it by name, if
  the socket's own mode allows them.

pamird reads the number of the group `pamir-relay` from `/etc/group`, and does not start without it.

The control role makes these directories when pamird starts, and when the config changes. It also
removes the directory of a namespace that is no longer in its records.

## The services' sockets

The relay and the registry each connect to a socket that pamird makes:

| Socket | Owner | Mode | Made |
|---|---|---|---|
| `/run/pamir/relay-api.sock` | root, group `pamir-relay` | `0660` | in step 11 |
| `/run/pamir/registry-api.sock` | root | `0600` | in step 12, once the worker role has said where containerd keeps its content and snapshots |

## The netwall's namespace

pamird makes the netwall's namespace at its first start after a boot, and pins it at
`/run/pamir/netwall`, so the namespace outlives pamird. A later start finds the namespace at the pin
and corrects its loopback: up, holding the resolver's address, and no other address outside
`127.0.0.0/8`. The pin is made last, so every pinned namespace has a correct loopback. A new
namespace copies the IPv4 settings of the machine's own namespace, forwarding among them, so pamird
makes the netwall's with forwarding, redirects, and source routes off, and with no IPv6, before
anything is in it.

## IPv4 forwarding

A pod's packets cross the host: they come in by `pamir0` and leave by an uplink. Linux passes a
packet from one device to another only where `net.ipv4.ip_forward` is on, so step 6 turns it on, as
Docker does. The netwall's namespace has a switch of its own, and step 5 turns it on.

The switch covers the whole host. A host that had it off would now also pass on what a neighbor
routes through it from one of its networks to another, such as a VPN or a second network card. So
the first time pamird starts, it records whether forwarding was off. Where it was, the [host's
table](netwall.md#the-hosts-table) gets one more rule: it drops whatever the host would forward that
neither came in by `pamir0` nor leaves by it. The host then forwards for its pods alone, as it
forwarded for no one before. Where forwarding was already on, something on the host relies on it,
and the rule is left out. Pamir's config is to have a switch that turns the rule off, for a host
that comes to need forwarding later, such as one made a tailnet's exit node. The switch is not yet
built.
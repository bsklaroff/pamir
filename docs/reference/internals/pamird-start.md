# pamird's start

systemd starts `pamird` at boot, and again after a crash or an upgrade. Each start runs the same
steps, and each step finds what an earlier start left and corrects it, so a second start in a row
changes nothing. The relay's and the registry's units start after `pamird`'s unit.

## The steps

1. Make the [runtime directories](#the-runtime-directories), or correct them.
2. Read its settings from [`pamird.conf`](../installer.md#pamirds-settings).
3. Make the [netwall's namespace](#the-netwalls-namespace), or find it and correct its loopback.
4. Subscribe to the host's devices, addresses, routes, and rules, and then read them all.
5. Apply the [netwall's nftables table](netwall.md#the-netwalls-table). Then make `pamir0` and `up`
   where neither exists, and refuse to start where a `pamir0` is there that `pamird` did not make.
   Address both, set both up, give the netwall its default route by `up`, and turn on the netwall's
   forwarding.
6. Apply the [host's nftables table](netwall.md#the-hosts-table). Then turn on the host's
   [IPv4 forwarding](#ipv4-forwarding), and add the
   [pods' return route and rule](netwall.md#the-pods-return-route-and-rule) where the reading
   lacks them.
7. Remove each pod's veth in the netwall that no running pod holds.
8. Warn where the host's connection table is too small for its pods' connections.
9. Serve the relay's request for the resolver's sockets.

The order matters in two places. Subscribing before reading means no change slips in between. Each
table is applied before the forwarding it guards is turned on, so no packet passes unchecked.

## The runtime directories

`/run` is emptied at every boot, and the relay is not root, so `pamird` makes the services' runtime
directories as the first act of each start.

| Directory | Owner | Mode |
|---|---|---|
| `/run/pamir` | root | `0755` |
| `/run/pamir/ns` | root | `0755` |
| `/run/pamir/relay` | root, group `pamir-relay` | `0750` |
| `/run/pamir/registry` | root | `0700` |
| `/run/pamir/relay-status` | `pamir-relay` | `0750` |

`pamir-worker`'s `directories::changes` decides what to make or correct, and a link at any of the
paths is refused. Nothing is removed, so a relay that is running keeps its files.

## The netwall's namespace

`pamird` makes the netwall's namespace at its first start after a boot, and pins it at
`/run/pamir/netwall`, so the namespace outlives `pamird`. A later start finds the namespace at the
pin and corrects its loopback: up, holding the resolver's address, and no other address outside
`127.0.0.0/8`. The pin is made last, so every pinned namespace has a correct loopback. A new
namespace copies the IPv4 settings of the machine's own namespace, forwarding among them, so
`pamird` makes the netwall's with forwarding, redirects, and source routes off, and with no IPv6,
before anything is in it.

## IPv4 forwarding

A pod's packets cross the host: they come in by `pamir0` and leave by an uplink. Linux passes a
packet from one device to another only where `net.ipv4.ip_forward` is on, so step 6 turns it on, as
Docker does. The netwall's namespace has a switch of its own, and step 5 turns it on.

The switch covers the whole host. A host that had it off would now also pass on what a neighbour
routes through it from one of its networks to another, such as a VPN or a second network card. So
the first time `pamird` starts, it records whether forwarding was off. Where it was, the [host's
table](netwall.md#the-hosts-table) gets one more rule: it drops whatever the host would forward that
neither came in by `pamir0` nor leaves by it. The host then forwards for its pods alone, as it
forwarded for no one before. Where forwarding was already on, something on the host relies on it,
and the rule is left out. Pamir's config is to have a switch that turns the rule off, for a host
that comes to need forwarding later, such as one made a tailnet's exit node. The switch is not yet
built.
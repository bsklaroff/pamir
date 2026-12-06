# Netwall

The netwall limits all `internet` pods to the public internet. A pod may reach public addresses, but
not the host, the host's neighbours, or any non-public address, unless Pamir's config opens one to
it.

Every `internet` pod's veth ends in one network namespace for the node, the netwall. The netwall
routes everything to the host through one more veth, `up` in the netwall and `pamir0` on the host,
and the host masquerades what leaves it:

```text
pod's eth0 ── pmr… ┐
pod's eth0 ── pmr… ┼─ netwall ── up ── pamir0 ─ host ── uplink ──▶ internet
pod's eth0 ── pmr… ┘
```

An nftables table in the netwall drops what a pod may not reach. A second table, in the host's
namespace, keeps pods away from the host's own services and off devices that are not uplinks.

Two crates hold the netwall's code:

- `pamir-netwall`: the netwall's settings, tables, and namespace, the netlink socket and the
  readings of the host, the reconcilers of the host and the tables, and install's checks;
  `pamir install` and `pamird` both depend on it.
- `pamir-netlink-messages`: netlink requests and answers, built and read as bytes.

As in Pamir's other crates, the decisions are plain functions that make no system call. For
example, `pamird` reads the host itself and passes the reading to `pamir-netwall`'s host
reconciler, a function that answers with actions, such as applying a table, for `pamird` to carry
out.

## The nftables tables

`NetwallTable::render` and `HostTable::render` render each table whole, as text. `pamird` applies a
table by having `nft -f` load that text, and the code calls each such application a load.

### The netwall's table

A pod's packet meets the netwall's rules in this order:

| Rule | Why |
|---|---|
| a pod's source must route back by its own veth | so a pod cannot send from another pod's address, or any other |
| IPv6 is dropped | the netwall carries IPv4 alone |
| replies to a pod come in, and nothing else | a pod can be reached only through Pamir's relay |
| a packet with IP options is dropped | options can change a packet's path |
| a packet that connection tracking marks invalid is dropped | the host translates only what it tracks, so such a packet would leave with the pod's address |
| `opened` is let through | an opening the operator sets in Pamir's config is the one way past the drops below |
| `nodeaddrs`, `nonpublic`, `denied`, and `routed` are dropped | a pod may not reach the host, the host's neighbours, any non-public address, an address the config denies, or what the host routes off its uplinks |
| TCP, UDP, and ICMP to anywhere else are let through | a pod may reach the public internet |
| in the netwall itself, only DNS on the resolver's address is served | nothing else listens there |

??? example "The netwall's chains, as rendered for the default range"

    ```text
    # Before any routing decision, a pod's source must route back by its own
    # veth.
    chain prerouting {
      type filter hook prerouting priority -150;
      iifname != "up" fib saddr . iif oif missing drop
    }

    chain forward {
      type filter hook forward priority 0; policy drop;
      # The netwall carries IPv4 alone.
      meta nfproto ipv6 drop
      # Replies to a pod, and nothing else in.
      iifname "up" ct state established,related accept
      # No packet with options.
      iifname != "up" ip hdrlength != 5 drop
      # No packet that connection tracking cannot place. The host translates
      # only what it tracks, so such a packet would leave with a pod's address.
      iifname != "up" ct state invalid drop
      iifname != "up" oifname "up" ip saddr . ip daddr . tcp dport @opened accept
      # The host itself, unless opened.
      iifname != "up" oifname "up" ip daddr @nodeaddrs drop
      iifname != "up" oifname "up" ip daddr @nonpublic drop
      iifname != "up" oifname "up" ip daddr @denied drop
      # A tunnel's routes, a tailnet's routes, or a second network's subnet.
      iifname != "up" oifname "up" ip daddr @routed drop
      # A pod to a public address.
      iifname != "up" oifname "up" meta l4proto { tcp, udp, icmp } accept
    }

    # Nothing is served in this namespace but DNS.
    chain input {
      type filter hook input priority 0; policy drop;
      iifname != "up" ip daddr 10.250.0.1 meta l4proto { tcp, udp } th dport 53 accept
    }
    ```

### The host's table

| Rule | Why |
|---|---|
| a pod reaches a service of the host's own only where `opened` names it | a service that listens on any of the host's addresses would otherwise answer every pod |
| a pod's packet that leaves by any device but `pamir0` is masqueraded | the pods' addresses are private, so replies come back to the host |
| a pod's packet that would leave by a device that is not an uplink is dropped, unless `opened` names it | pods go where the host's uplinks go, and nowhere else |
| where `pamird` turned IPv4's forwarding on, what the host forwards between its other networks is dropped | the host forwards between them no more than it did before |

??? example "The host's chains, as rendered for the default range"

    ```text
    # A pod to this host itself.
    chain input {
      type filter hook input priority 0;
      iifname "pamir0" ip saddr . ip daddr . tcp dport @opened accept
      # No other host service, on any of its addresses.
      iifname "pamir0" drop
    }

    chain nat {
      type nat hook postrouting priority srcnat;
      ip saddr 10.250.0.0/16 oifname != "pamir0" masquerade
    }

    chain forward {
      type filter hook forward priority 0;
      iifname "pamir0" ip saddr . ip daddr . tcp dport @opened accept
      # A pod leaves by an uplink, unless opened.
      iifname "pamir0" oifname != @uplinks drop
      # Only where pamird turned IPv4's forwarding on.
      meta nfproto ipv4 iifname != "pamir0" oifname != "pamir0" drop
    }
    ```

### The sets

| Set | Table | Holds |
|---|---|---|
| `nonpublic` | netwall | every special-purpose block that is no one's to reach, multicast, the reserved space, and each known address where a cloud serves credentials |
| `nodeaddrs` | netwall | the host's addresses and subnets |
| `denied` | netwall | the public addresses the operator denies in Pamir's config |
| `routed` | netwall | what the host sends out of a device that is not an uplink |
| `opened` | both | each opening the operator sets in Pamir's config: a source (a pod's address, a block, or the whole range), a destination, and a TCP port |
| `uplinks` | host | the devices through which pods leave the host |

`nonpublic` is fixed in the code, and the operator sets `denied` and `opened` in Pamir's config. The
`values` module works the rest out from each reading of the host. The uplinks are the devices the
settings name, or else every device of a default route. `nodeaddrs` takes each of the host's
addresses and its subnet. `routed` takes every route whose devices are not all uplinks, such as the
routes of a tunnel or a tailnet, and leaves out a default route and any route inside the range.

### Applying a table

Each table has two names, such as `pamir-netwall-a` and `pamir-netwall-b`. Replacing a table in one
transaction is not atomic for packets: for a moment the new rules are in force while the new sets
match nothing. So a load defines the table under the name not in use, and a second transaction
deletes the other.

## The address range

A node's address range is a private `/16`, `10.250.0.0/16` unless
[`pamird.conf`](../installer.md#pamirds-settings) names another. Every address the netwall uses, and
every `internet` pod's address, comes from it. Its first `/24` holds the netwall's own addresses:

| Address in `10.250.0.0/16` | Held by |
|---|---|
| `10.250.0.1` | the resolver, on the netwall's loopback |
| `10.250.0.2/31` | `up`, the netwall's end of the link to the host |
| `10.250.0.3/31` | `pamir0`, the host's end of the link |

Each later `/24` is a block of 128 address pairs. An address pair, a `Pair` in the code, is the
`/31` of one pod's veth: the even address is the netwall's end, and the odd address is the pod's
`eth0`. A namespace's pods take their address pairs from blocks the namespace holds alone. The
namespace takes a block when its first pod starts, takes another when every block it holds is full,
and gives a block up once the block's last pod has ended and the tables are applied without it. An
opening for every pod of a namespace then takes one entry in `opened` for each of the namespace's
blocks, rather than one for each pod, so the tables stay short.

A pod's start makes its veth, named `pmr` and twelve hex digits of a hash of its namespace and id,
with a default route to the netwall's end. A pod's end removes the veth, then deletes the connection
records of the pod's address, so a late reply to the dead pod reaches no pod given the address
later. The veth goes first, since records deleted while it stands come back as packets arrive.

## Reconciling the host

`pamird` listens on one netlink socket for changes to the host's devices, addresses, routes, and
rules. An event only says that something changed, so `pamird` drains the queue, reads the whole host
with four dumps, and passes the reading to `HostReconciler::read`. A whole reading also catches what
the kernel changes with no event, such as the routes it removes when their device is set down.

`HostReconciler::read` answers with actions:

| Action | When |
|---|---|
| `LoadNetwall` | `nodeaddrs` or `routed` changed |
| `LoadHost` and `ReportUplinks` | the uplinks changed |
| `RestoreRule` | the pods' return rule is missing |
| `RestoreRoute` | the pods' return route by `pamir0` is missing |
| `RemakeLink`, `SetPamir0Up`, `RestorePamir0Address` | `pamir0` is gone, down, or without its address |
| `ReportInsideRange` | a route inside the range takes some pods' replies |
| `ReportUnusableUplinks` | a default route leaves by a device whose name Pamir does not take, such as `tun+0` |

When `pamird` starts, the first call to `HostReconciler::read` always asks for both loads and
reports the uplinks, since the reconciler has no earlier reading to compare with.

### The pods' return route and rule

The pods' return route sends what the host has for the pods into the netwall: in the main table,
`10.250.0.0/16 via 10.250.0.2 dev pamir0`, to the netwall's end of the link. The netwall then
delivers each packet by the pod's veth.

A host that sends its own traffic through a tailnet's exit node has rules that send nearly
everything to the tailnet's table, from priority 5,210 for Tailscale. The host's replies to pods
would then take the tunnel. So `pamird` adds one rule of its own, at priority 1,000, that looks the
range up in the main table, where the pods' return route is: the equivalent of
`ip rule add to 10.250.0.0/16 lookup main priority 1000 proto 147`. The rule covers only what is
sent to the range, so a pod's own traffic still follows the host's rules. `pamird` adds the route
and the rule at each start, and again whenever the reconciler finds either missing.

The rule carries protocol number 147. Neither the kernel nor iproute2 assigns that number. The
reconciler takes a rule to be the pods' return rule only where it carries 147 and does nothing but
that lookup. A delete names 147 too: the kernel deletes the first rule that matches a request, and
that could be a lookalike that another program added.

## Reconciling the tables

`TableReconciler` decides when `pamird` must apply a table again because another program changed
it. `pamird` never lists a table to check it, since another change could slip in between applying
and listing. It follows the ruleset's generation instead: a counter that the kernel raises by one
with each committed nftables transaction, by any program, on any table. `pamird` hears each
transaction's event, which carries its generation, its process, and the tables it named.

`pamird` reads the generation just before and just after it applies a table. The table then holds
exactly what `pamird` applied in either of two cases:

- The generation rose by exactly as many transactions as `pamird` committed, so nothing else ran in
  between.
- Every event in between arrived, and only `pamird`'s own transactions named the table, so the
  others changed other tables.

Otherwise, another program may have changed the table meanwhile, and `pamird` applies it again. It
also applies the table again when a later transaction by another program names the table, or when
the socket loses events and the generation has moved.

## Speaking netlink

`pamir-netlink-messages` builds requests and reads answers for the route family, nftables, and
connection tracking, and uses no netlink library. Each reader checks every length against its bytes,
and reads a message of another kind or family as none. A name that is not UTF-8 reads with the
replacement character, so one odd device name cannot fail a whole reading.

`netlink::Socket` either asks or listens:

- **A socket that asks** subscribes to no events, so it receives only its own answers. It takes an
  answer by its request's number. A dump is asked for at most eight times while a change interrupts
  each answer. A dump that fails part way leaves the socket unusable, and the caller opens another.
- **A socket that listens** takes every queued message at once. A loss of events, or a datagram it
  cannot read, discards what was queued, and the reconciler reads again.

Both drop a datagram that another process sent, so no process can forge an answer.

## Testing

The readers are tested on answers Linux 7.0 gave, recorded one message to a line under
`crates/pamir-netlink-messages/tests/it/recorded/`.

`just test-netwall` runs the system tests under `rootlesskit`, each in network namespaces of its
own, so they change nothing on the machine. They check each recording against the kernel, apply the
rendered tables with `nft`, and send packets at the rules of both tables. Each drop is checked
beside a packet that the same rig lets through.

# Recorded answers

Each file holds what Linux 7.0 sent, one message to a line, written as hex. A short Python script
made each one in a network namespace of its own under `rootlesskit`. The script set the namespace
up with `ip` and `nft`, sent each request on a raw netlink socket, and wrote every message of the
answer. The system tests in `crates/pamir-netwall/tests/system/kernel.rs` set each namespace up
again with the same commands and check each recording against the kernel, so they are the recipe
for making a recording again.

- `link.hex`, `addresses.hex`, `routes.hex`, `rules.hex`, and `answers.hex`: a namespace with
  loopback up, a veth `va` and `vb`, a veth `vc` and `vd`, `10.250.0.2/31` on `va`, `45.2.2.2` with
  the peer `45.2.2.1` on `vc`, a route to `10.250.0.0/16` through `10.250.0.3`, a route to
  `45.9.0.0/24` on the link of `vc`, a route of two paths to `104.16.0.0/24` in table 52, a route to
  `10.9.0.0/24` through the IPv6 gateway `fe80::1`, a route of two paths to `10.9.1.0/24` in table
  52, one through that gateway, a route to `45.10.0.0/24` on `vc` in table 70,000 with the type of
  service `0x10` and the metric 50, a blackhole route to `45.11.0.0/24`, an unreachable route to
  `45.12.0.0/24`, a prohibit route to `45.13.0.0/24`, a throw route to `10.250.10.0/24`, a throw
  route to `45.14.0.0/24` in table 52, a rule at priority 1,000 that looks `10.250.0.0/16` up in the
  main table, and a rule at priority 2,000 that looks `45.10.0.0/24` up in table 70,000. The files
  hold the answer to a request for `va`, and the dumps of addresses, routes, and rules.
  `answers.hex` holds the answers to two requests for `10.250.0.2/31` on `va`: an add with
  `NLM_F_EXCL`, refused since `va` holds the address, and a replace, acknowledged.
- `generation.hex` and `nftables-events.hex`: the answer to a request for the ruleset's generation,
  and the events of three transactions: a table `inet pamir-host-a` with one set, a table `ip other`
  with one chain, and `nft flush ruleset`.
- `conntrack.hex`: the dump of the connection records whose source is `10.250.1.1`, after
  `10.250.1.1` sent a UDP datagram from port 4001 to `10.250.1.3:5300`, opened a TCP connection from
  port 4100 to `10.250.1.3:5301`, and sent a UDP datagram from port 4002 to `10.250.1.3:5302`. A
  table's output chain tracks connections, and another's puts the datagrams to port 5302 in zone 7.
- `cached-route.hex`: the cached exception in a dump of routes, after a router forwarding to a link
  with an MTU of 1,300 answered a datagram of 1,400 bytes to `10.9.9.2` with ICMP's "fragmentation
  needed". Only the message marked `RTM_F_CLONED` is kept.
- `bridge-port.hex`: the events of a socket in the devices' group while the veth `va` joined the
  bridge `br0` and left it. The bridge's own messages about its port carry the bridge's family.
- `lookalike-rules.hex`: the dump of the rules of a namespace that held the pods' return rule,
  marked with the protocol 147, a copy of it with no protocol, and rules at the same priority that
  also match a protocol, users, a port, a source, an incoming device, a mark, or a type of service,
  refuse answers by their length, or prohibit. Then the dump after `ip rule flush` and an inverted rule. The kernel
  takes the inverted rule for the copy with no protocol, and refuses it while that copy stands.

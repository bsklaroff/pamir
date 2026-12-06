# Recorded listings

`nft list chains` as `nft` 1.1.6 printed it in a network namespace of its own under `rootlesskit`,
after each firewall set itself up there with `iptables-nft` 1.8.11. Each firewall ran as on a host,
and wrote its own rules.

- `docker-chains.txt`: Docker 29.10.0's `dockerd`, from Docker's static release, started with IPv4
  forwarding off, as on a host where nothing turned it on. Docker then turns forwarding on and sets
  the policy of `ip filter`'s `FORWARD` chain to drop. It leaves `ip6 filter`'s to accept, since its
  default network has no IPv6.
- `ufw-chains.txt`: ufw 0.36.2, turned on with `ufw --force enable` and the configuration Ubuntu
  ships, given by `--rootdir` and `--datadir`. Its default policies drop on input and on forwarding,
  in `ip filter` and in `ip6 filter`.

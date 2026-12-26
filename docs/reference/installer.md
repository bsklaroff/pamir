# Installer

`pamir install` sets a host up to run Pamir. It writes the units of Pamir's three services,
`pamird`, `pamir-relay`, and `pamir-registry`, with pamird's settings and the relay's user. It also
writes systemd drop-in files that add settings to containerd's unit. Then it has systemd start the
services.

Install does not move the `pamir` binary; it assumes the binary is already at
`/usr/local/bin/pamir`. During an upgrade, the binary is replaced and install is run again, and
install keeps the settings it finds.

## Usage

```console
$ pamir install [--root <DIRECTORY>] [--range <PREFIX>] [--uplinks <DEVICES>] \
    [--id-range <FIRST-LAST>] [--low-ports <YES_OR_NO>] [--no-start]
```

| Option | Value | Default |
|---|---|---|
| `--root` | the directory the host's files are under | `/` |
| `--range` | the node's range, a private `/16` | the range in `pamird.conf`, or else `10.250.0.0/16` |
| `--uplinks` | `default`, or the names of the devices through which pods leave the host, separated by commas | the uplinks in `pamird.conf`, or else `default` |
| `--id-range` | the host ids that pods' ids map to, as the first and the last id joined by `-` | the id range in `pamird.conf`, or else `2113929216-2130706431` |
| `--low-ports` | `yes` if the relay may bind a port below 1,024, or `no` | `yes` where the relay's drop-in for low ports is there, or else `no` |
| `--no-start` | write the files, and name the commands that start the services in place of running them | off |

`--root` writes the files into another host's filesystem, such as an image built before its first
boot. With a root other than `/`, install reads nothing of the running machine, and skips its
[checks](#checks) of the host. Under any root, it refuses a masked unit of Pamir's, a file it would
write that is masked or is not a file, and a `pamird.conf` it cannot read.

## The files

| Path | Holds |
|---|---|
| `/usr/local/lib/systemd/system/pamird.service` | pamird's unit |
| `/usr/local/lib/systemd/system/pamir-relay.service` | the relay's unit |
| `/usr/local/lib/systemd/system/pamir-registry.service` | the registry's unit |
| `/etc/pamir/pamird.conf` | pamird's settings |
| `/etc/sysusers.d/pamir.conf` | the relay's user and its group, both `pamir-relay`, for systemd to make |
| `/etc/systemd/system/containerd.service.d/pamir.conf` | containerd's drop-in, `TasksMax=infinity` |
| `/etc/systemd/system/pamir-relay.service.d/low-ports.conf` | the relay's drop-in, granting `CAP_NET_BIND_SERVICE`, there exactly where low ports are allowed |

Each file is readable by all, mode `0644`. A pod's containerd shim and its sandbox's threads run in
containerd's unit, tens for each pod, so containerd's drop-in sets `TasksMax=infinity` to give
containerd's tasks no cap.

## pamird's settings

`/etc/pamir/pamird.conf` holds pamird's settings for the node. pamird reads the file at each start,
and nothing watches it, so a change takes effect at the next start. If the file is missing, pamird
uses the default of each setting.

```text
range = 10.250.0.0/16
uplinks = default
id_range = 2113929216-2130706431
```

| Key | Value | Default |
|---|---|---|
| `range` | the node's range, a private `/16` | `10.250.0.0/16` |
| `uplinks` | `default`, or the devices' names, separated by commas | `default` |
| `id_range` | the first and the last of the host ids that pods' ids map to, joined by `-` | `2113929216-2130706431` |

`default` means every device of a default route, in any table, as iproute2 names the default route,
so pods go where the host goes, a VPN's tunnel included.

The user and group ids inside a pod map to other ids on the host, so that root in a pod is not root
on the host. `id_range` is the range of host ids they map to. pamird gives each namespace a block of
65,536 ids from the range. Each block begins at a multiple of 65,536, so the range must begin at a
multiple of 65,536, and end just before one. The default holds 256 blocks, for 256 namespaces. The
range cannot include 0, which is root, or 4294967295, which Linux uses to mean no id.

## Checks

When the root is `/`, install reads the host before it writes anything. It refuses, and writes
nothing, where Pamir would not work: a route or an address of the host takes a range given with
`--range`, or the default, the range would change while pods run, the host has a `pamir0` or the
netwall an `up` that pamird did not make, `nft` is missing, or install is not run as
`/usr/local/bin/pamir`.

It also checks the id range, since a process in a pod must not have the same ids as anyone else on
the host. It refuses a range that includes any of these ids:

- the user id of an account in `/etc/passwd`, or that account's primary group
- the id of a group in `/etc/group`
- an id in a range of subordinate ids in `/etc/subuid` or `/etc/subgid`, which other container tools
  use

If the id range comes from `pamird.conf`, and not from `--id-range`, install does not refuse a range
that includes subordinate ids, and prints a note.

Neither range should change while pods run. Install refuses to change the address range while the
netwall holds a pod's network device. pamird checks both ranges when it starts, against its own
records. It does not start if a pod that is starting or running depends on the range before the
change, and its log says why.

If nothing above makes install refuse, it goes on. It prints a note for each smaller problem that it
finds, such as a host with no IPv4 default route, or another firewall that may drop the pods'
traffic.

## Starting the services

When the root is `/`, install has systemd act, in this order:

| Step | When |
|---|---|
| `systemd-sysusers -`, to make the relay's user, given on its standard input | every run |
| `systemctl daemon-reload` | systemd holds a stale copy of a unit or a drop-in, or has not loaded a unit |
| `systemctl try-restart` for pamird | pamird is due a restart |
| `systemctl enable --now` for pamird's unit | every run |
| `systemctl try-restart` for the relay, the registry, or both | they are due a restart |
| `systemctl enable --now` for the relay's and the registry's units | every run |

A running service is due a restart if it started before a file it reads changed, or if systemd holds
its unit stale.

pamird goes first, since the relay and the registry work from what it tells them. If a step fails,
install stops there, so if the new pamird does not start, the relay goes on carrying connections.

| Service | Files it reads |
|---|---|
| `pamird` | the binary, its unit, and `pamird.conf` |
| `pamir-relay` | the binary, its unit, its drop-ins' directory, and `low-ports.conf` |
| `pamir-registry` | the binary and its unit |

containerd is never restarted: when `systemctl daemon-reload` runs, systemd applies the drop-in's
`TasksMax` to the running containerd.

With `--no-start`, or where systemd does not run, install has systemd do nothing, and instead
prints the commands of the steps above for the operator to run.

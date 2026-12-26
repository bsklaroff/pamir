//! The decisions `pamir install` makes for the netwall, as a plain function
//! of the facts it read and the options it was given. Install refuses where
//! the services would not start or the netwall would not hold, and otherwise
//! reports its findings and goes on. A refusal comes before it writes
//! anything.

use std::fmt::{self, Display, Formatter};

use crate::{
    DeviceName, HostState, IdRange, NON_PUBLIC, Prefix, Range, Settings, Uplinks, merge, nodeaddrs,
    settings::decimal, unusable_uplinks, uplinks, values::PAMIR0,
};

/// Whose `pamir0` the host has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pamir0 {
    /// There is none.
    #[default]
    Absent,
    /// pamird's `pamir0`: a veth whose peer is `up` in the netwall.
    Ours,
    /// Another program's `pamir0`.
    Foreign,
    /// None, while the netwall holds an `up` that is not its peer.
    LoneUp,
}

/// A device as install reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device {
    /// Its index, in its own namespace.
    pub index: u32,
    /// Whether it is a veth.
    pub veth: bool,
    /// The index of its peer, in the peer's namespace.
    pub peer: Option<u32>,
}

/// Whose `pamir0` it is: pamird's when `pamir0` on the host and `up` in the
/// netwall are veths, each naming the other's index as its peer. One end
/// without the other is no end of pamird's veth, since removing either end of a
/// veth removes both.
pub fn pamir0(host: Option<Device>, netwall: Option<Device>) -> Pamir0 {
    match (host, netwall) {
        (None, None) => Pamir0::Absent,
        (Some(host), Some(netwall))
            if host.veth
                && netwall.veth
                && host.peer == Some(netwall.index)
                && netwall.peer == Some(host.index) =>
        {
            Pamir0::Ours
        }
        (Some(_), _) => Pamir0::Foreign,
        (None, Some(_)) => Pamir0::LoneUp,
    }
}

/// A chain of another program's that hooks forwarding with a policy of drop,
/// as `nft list chains` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropChain {
    /// The table's family.
    pub family: String,
    /// The table's name.
    pub table: String,
    /// The chain's name.
    pub chain: String,
    /// The firewall the table's chains look like, where they look like one.
    pub firewall: Option<Firewall>,
}

/// A firewall that install knows by the chains it always makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Firewall {
    /// Docker, which makes `DOCKER-USER` for an operator's own rules.
    Docker,
    /// ufw, which makes `ufw-before-forward` and its siblings.
    Ufw,
}

/// The chains in `nft list chains`'s output that hook forwarding with a policy
/// of drop, in tables that are not Pamir's tables. A table of the `ip6` family
/// is left out, since pods have no IPv6. A table of the `bridge` family is left
/// out too, since it sees only bridged frames and never `pamir0`'s routed
/// packets. Such a chain may drop a pod's packets on the host, and install
/// cannot tell whether its rules let them through, so it reports each, and goes
/// on. A table that holds `DOCKER-USER` looks like one Docker made, and one
/// that holds `ufw-before-forward` looks like one ufw made. The names are a
/// sign and not proof, since a program's chains outlive it.
pub fn drop_chains(listing: &str) -> Vec<DropChain> {
    let mut found = Vec::new();
    let mut chains: Vec<(String, String, String)> = Vec::new();
    let mut table: Option<(String, String)> = None;
    let mut chain: Option<String> = None;
    for line in listing.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["table", family, name, "{"] => {
                table = Some(((*family).to_owned(), (*name).to_owned()));
            }
            ["chain", name, "{"] => {
                chain = Some((*name).to_owned());
                if let Some((family, table)) = &table {
                    chains.push((family.clone(), table.clone(), (*name).to_owned()));
                }
            }
            _ => {
                let forward_drop = line.contains("hook forward") && line.contains("policy drop");
                if let (true, Some((family, name)), Some(chain)) = (forward_drop, &table, &chain)
                    && !name.starts_with("pamir-")
                    && family != "ip6"
                    && family != "bridge"
                {
                    found.push(DropChain {
                        family: family.clone(),
                        table: name.clone(),
                        chain: chain.clone(),
                        firewall: None,
                    });
                }
            }
        }
    }
    for drop in &mut found {
        let holds = |name: &str| {
            chains.iter().any(|(family, table, chain)| {
                *family == drop.family && *table == drop.table && chain == name
            })
        };
        drop.firewall = if holds("DOCKER-USER") {
            Some(Firewall::Docker)
        } else if holds("ufw-before-forward") {
            Some(Firewall::Ufw)
        } else {
            None
        };
    }
    found
}

/// The program at `/usr/local/bin/pamir`, the path the units name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Program {
    /// The program that runs install is there.
    #[default]
    This,
    /// No program is there.
    Missing,
    /// Another program is there.
    Other,
}

/// Host ids that a line of `/etc/passwd`, `/etc/group`, `/etc/subuid`, or
/// `/etc/subgid` gives a name: an account's uid, a group's gid, or a
/// subordinate range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedIds {
    /// The name the line gives.
    pub name: String,
    /// The first id.
    pub first: u32,
    /// The last id, the first again for an account or a group.
    pub last: u32,
}

impl Display for NamedIds {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        if self.first == self.last {
            write!(formatter, "{} ({})", self.name, self.first)
        } else {
            write!(formatter, "{} ({}-{})", self.name, self.first, self.last)
        }
    }
}

/// The id of each line of `/etc/passwd` or `/etc/group`, its third field in
/// both, under the line's name. glibc skips a comment, and a line of NIS's
/// that begins with `+` or `-`, whatever their fields hold, so those name no
/// id here either, nor does a line without a decimal id.
pub fn listed_ids(text: &str) -> Vec<NamedIds> {
    field_ids(text, 1)
}

/// The primary gid of each account of `/etc/passwd`, its fourth field, under
/// the account's name, read as [`listed_ids`] reads the uid.
pub fn primary_gids(passwd: &str) -> Vec<NamedIds> {
    field_ids(passwd, 2)
}

/// The id in the field `after_name` fields after the name, from 0, of each
/// line of `/etc/passwd` or `/etc/group` that names one, under the line's
/// name.
fn field_ids(text: &str, after_name: usize) -> Vec<NamedIds> {
    text.lines()
        .filter(|line| !line.trim_start().starts_with(['#', '+', '-']))
        .filter_map(|line| {
            let mut fields = line.split(':');
            let name = fields.next()?;
            let id = decimal(fields.nth(after_name)?)?;
            Some(NamedIds {
                name: name.to_owned(),
                first: id,
                last: id,
            })
        })
        .collect()
}

/// The range of each line of `/etc/subuid` or `/etc/subgid`,
/// `name:first:count`, under the line's name. A line that is not of that
/// form, or counts no ids, names none. A range past the last id ends there.
pub fn subordinate_ids(text: &str) -> Vec<NamedIds> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split(':');
            let (name, first, count) = (fields.next()?, fields.next()?, fields.next()?);
            let first = decimal(first)?;
            let count = decimal(count)?.checked_sub(1)?;
            Some(NamedIds {
                name: name.to_owned(),
                first,
                last: first.saturating_add(count),
            })
        })
        .collect()
}

/// The facts install read of the host. Under a root other than `/` it reads
/// nothing, and the facts are empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// The host's addresses, routes, and devices.
    pub host: HostState,
    /// Whose `pamir0` it is. It is absent where the host was not read.
    pub pamir0: Pamir0,
    /// The pods' veths in the netwall.
    pub pod_veths: usize,
    /// The accounts' uids, from `/etc/passwd`.
    pub uids: Vec<NamedIds>,
    /// The groups' gids, from `/etc/group`.
    pub gids: Vec<NamedIds>,
    /// The subordinate uids, from `/etc/subuid`.
    pub subordinate_uids: Vec<NamedIds>,
    /// The subordinate gids, from `/etc/subgid`.
    pub subordinate_gids: Vec<NamedIds>,
    /// The forward chains of other programs with a policy of drop.
    pub drop_chains: Vec<DropChain>,
    /// The reason the chains could not be listed, where they could not.
    pub chains_unread: Option<String>,
    /// Whether `nft` is in a directory of systemd's path for services, where
    /// pamird's unit finds it.
    pub nft: bool,
    /// The program at `/usr/local/bin/pamir`.
    pub program: Program,
    /// Whether the host was read at all.
    pub read: bool,
}

/// The settings that install's options name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Requested {
    /// The node's range.
    pub range: Option<Range>,
    /// The node's uplinks.
    pub uplinks: Option<Uplinks>,
    /// The node's id range.
    pub id_range: Option<IdRange>,
    /// Whether the relay may bind a port below 1,024.
    pub low_ports: Option<bool>,
}

/// Install's decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    /// pamird's settings to write.
    pub settings: Settings,
    /// Whether the relay may bind a port below 1,024. The relay's drop-in
    /// for low ports is there exactly where it may, so the drop-in is the
    /// setting's record.
    pub low_ports: bool,
    /// The reasons install writes nothing. Empty where it goes on.
    pub refusals: Vec<String>,
    /// The findings install tells the operator.
    pub reports: Vec<String>,
}

/// One of Pamir's three services.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Service {
    /// pamird.
    Pamird,
    /// The relay.
    Relay,
    /// The registry.
    Registry,
}

impl Service {
    /// The three services, in the order install names them.
    pub const ALL: [Service; 3] = [Service::Pamird, Service::Relay, Service::Registry];

    /// The service's unit.
    pub fn unit(self) -> &'static str {
        match self {
            Service::Pamird => "pamird.service",
            Service::Relay => "pamir-relay.service",
            Service::Registry => "pamir-registry.service",
        }
    }
}

/// A unit, as `systemctl show` reports it before install acts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnitState {
    /// Whether its service runs.
    pub running: bool,
    /// The microsecond, since the epoch, at which its service's main process
    /// started, where systemd gave one.
    pub started: Option<i64>,
    /// Whether systemd holds an older copy of the unit or a drop-in than the
    /// files hold, or has not loaded the unit at all.
    pub stale: bool,
}

/// The units as `systemctl show` reports them before install acts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    /// The three services, in the order of [`Service::ALL`].
    pub services: [UnitState; 3],
    /// containerd, whose drop-in install writes.
    pub containerd: UnitState,
}

impl Shown {
    /// The units as install takes them where it could not ask systemd: each
    /// stale, and each service running since a time before any change, so
    /// that the commands reload and restart everything. A restart of a
    /// service that does not run does nothing, and the commands start it
    /// after.
    pub const UNASKED: Shown = Shown {
        services: [UNASKED_UNIT; 3],
        containerd: UNASKED_UNIT,
    };
}

/// A unit as install takes it where it could not ask systemd.
const UNASKED_UNIT: UnitState = UnitState {
    running: true,
    started: None,
    stale: true,
};

/// Reads what `systemctl show` printed of the properties `MainPID`,
/// `NeedDaemonReload`, `LoadState`, and `ExecMainStartTimestamp`, in UTC to the
/// microsecond, for the three services in the order of [`Service::ALL`] and
/// then containerd. systemctl shows each unit's properties with a blank line
/// between units. A process number of 0 is no process.
pub fn units_shown(shown: &str) -> Shown {
    let mut blocks = shown.split("\n\n");
    let mut next = || {
        let block = blocks.next().unwrap_or_default();
        let property = |name: &str| {
            block
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
                .unwrap_or_default()
                .trim()
        };
        let process: u32 = property("MainPID").parse().unwrap_or(0);
        UnitState {
            running: process != 0,
            started: utc_microseconds(property("ExecMainStartTimestamp")),
            stale: property("NeedDaemonReload") == "yes" || property("LoadState") == "not-found",
        }
    };
    let services = [next(), next(), next()];
    Shown {
        services,
        containerd: next(),
    }
}

/// The microseconds since the epoch of a time as systemctl shows it in UTC
/// to the microsecond, such as `Mon 2026-12-07 15:55:00.250000 UTC`, or none
/// where it shows none.
fn utc_microseconds(shown: &str) -> Option<i64> {
    let mut words = shown.split_whitespace();
    let (_, date, time) = (words.next()?, words.next()?, words.next()?);
    let mut date = date.split('-').map(str::parse::<i64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let (time, microsecond) = time.split_once('.')?;
    let microsecond: i64 = microsecond.parse().ok()?;
    let mut time = time.split(':').map(str::parse::<i64>);
    let (hour, minute, second) = (time.next()?.ok()?, time.next()?.ok()?, time.next()?.ok()?);
    // The days since 1970-01-01 of a day of the proleptic Gregorian
    // calendar, from a year that begins in March, so that a leap day ends it.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year - era * 400;
    let of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let of_cycle = of_era * 365 + of_era / 4 - of_era / 100 + of_year;
    let days = era * 146_097 + of_cycle - 719_468;
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second;
    Some(seconds * 1_000_000 + microsecond)
}

/// The plan of what install has systemd do under `/`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServicePlan {
    /// Whether systemd reads the units again.
    pub reload: bool,
    /// The running services to restart.
    pub restart: Vec<Service>,
}

/// One command of `systemctl` that carries a plan out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// The command's arguments.
    pub arguments: Vec<&'static str>,
    /// The services it restarts.
    pub restarts: Vec<Service>,
    /// The words install says once the command is done.
    pub done: String,
}

impl Step {
    /// The command, as an operator would type it.
    pub fn command(&self) -> String {
        format!("`systemctl {}`", self.arguments.join(" "))
    }
}

impl ServicePlan {
    /// The commands that carry the plan out, in order, each to be run only once
    /// the one before it has succeeded.
    ///
    /// pamird is restarted and started alone, and the other two only after it.
    /// Each unit says when it is ready, so `systemctl` returns from pamird's
    /// start once pamird is ready to tell the others what to hold, and fails
    /// where pamird does not start. The relay and the registry then run on as
    /// they were, and the relay goes on carrying the pods' connections. Named
    /// in one command, all three would be stopped before pamird was started.
    pub fn steps(&self) -> Vec<Step> {
        let mut steps = Vec::new();
        if self.reload {
            steps.push(Step {
                arguments: vec!["daemon-reload"],
                restarts: Vec::new(),
                done: "Reloaded systemd's units.".to_owned(),
            });
        }
        if self.restart.contains(&Service::Pamird) {
            steps.push(Step {
                arguments: vec!["try-restart", Service::Pamird.unit()],
                restarts: vec![Service::Pamird],
                done: "Restarted pamird.service.".to_owned(),
            });
        }
        steps.push(Step {
            arguments: vec!["enable", "--now", Service::Pamird.unit()],
            restarts: Vec::new(),
            done: "pamird is enabled and running.".to_owned(),
        });
        let others: Vec<Service> = self
            .restart
            .iter()
            .copied()
            .filter(|service| *service != Service::Pamird)
            .collect();
        if !others.is_empty() {
            let units: Vec<&str> = others.iter().map(|service| service.unit()).collect();
            steps.push(Step {
                done: format!("Restarted {}.", units.join(" and ")),
                arguments: [vec!["try-restart"], units].concat(),
                restarts: others,
            });
        }
        steps.push(Step {
            arguments: vec![
                "enable",
                "--now",
                Service::Relay.unit(),
                Service::Registry.unit(),
            ],
            restarts: Vec::new(),
            done: "pamir-relay and pamir-registry are enabled and running.".to_owned(),
        });
        steps
    }

    /// Takes each step in order with `take`, and says what they did. It stops
    /// at the first that fails, so where pamird does not start, the relay and
    /// the registry are left as they were, and gives the error and how the
    /// services then stand.
    pub fn carry_out<E>(
        &self,
        mut take: impl FnMut(&Step) -> Result<(), E>,
    ) -> Result<String, (E, String)> {
        let mut said = Vec::new();
        for (number, step) in self.steps().into_iter().enumerate() {
            take(&step).map_err(|error| (error, self.stopped_at(Some(number))))?;
            said.push(step.done);
        }
        Ok(said.join(" "))
    }

    /// Says how the services stand once a step failed, the one at `failed`, or
    /// before the first where that is none: what the steps before it did, which
    /// services its own restart may have left stopped, and which run on as they
    /// were, with the command that restarts them.
    pub fn stopped_at(&self, failed: Option<usize>) -> String {
        let units = |steps: &[Step]| {
            steps
                .iter()
                .flat_map(|step| &step.restarts)
                .map(|service| service.unit())
                .collect::<Vec<_>>()
        };
        let steps = self.steps();
        let (did, left) = steps.split_at(failed.unwrap_or(0).min(steps.len()));
        let (tried, untried) = left.split_at(left.len().min(usize::from(failed.is_some())));
        let mut said: Vec<String> = did.iter().map(|step| step.done.clone()).collect();
        // systemd stops a service before it starts it again.
        let tried = units(tried);
        if !tried.is_empty() {
            said.push(format!(
                "The restart failed, and may have left these stopped: {}. `systemctl status` says.",
                tried.join(", ")
            ));
        }
        said.push("Fix the error, and run install again.".to_owned());
        // Once systemd has reloaded, a second run cannot tell that a service is
        // due for its unit alone. pamird is not among these: its own restart
        // is the step after the reload.
        let reloaded = did
            .iter()
            .any(|step| step.arguments.first() == Some(&"daemon-reload"));
        let untried = units(untried);
        if reloaded && !untried.is_empty() {
            said.push(format!(
                "Then, unless it says that it restarted them, run `systemctl try-restart {}`. They \
                 run on with the program and the settings they started from.",
                untried.join(" ")
            ));
        }
        said.join(" ")
    }
}

/// Plans what systemd does under `/`, from what systemd reported of each
/// unit and the microsecond at which a file each service reads last changed.
/// A running service is restarted where systemd holds a stale copy of its
/// unit, since a service started since the change still runs the copy, where
/// a file it reads changed at or after the microsecond it started, or where
/// systemd gave no start. The plan rests on systemd's state and the files
/// alone, so a run after a failed one plans again what a changed file asks for.
/// It does not plan again what only a stale unit asked for, since the first run
/// had systemd reload.
pub fn plan_services(shown: &Shown, changed: [Option<i64>; 3]) -> ServicePlan {
    let reload = shown.containerd.stale || shown.services.iter().any(|unit| unit.stale);
    let restart = Service::ALL
        .into_iter()
        .zip(shown.services.iter().zip(changed))
        .filter(|(_, (unit, changed))| {
            unit.running
                && (unit.stale
                    || unit
                        .started
                        .is_none_or(|started| changed.is_some_and(|changed| changed >= started)))
        })
        .map(|(service, _)| service)
        .collect();
    ServicePlan { reload, restart }
}

/// The commands that make the relay's user and carry `plan` out, for an
/// operator who runs them, in one line.
pub fn plan_commands(plan: &ServicePlan) -> String {
    let mut commands = vec!["`systemd-sysusers /etc/sysusers.d/pamir.conf`".to_owned()];
    commands.extend(plan.steps().iter().map(Step::command));
    format!(
        "To start the services with the changes, run {}. Run each only once the one before it has \
         succeeded: the relay and the registry are told what to hold by a pamird that runs.",
        commands.join(", then ")
    )
}

/// The routes and addresses that take a range: any route that overlaps it
/// and does not leave by `pamir0`, and any address inside it. A route that
/// holds the range takes it too: the pods' return route, being longer,
/// would cut the host off from the part of the route's network inside the
/// range, a tailnet's `10.0.0.0/8` say. A default route and the halves of the
/// internet name no network, and take nothing. A route with no device, over
/// a nexthop object, is not a route of `pamir0`, and takes a range.
pub fn taking(range: Range, host: &HostState) -> Vec<Prefix> {
    let pamir0: Vec<u32> = host
        .devices
        .iter()
        .filter_map(|(index, name)| (name == PAMIR0).then_some(*index))
        .collect();
    let mut found: Vec<Prefix> = host
        .routes
        .iter()
        .filter(|route| {
            let destination = route.destination;
            let overlaps =
                range.prefix().contains(destination) || destination.contains(range.prefix());
            let pamir0s = !route.devices.is_empty()
                && route.devices.iter().all(|device| pamir0.contains(device));
            overlaps && destination.length() > 1 && !pamir0s
        })
        .map(|route| route.destination)
        .collect();
    found.extend(
        host.addresses
            .iter()
            .filter(|address| {
                range.prefix().contains_address(address.local) && !pamir0.contains(&address.device)
            })
            .map(|address| Prefix::address(address.local)),
    );
    found.sort();
    found.dedup();
    found
}

/// Decides install's settings, refusals, and reports from what it read,
/// what pamird's settings file holds, whether the relay's drop-in for low
/// ports was found, and what it was asked. If the settings file is missing,
/// pamird uses the default of each setting, so the range in force is the
/// default range.
pub fn decide(
    facts: &Facts,
    file: Option<&Settings>,
    low_ports_found: bool,
    requested: &Requested,
) -> Decision {
    let mut refusals = Vec::new();
    let mut reports = Vec::new();
    let kept = file.map(|settings| settings.range);
    let in_force = kept.unwrap_or(Range::DEFAULT);
    // A range the settings file keeps may have been taken since, and only
    // an operator who names another can move the node off it. A range
    // given now, or the default, is refused where a route takes it.
    let range = match (requested.range, kept) {
        (None, Some(kept)) => {
            let taken = taking(kept, &facts.host);
            if !taken.is_empty() {
                reports.push(format!(
                    "the range {kept} is taken by {}: name another with --range",
                    list(&taken)
                ));
            }
            kept
        }
        (Some(_), _) | (None, None) => {
            let range = requested.range.unwrap_or(Range::DEFAULT);
            let taken = taking(range, &facts.host);
            if !taken.is_empty() {
                refusals.push(format!(
                    "the range {range} is taken by {}: name another with --range",
                    list(&taken)
                ));
            }
            range
        }
    };
    if in_force != range && facts.pod_veths > 0 {
        refusals.push(format!(
            "the range cannot change while pods have a veth in the netwall ({}): stop them \
             first",
            facts.pod_veths
        ));
    }
    // A settings file that names no id range keeps none, so the default is
    // checked as if it were chosen now.
    let kept_id_range = file.and_then(|settings| settings.id_range);
    let id_range = requested
        .id_range
        .or(kept_id_range)
        .unwrap_or(IdRange::DEFAULT);
    let kept = requested.id_range.is_none() && kept_id_range.is_some();
    check_ids(facts, id_range, kept, &mut refusals, &mut reports);
    let settings = Settings {
        range,
        uplinks: requested
            .uplinks
            .clone()
            .or_else(|| file.map(|settings| settings.uplinks.clone()))
            .unwrap_or(Uplinks::DefaultRoutes),
        id_range: Some(id_range),
    };
    if facts.read {
        check_host(facts, &settings, &mut refusals, &mut reports);
    }
    Decision {
        settings,
        low_ports: requested.low_ports.unwrap_or(low_ports_found),
        refusals,
        reports,
    }
}

/// Refuses an id range that holds an account's uid or a group's gid, since a
/// pod's process would then share an id with that account or group, and
/// could reach the files it owns, however the range came to be chosen. An id
/// range that a subordinate range overlaps is refused where it is named or
/// is the default, and only reported where `pamird.conf` keeps it, as a
/// kept address range that a route has taken since is. A subordinate range
/// is only handed out, and clashes only where its ids are used, while a
/// refusal would keep the operator from upgrading until every pod stops.
fn check_ids(
    facts: &Facts,
    id_range: IdRange,
    kept: bool,
    refusals: &mut Vec<String>,
    reports: &mut Vec<String>,
) {
    for (held, what, file, subordinate) in [
        (&facts.uids, "holds the uid of", "/etc/passwd", false),
        (
            &facts.gids,
            "holds the gid of",
            "/etc/group or /etc/passwd",
            false,
        ),
        (
            &facts.subordinate_uids,
            "overlaps the subordinate uids of",
            "/etc/subuid",
            true,
        ),
        (
            &facts.subordinate_gids,
            "overlaps the subordinate gids of",
            "/etc/subgid",
            true,
        ),
    ] {
        // An account and its own group often have one name and one id.
        let mut inside: Vec<&NamedIds> = Vec::new();
        for ids in held {
            if ids.first <= id_range.last()
                && id_range.first() <= ids.last
                && !inside.contains(&ids)
            {
                inside.push(ids);
            }
        }
        if inside.is_empty() {
            continue;
        }
        let finding = format!(
            "the id range {id_range} {what} {}, from {file}: name another with --id-range",
            list(&inside)
        );
        if subordinate && kept {
            reports.push(finding);
        } else {
            refusals.push(finding);
        }
    }
}

/// The checks of a host that install read.
fn check_host(
    facts: &Facts,
    settings: &Settings,
    refusals: &mut Vec<String>,
    reports: &mut Vec<String>,
) {
    match facts.pamir0 {
        Pamir0::Foreign => refusals.push(
            "the host has a device named pamir0 that pamird did not make, and pamird touches \
             none it did not make"
                .to_owned(),
        ),
        Pamir0::LoneUp => refusals.push(
            "the netwall's namespace has a device named up that pamird did not make, with no \
             pamir0 on the host, and pamird touches none it did not make"
                .to_owned(),
        ),
        Pamir0::Absent | Pamir0::Ours => {}
    }
    if !facts.nft {
        refusals.push(
            "nft is in none of /usr/local/sbin, /usr/local/bin, /usr/sbin, /usr/bin, /sbin, and \
             /bin, where pamird's unit finds programs, and pamird applies its tables with it"
                .to_owned(),
        );
    }
    match facts.program {
        Program::Missing => refusals.push(
            "/usr/local/bin/pamir is missing, and the units run the program from there: copy \
             this program there, and run install from it"
                .to_owned(),
        ),
        Program::Other => refusals.push(
            "this program is not /usr/local/bin/pamir, which the units run: run install from \
             /usr/local/bin/pamir"
                .to_owned(),
        ),
        Program::This => {}
    }
    // A default route counts here whatever its device's name, since a name
    // Pamir does not take is reported apart.
    let by_default_routes = uplinks(&Uplinks::DefaultRoutes, &facts.host);
    let unusable = unusable_uplinks(&facts.host);
    if by_default_routes.is_empty() && unusable.is_empty() {
        reports.push(
            "the host has no IPv4 default route: internet pods will have no internet".to_owned(),
        );
    }
    if !unusable.is_empty() {
        reports.push(format!(
            "a default route leaves by {}, a device whose name Pamir does not take, so pods do \
             not leave by it: rename the device",
            list(&unusable)
        ));
    }
    let found = uplinks(&settings.uplinks, &facts.host);
    let (present, missing): (Vec<DeviceName>, Vec<DeviceName>) =
        found.iter().cloned().partition(|name| {
            facts
                .host
                .devices
                .values()
                .any(|device| device == name.as_str())
        });
    if !present.is_empty() {
        reports.push(format!("pods leave the host by {}", list(&present)));
    }
    for name in &missing {
        reports.push(format!("the uplink {name} is not on the host now"));
    }
    // A device whose name Pamir does not take cannot be named among the
    // uplinks.
    let wide = wide_devices(&facts.host, &found)
        .into_iter()
        .filter(|(device, _)| device.parse::<DeviceName>().is_ok());
    for (device, share) in wide {
        reports.push(format!(
            "the routes by {device} cover {share}% of the IPv4 addresses, but {device} is not an \
             uplink, so pods reach none of them: name {device} among the uplinks to send pods \
             through it"
        ));
    }
    let blocked: Vec<Prefix> = nodeaddrs(&facts.host)
        .into_iter()
        .filter(|prefix| !NON_PUBLIC.iter().any(|block| block.contains(*prefix)))
        .collect();
    if !blocked.is_empty() {
        reports.push(format!(
            "pods will reach none of the host's own public addresses and subnets, {}, but \
             through an opening",
            list(&blocked)
        ));
    }
    if let Some(reason) = &facts.chains_unread {
        reports.push(format!(
            "the other programs' forward chains could not be listed, so a firewall that drops \
             pamir0's traffic goes unseen: {reason}"
        ));
    }
    for chain in &facts.drop_chains {
        let hint = match chain.firewall {
            Some(Firewall::Docker) => {
                ". The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j \
                 ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate \
                 RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they \
                 are saved"
            }
            Some(Firewall::Ufw) => {
                ". The table looks like one ufw made: `ufw route allow in on pamir0` lets it through"
            }
            None => "",
        };
        reports.push(format!(
            "the chain {} of table {} {} drops forwarded packets by default: it must let \
             pamir0's traffic through{hint}",
            chain.chain, chain.family, chain.table
        ));
    }
}

/// The devices other than the uplinks and `pamir0` whose routes, in any
/// table, together cover at least half the IPv4 addresses, each with the
/// share they cover in percent. Such a device is a tunnel that carries the
/// host's traffic without a default route, as a VPN that leaves out the
/// private ranges splits the internet into many prefixes. `routed` holds
/// its routes, so pods reach none of those addresses.
fn wide_devices(host: &HostState, uplinks: &[DeviceName]) -> Vec<(String, u64)> {
    let mut found = Vec::new();
    for (index, name) in &host.devices {
        if name == PAMIR0 || uplinks.iter().any(|uplink| uplink.as_str() == name) {
            continue;
        }
        // A route counts toward each of its devices where none of them is an
        // uplink, since pods then reach none of its addresses.
        let is_uplink = |device: &u32| {
            host.devices
                .get(device)
                .is_some_and(|name| uplinks.iter().any(|uplink| uplink.as_str() == name))
        };
        let covered = merge(
            host.routes
                .iter()
                .filter(|route| route.devices.contains(index))
                .filter(|route| !route.devices.iter().any(is_uplink))
                .map(|route| route.destination),
        );
        let addresses: u64 = covered
            .iter()
            .map(|prefix| 1_u64 << (32 - u32::from(prefix.length())))
            .sum();
        if addresses >= 1 << 31 {
            found.push((name.clone(), (addresses * 100) >> 32));
        }
    }
    found
}

/// Prefixes, device names, or named ids as a list of text.
fn list(items: &[impl Display]) -> String {
    items
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

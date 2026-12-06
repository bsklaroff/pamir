use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netwall::{HostTable, NetwallTable, Opened, Range, Side};
use serde_json::Value;

use crate::{new_namespace, nft};

/// The table `name`, as the kernel holds it, read from `nft`'s JSON
/// listing, whose shape does not change with `nft`'s version: each chain
/// with how many rules it holds, and each set with its entries.
fn held(name: &str) -> Result<String, Box<dyn Error>> {
    let listing: Value = serde_json::from_str(&nft(&["-j", "list", "table", "inet", name], "")?)?;
    let objects = listing["nftables"].as_array().ok_or("no nftables list")?;
    let mut rules: Vec<(String, usize)> = Vec::new();
    let mut sets = Vec::new();
    for object in objects {
        if let Some(chain) = object["chain"]["name"].as_str() {
            rules.push((chain.to_owned(), 0));
        }
        if let Some(chain) = object["rule"]["chain"].as_str()
            && let Some(counted) = rules.iter_mut().find(|(name, _)| name == chain)
        {
            counted.1 += 1;
        }
        if let Some(set) = object["set"]["name"].as_str() {
            let entries: Vec<String> = object["set"]["elem"]
                .as_array()
                .map(|entries| entries.iter().map(entry).collect())
                .unwrap_or_default();
            if entries.is_empty() {
                sets.push(format!("set {set}: none"));
            } else {
                sets.push(format!("set {set}: {}", entries.join(", ")));
            }
        }
    }
    let mut text = String::new();
    for (chain, count) in rules {
        writeln!(text, "chain {chain}: rules {count}")?;
    }
    for set in sets {
        writeln!(text, "{set}")?;
    }
    Ok(text)
}

/// A set's entry, as `nft`'s JSON gives it, in the text of a rendered table.
fn entry(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Object(object) => {
            if let Some(prefix) = object.get("prefix") {
                format!("{}/{}", entry(&prefix["addr"]), entry(&prefix["len"]))
            } else if let Some(Value::Array(range)) = object.get("range") {
                range.iter().map(entry).collect::<Vec<_>>().join("-")
            } else if let Some(Value::Array(parts)) = object.get("concat") {
                parts.iter().map(entry).collect::<Vec<_>>().join(" . ")
            } else if let Some(inner) = object.get("elem") {
                entry(&inner["val"])
            } else {
                value.to_string()
            }
        }
        Value::Null | Value::Bool(_) | Value::Array(_) => value.to_string(),
    }
}

/// The plain listing of the table `name`, with its name taken out, so that
/// the listings of a table under its two names compare.
fn listed(name: &str) -> Result<String, Box<dyn Error>> {
    Ok(nft(&["list", "table", "inet", name], "")?.replace(name, "NAME"))
}

/// `nft` takes each table as rendered: for the default range with every set
/// empty, for spike 40's host with every set filled and openings that
/// overlap, and for another range with no forwarding rule. The two names of
/// a table load beside each other, and the kernel lists one table the same
/// under both names. For the filled tables, the kernel holds as many rules
/// in each chain as the rendering gives, and each set's entries as
/// rendered: `opened` with no entry inside another.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn nft_takes_each_rendered_table() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let default = Range::DEFAULT;
    let other: Range = "172.31.0.0/16".parse()?;
    let opened = vec![
        Opened {
            source: "10.250.1.1".parse()?,
            destination: "45.1.1.7".parse()?,
            port: 80,
        },
        Opened {
            source: "10.250.3.5".parse()?,
            destination: "10.1.2.3".parse()?,
            port: 443,
        },
        Opened {
            source: "10.250.3.0/24".parse()?,
            destination: "10.1.2.3".parse()?,
            port: 443,
        },
        Opened {
            source: "10.250.0.0/16".parse()?,
            destination: "10.1.2.3".parse()?,
            port: 443,
        },
        Opened {
            source: "10.250.0.0/16".parse()?,
            destination: "10.1.0.0/24".parse()?,
            port: 8080,
        },
        Opened {
            source: "10.250.255.255".parse()?,
            destination: "10.1.0.0/16".parse()?,
            port: 8080,
        },
    ];
    let [empty_netwall, filled_netwall, other_netwall] = [
        NetwallTable {
            resolver: default.resolver(),
            nodeaddrs: Vec::new(),
            denied: Vec::new(),
            routed: Vec::new(),
            opened: Vec::new(),
        },
        NetwallTable {
            resolver: default.resolver(),
            nodeaddrs: vec!["45.1.1.0/24".parse()?, "45.1.1.2".parse()?],
            denied: vec!["93.184.216.34".parse()?, "151.101.0.0/24".parse()?],
            routed: vec![
                "45.1.1.0/24".parse()?,
                "100.100.1.0/30".parse()?,
                "104.16.0.0/24".parse()?,
                "151.101.0.0/24".parse()?,
                "172.17.0.0/16".parse()?,
                "172.30.1.0/30".parse()?,
            ],
            opened: opened.clone(),
        },
        NetwallTable {
            resolver: other.resolver(),
            nodeaddrs: Vec::new(),
            denied: Vec::new(),
            routed: Vec::new(),
            opened: Vec::new(),
        },
    ];
    let [empty_host, filled_host, other_host] = [
        HostTable {
            range: default,
            opened: Vec::new(),
            uplinks: Vec::new(),
            forwarding_rule: true,
        },
        HostTable {
            range: default,
            opened,
            uplinks: vec!["wan0".parse()?],
            forwarding_rule: true,
        },
        HostTable {
            range: other,
            opened: Vec::new(),
            uplinks: vec!["eth0".parse()?, "eth1".parse()?],
            forwarding_rule: false,
        },
    ];
    nft(&["-f", "-"], &filled_netwall.render(Side::A))?;
    nft(&["-f", "-"], &filled_netwall.render(Side::B))?;
    assert_eq!(listed("pamir-netwall-a")?, listed("pamir-netwall-b")?);
    nft(&["-f", "-"], &empty_netwall.render(Side::A))?;
    assert_snapshot!(held("pamir-netwall-b")?, @"
    chain prerouting: rules 1
    chain forward: rules 10
    chain input: rules 1
    set nonpublic: 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 168.63.129.16, 169.254.0.0/16, 172.16.0.0/12, 192.0.0.0/24, 192.0.2.0/24, 192.88.99.0/24, 192.168.0.0/16, 198.18.0.0/15, 198.51.100.0/24, 203.0.113.0/24, 224.0.0.0/3
    set nodeaddrs: 45.1.1.0/24
    set denied: 93.184.216.34, 151.101.0.0/24
    set routed: 45.1.1.0/24, 100.100.1.0/30, 104.16.0.0/24, 151.101.0.0/24, 172.17.0.0/16, 172.30.1.0/30
    set opened: 10.250.0.0/16 . 10.1.0.0/24 . 8080, 10.250.0.0/16 . 10.1.2.3 . 443, 10.250.1.1 . 45.1.1.7 . 80, 10.250.255.255 . 10.1.1.0/24 . 8080, 10.250.255.255 . 10.1.2.0/23 . 8080, 10.250.255.255 . 10.1.4.0/22 . 8080, 10.250.255.255 . 10.1.8.0/21 . 8080, 10.250.255.255 . 10.1.16.0/20 . 8080, 10.250.255.255 . 10.1.32.0/19 . 8080, 10.250.255.255 . 10.1.64.0/18 . 8080, 10.250.255.255 . 10.1.128.0/17 . 8080
    ");
    nft(&["-f", "-"], &other_netwall.render(Side::A))?;
    nft(&["-f", "-"], &filled_host.render(Side::A))?;
    nft(&["-f", "-"], &filled_host.render(Side::B))?;
    assert_eq!(listed("pamir-host-a")?, listed("pamir-host-b")?);
    nft(&["-f", "-"], &empty_host.render(Side::A))?;
    assert_snapshot!(held("pamir-host-b")?, @"
    chain input: rules 2
    chain nat: rules 1
    chain forward: rules 3
    set opened: 10.250.0.0/16 . 10.1.0.0/24 . 8080, 10.250.0.0/16 . 10.1.2.3 . 443, 10.250.1.1 . 45.1.1.7 . 80, 10.250.255.255 . 10.1.1.0/24 . 8080, 10.250.255.255 . 10.1.2.0/23 . 8080, 10.250.255.255 . 10.1.4.0/22 . 8080, 10.250.255.255 . 10.1.8.0/21 . 8080, 10.250.255.255 . 10.1.16.0/20 . 8080, 10.250.255.255 . 10.1.32.0/19 . 8080, 10.250.255.255 . 10.1.64.0/18 . 8080, 10.250.255.255 . 10.1.128.0/17 . 8080
    set uplinks: wan0
    ");
    nft(&["-f", "-"], &other_host.render(Side::A))?;
    Ok(())
}

/// A load under a name that holds a table already replaces that table, and adds
/// nothing to it: `opened` is empty, and no chain holds a rule twice. Both
/// names hold a table after a crash between a load's two transactions, so the
/// next load meets one. An opening that was removed must not stay open, and no
/// rule may stand twice.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn a_load_replaces_the_table_under_its_name() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let range = Range::DEFAULT;
    let opened = NetwallTable {
        resolver: range.resolver(),
        nodeaddrs: Vec::new(),
        denied: Vec::new(),
        routed: Vec::new(),
        opened: vec![Opened {
            source: "10.250.1.1".parse()?,
            destination: "10.1.2.3".parse()?,
            port: 443,
        }],
    };
    let closed = NetwallTable {
        opened: Vec::new(),
        ..opened.clone()
    };
    nft(&["-f", "-"], &opened.render(Side::A))?;
    nft(&["-f", "-"], &opened.render(Side::B))?;
    nft(&["-f", "-"], &closed.render(Side::A))?;
    assert_snapshot!(held("pamir-netwall-a")?, @"
    chain prerouting: rules 1
    chain forward: rules 10
    chain input: rules 1
    set nonpublic: 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 168.63.129.16, 169.254.0.0/16, 172.16.0.0/12, 192.0.0.0/24, 192.0.2.0/24, 192.88.99.0/24, 192.168.0.0/16, 198.18.0.0/15, 198.51.100.0/24, 203.0.113.0/24, 224.0.0.0/3
    set nodeaddrs: none
    set denied: none
    set routed: none
    set opened: none
    ");
    Ok(())
}

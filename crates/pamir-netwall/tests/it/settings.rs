use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netwall::{Settings, Uplinks};

/// A file with every key and comments reads, and its settings
/// written out read back as the same. Each refusal names its line, so an
/// operator who edits the file by hand finds the mistake. `default` alone
/// means every device of a default route, and in a list of names it is
/// refused, as Linux refuses it and `all` as a device's name. An option's
/// value reads with spaces around it, as a line's value does.
#[test]
fn reads_the_settings_file() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    writeln!(outcomes, "the defaults:\n{}", Settings::default().to_text())?;

    let settings: Settings =
        "# a comment\n\nrange = 172.31.0.0/16\n  uplinks = eth0,wlan0  \n# another\n".parse()?;
    writeln!(outcomes, "every key:\n{}", settings.to_text())?;
    assert_eq!(settings.to_text().parse::<Settings>()?, settings);
    assert_eq!(
        Settings::default().to_text().parse::<Settings>()?.uplinks,
        Uplinks::DefaultRoutes
    );

    for text in [
        "range 10.250.0.0/16\n",
        "range = 10.250.0.0/24\n",
        "range = 45.1.0.0/16\n",
        "# fine\nrange = 10.250.0.0/16\nrange = 10.251.0.0/16\n",
        "uplink = eth0\n",
        "uplinks = eth0, eth0\n",
        "uplinks = eth0,\n",
        "uplinks = a-device-name-too-long\n",
        "uplinks = wg0:1\n",
        "uplinks = wan\"0\n",
        "uplinks = e*\n",
        "uplinks = default\n",
        "uplinks = eth0, default\n",
        "uplinks = all\n",
    ] {
        match text.parse::<Settings>() {
            Ok(settings) => writeln!(outcomes, "{text:?} -> read: {settings:?}")?,
            Err(error) => writeln!(outcomes, "{text:?} -> {error}")?,
        }
    }
    writeln!(
        outcomes,
        "an option's value with spaces around it: {:?}",
        " default ".parse::<Uplinks>()
    )?;
    assert_snapshot!(outcomes, @r##"
    the defaults:
    # pamird's settings for this node. `pamir install` writes them and keeps
    # them during every upgrade. pamird reads them when it starts.
    range = 10.250.0.0/16
    uplinks = default

    every key:
    # pamird's settings for this node. `pamir install` writes them and keeps
    # them during every upgrade. pamird reads them when it starts.
    range = 172.31.0.0/16
    uplinks = eth0, wlan0

    "range 10.250.0.0/16\n" -> line 1: not `key = value`
    "range = 10.250.0.0/24\n" -> line 1: 10.250.0.0/24 is not a /16
    "range = 45.1.0.0/16\n" -> line 1: 45.1.0.0/16 is outside 10.0.0.0/8, 100.64.0.0/10, 172.16.0.0/12, and 192.168.0.0/16
    "# fine\nrange = 10.250.0.0/16\nrange = 10.251.0.0/16\n" -> line 3: `range` is given twice
    "uplink = eth0\n" -> line 1: `uplink` is not a setting: the settings are `range` and `uplinks`
    "uplinks = eth0, eth0\n" -> line 1: `eth0` is named twice
    "uplinks = eth0,\n" -> line 1: `` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    "uplinks = a-device-name-too-long\n" -> line 1: `a-device-name-too-long` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    "uplinks = wg0:1\n" -> line 1: `wg0:1` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    "uplinks = wan\"0\n" -> line 1: `wan"0` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    "uplinks = e*\n" -> line 1: `e*` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    "uplinks = default\n" -> read: Settings { range: Range(Prefix { network: 10.250.0.0, length: 16 }), uplinks: DefaultRoutes }
    "uplinks = eth0, default\n" -> line 1: `default` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    "uplinks = all\n" -> line 1: `all` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    an option's value with spaces around it: Ok(DefaultRoutes)
    "##);
    Ok(())
}

use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netwall::{Settings, Uplinks};

/// A file with every key and comments reads, and its settings
/// written out read back as the same. Each refusal names its line, so an
/// operator who edits the file by hand finds the mistake. `default` alone
/// means every device of a default route, and in a list of names it is
/// refused, as Linux refuses it and `all` as a device's name. An option's
/// value reads with spaces around it, as a line's value does. An id range is
/// refused where it does not begin and end with a whole block of 65,536 ids, or
/// holds 0 or 4294967295.
#[test]
fn reads_the_settings_file() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    writeln!(outcomes, "the defaults:\n{}", Settings::default().to_text())?;

    let settings: Settings =
        "# a comment\n\nrange = 172.31.0.0/16\n  uplinks = eth0,wlan0  \n# another\n\
         id_range = 3000041472-3000172543\n"
            .parse()?;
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
        "id_range = 2113929216-2113994750\n",
        "id_range = 2113929217-2113994751\n",
        "id_range = 0-65535\n",
        "id_range = 4294901760-4294967295\n",
        "id_range = 2113994751-2113929216\n",
        "id_range = 2113929216\n",
        "id_range = 2113929216-2113994751\nid_range = 2113994752-2114060287\n",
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
    id_range = 2113929216-2130706431

    every key:
    # pamird's settings for this node. `pamir install` writes them and keeps
    # them during every upgrade. pamird reads them when it starts.
    range = 172.31.0.0/16
    uplinks = eth0, wlan0
    id_range = 3000041472-3000172543

    "range 10.250.0.0/16\n" -> line 1: not `key = value`
    "range = 10.250.0.0/24\n" -> line 1: 10.250.0.0/24 is not a /16
    "range = 45.1.0.0/16\n" -> line 1: 45.1.0.0/16 is outside 10.0.0.0/8, 100.64.0.0/10, 172.16.0.0/12, and 192.168.0.0/16
    "# fine\nrange = 10.250.0.0/16\nrange = 10.251.0.0/16\n" -> line 3: `range` is given twice
    "uplink = eth0\n" -> line 1: `uplink` is not a setting: the settings are `range`, `uplinks`, and `id_range`
    "uplinks = eth0, eth0\n" -> line 1: `eth0` is named twice
    "uplinks = eth0,\n" -> line 1: `` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    "uplinks = a-device-name-too-long\n" -> line 1: `a-device-name-too-long` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    "uplinks = wg0:1\n" -> line 1: `wg0:1` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    "uplinks = wan\"0\n" -> line 1: `wan"0` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    "uplinks = e*\n" -> line 1: `e*` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    "uplinks = default\n" -> read: Settings { range: Range(Prefix { network: 10.250.0.0, length: 16 }), uplinks: DefaultRoutes, id_range: None }
    "uplinks = eth0, default\n" -> line 1: `default` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    "uplinks = all\n" -> line 1: `all` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for every device of a default route
    "id_range = 2113929216-2113994750\n" -> line 1: the id range 2113929216-2113994750 is not whole blocks of 65,536 ids, each beginning at a multiple of 65,536
    "id_range = 2113929217-2113994751\n" -> line 1: the id range 2113929217-2113994751 is not whole blocks of 65,536 ids, each beginning at a multiple of 65,536
    "id_range = 0-65535\n" -> line 1: the id range 0-65535 holds 0, root's id
    "id_range = 4294901760-4294967295\n" -> line 1: the id range 4294901760-4294967295 holds 4294967295, the id that means no id
    "id_range = 2113994751-2113929216\n" -> line 1: the id range 2113994751-2113929216 ends before it begins
    "id_range = 2113929216\n" -> line 1: `2113929216` is not an id range: the first and the last id, in decimal, joined by `-`
    "id_range = 2113929216-2113994751\nid_range = 2113994752-2114060287\n" -> line 2: `id_range` is given twice
    an option's value with spaces around it: Ok(DefaultRoutes)
    "##);
    Ok(())
}

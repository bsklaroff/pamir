use pamir_netshim::rules::block;

/// netshim's block of rule bytes is the block `iptables-legacy-restore` sent
/// for the same two rules, kept beside the test with the rules' text, but for
/// the counters pointer. netshim sets that pointer only as it sets the rules.
#[test]
fn the_rules_are_the_bytes_iptables_sends() {
    let mut sent = include_bytes!("rules/iptables-legacy-restore.bin").to_vec();
    if let Some(pointer) = sent.get_mut(88..96) {
        pointer.fill(0);
    }
    assert_eq!(block(), sent);
}

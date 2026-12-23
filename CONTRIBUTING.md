# Contributing

## Setup

[Rust](https://rustup.rs/) is required to build Pamir.

The tests and checks are run with [just](https://just.systems/), which installs the other tools they
need at the versions the `justfile` pins:

```shell
cargo install --locked just@1.59.0 cargo-binstall@1.28.0
just tools
```

[uv](https://docs.astral.sh/uv/), `systemd-analyze`, `python3`, `openssl`, and
[BuildKit](https://github.com/moby/buildkit) are installed separately.

## Testing

Tests run with [nextest](https://nexte.st/).

To run all tests, excluding system tests:

```shell
just test
```

To run a specific test by name:

```shell
cargo nextest run -E 'test(test_name)'
```

To run the tests and accept snapshot changes:

```shell
cargo insta test --accept --test-runner nextest
```

### Snapshot testing

Pamir uses [insta](https://insta.rs/) for snapshot testing.

In tests, you can use the `assert_cmd_snapshot!` macro to create snapshots for Pamir's commands. For
example:

```rust
#[test]
fn lists_its_commands() {
    assert_cmd_snapshot!(Command::new(get_cargo_bin("pamir")), @"");
}
```

### System tests

To run the system tests, against containerd's own code, a real containerd, the kernel's
networking, systemd, and gVisor:

```shell
just test-system
```

The system tests are not part of `just ci` or `just test`. They need [Go](https://go.dev/dl/),
`runc`, a static `busybox`, `rootlesskit`, an `nft` built with JSON support, `ip`, `bzip2`,
`setpriv`, and a user session of systemd. netshim's tests under gVisor run on the `runsc` that
`just test-netshim` fetches, and not on the machine's own `runsc`. The containerd tests refuse to
run as root. The netwall's, the worker's, and netshim's system tests refuse to run outside a user
namespace, such as the one `rootlesskit` makes, and so does the database's, which `just
test-database` runs alone. The services' system tests run the registry as a unit of the user's
systemd, and `just test-services` runs them alone.

## Formatting

```shell
just fmt
```

## Checks

```shell
# Spelling, formatting, clippy, and rustdoc
just lint

# Dependencies: advisories, licenses, sources, and wildcard versions, and no
# crate only tests may use in a shipped program
just deny

# The schemas: their format and lint, the API's compatibility with the last
# release, the records' with the latest migration, and the generated reference
just proto

# The copy of containerd's schema: every file the same as containerd's
# release, as Go's checksum database records it
just containerd-schema

# systemd units: systemd verifies each, and each stays within its recorded
# exposure score
just units

# Documentation: the site builds, with no broken link
just docs

# Everything above, plus the build and the tests
just ci
```

## Dependencies

A new version of a dependency is not taken until a week after its release. Cargo holds to that
when it chooses a version (`.cargo/config.toml`), so `cargo add` and `cargo update` take the newest
that is old enough.

To take a version sooner, e.g., for a security fix, tell Cargo to allow it, and say why in the
commit message, which is the only record of it:

```shell
CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE=allow cargo update --package <name> --precise <version>
```

## Records

pamird's records are protobuf messages in `crates/pamir-records/proto`. Each role's schema
has its history in its list of migrations, such as
`crates/pamir-records/src/control/migrations.rs`, and in the schemas those migrations
registered, under `crates/pamir-records/schemas`.

A change to the records lands as one commit, rebased onto `main`. `just proto` checks the tree
alone, so a commit before the last one of several would reach `main` unchecked.

To change a record or a kind of record:

1. Change the message by protobuf's rules. For a kind added or removed, change the field of the
   role's `Record` message, and the role's `KINDS`.

2. Run `just proto`. It fails where the change needs a migration.

3. If it fails, add a migration to the role, with a comment that says what it changes, and give it
   a migration function where protobuf's rules cannot carry the change. The command registers the
   role's schema for the migration:

   ```shell
   cargo run --package pamir-dev -- new-migration <role> <words> --comment "<what it changes>"
   ```

4. If the schema changes again before the migration reaches `main`, or a rebase brings in another
   migration, register the role's schema again:

   ```shell
   cargo run --package pamir-dev -- register-schema <role>
   ```

[Records](docs/reference/internals/records.md) has the rules, which changes need
a migration, and which migrations need a function.

## Crate structure

See [crates/README.md](crates/README.md) for what each crate is.

## Documentation

To preview any changes to the documentation locally:

1. Run `just generate`, to update any auto-generated documentation.

2. Run the development server with:

   ```shell
   just docs-serve
   ```

## Releases

```shell
# Release binaries
just release

# The host's program, named for its version and machine, and its checksum
just dist

# netshim's image and its checksum (requires BuildKit)
just image
```

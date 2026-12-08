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
namespace, such as the one `rootlesskit` makes. The services' system tests run the registry as a
unit of the user's systemd, and `just test-services` runs them alone.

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

# The API schema: its format, its lint, compatibility with the last release,
# and the generated reference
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

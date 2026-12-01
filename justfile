# Every check a change must pass is a recipe here, and `just ci` runs them
# all. Nothing checks a change that a developer cannot run the same way.

set shell := ["bash", "-euo", "pipefail", "-c"]

# uv keeps the tools it installs under `target/`, beside what cargo builds.
# The site's builder keeps a cache of its own in `.cache/`, which it has git
# ignore.
export UV_PROJECT_ENVIRONMENT := "target/venv"

version := `cargo pkgid -p pamir | sed 's/.*[#@]//'`
host := "x86_64-unknown-linux-gnu"
musl := "x86_64-unknown-linux-musl"
dist := "pamir-" + version + "-" + host
image := "pamir-netshim-" + version + "-" + musl

# The oldest glibc a host may have. `pamir` is linked against it and not
# against the build machine's, which a host may be older than. zig is the
# linker that can, and uv installs it.
glibc := "2.28"
zigbuild := "uv run --locked --only-group dist cargo zigbuild"

# The version of each tool the recipes run. `just tools` installs the cargo
# tools and buf, and `just ci` fails where the one a recipe would run is
# another version, but for BuildKit's, which `just image` checks. systemd is
# the host's: the exposure scores below were taken on this version. The
# first two install the rest of the cargo tools, so CONTRIBUTING.md has to
# name them too, and `just ci` fails where it names others.
bootstrap_tools := "just@1.59.0 cargo-binstall@1.28.0"
cargo_tools := (
    bootstrap_tools +
    " cargo-nextest@0.9.152 cargo-insta@1.49.0 cargo-deny@0.22.1 typos-cli@1.52.2"
)
buf_version := "1.75.0"
buf_url := (
    "https://github.com/bufbuild/buf/releases/download/v" + buf_version + "/buf-Linux-x86_64"
)
buf_sha256 := "fad1e38d6909bbb583a4da81d8c02a01046e2cd663bde7e337dd24277393764b"
uv_version := "0.13.10"
buildkit_version := "0.33.1"
systemd_version := "259"
zensical := "uv run --locked --only-group docs zensical"
dev := "cargo run --quiet --locked --package pamir-dev --"

# How long a version has to have been out before it is taken. Cargo reads it
# from its own config, and `just tools` holds the tools to the same.
cooldown := `sed -n 's/^global-min-publish-age = "\(.*\)"$/\1/p' .cargo/config.toml`

# The exposure `systemd-analyze security` gives each unit, times ten. A
# change that worsens one fails `just units`, as does a service with no
# number here; one that betters it lowers the number here.
exposure := "pamir-floor=94 pamird=94 pamir-relay=31 pamir-registry=26"

_default:
    @just --list

# Install the pinned cargo tools and buf.
tools:
    cargo binstall --no-confirm --disable-telemetry --min-publish-age "{{ cooldown }}" \
        --disable-strategies quick-install,compile {{ cargo_tools }}
    directory=$(mktemp -d); trap 'rm -rf "$directory"' EXIT; \
        curl -sSfL --output "$directory/buf" {{ buf_url }}; \
        echo "{{ buf_sha256 }}  $directory/buf" | sha256sum --check --quiet; \
        install -D "$directory/buf" "${CARGO_HOME:-$HOME/.cargo}/bin/buf"

# Fail where the tool a recipe would run is not the pinned version.
tools-check:
    for tool in {{ cargo_tools }}; do \
        name=${tool%@*}; \
        case $name in \
            typos-cli) tool_command=typos ;; \
            cargo-*) tool_command="cargo ${name#cargo-}" ;; \
            *) tool_command=$name ;; \
        esac; \
        found=$($tool_command -V) || found=; \
        [[ " ${found%%$'\n'*} " == *" ${tool#*@} "* ]] \
            || { echo "$name is not ${tool#*@}: run \`just tools\`" >&2; exit 1; }; \
    done
    grep -qF "cargo install --locked {{ bootstrap_tools }}" CONTRIBUTING.md \
        || { echo "CONTRIBUTING.md does not install {{ bootstrap_tools }}" >&2; exit 1; }
    [[ "$(buf --version)" == "{{ buf_version }}" ]] \
        || { echo "buf is not {{ buf_version }}: run \`just tools\`" >&2; exit 1; }
    [[ "$(uv --version) " == "uv {{ uv_version }} "* ]] \
        || { echo "uv is not {{ uv_version }}: install that version" >&2; exit 1; }
    [[ "$(systemd-analyze --version)" == "systemd {{ systemd_version }} "* ]] \
        || { echo "systemd is not {{ systemd_version }}, which \`just units\` needs" >&2; exit 1; }

# Format the code and the schema.
fmt:
    cargo fmt --all
    buf format --write

# Build every program for development, and netshim for musl as it ships.
build:
    cargo build --workspace --locked
    cargo build --locked -p pamir-netshim --target {{ musl }}

# nextest runs no test that is in a doc comment, so cargo runs the
# libraries'. Nothing runs one in a program's own crate.
#
# Run the tests.
test:
    cargo nextest run --workspace --locked
    cargo test --doc --workspace --locked

# netshim is checked again for musl, as it ships.
#
# Check spelling and formatting, and refuse any warning from the Rust tools.
lint:
    typos
    cargo fmt --all --check
    CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --all-targets --locked
    CARGO_BUILD_WARNINGS=deny cargo clippy -p pamir-netshim --all-targets --locked \
        --target {{ musl }}
    CARGO_BUILD_WARNINGS=deny cargo doc --workspace --no-deps --document-private-items --locked

# Check dependencies for advisories, licenses, sources and wildcard versions.
deny:
    cargo deny --locked check

# The schema is compared against the last release, which is the nearest tag
# that names a version. Before the first there is nothing to compare, but a
# shallow clone only looks that way, so it is refused.
#
# Check the schema, its comments, its callers' compatibility and its reference.
proto:
    buf format --diff --exit-code
    buf lint
    [[ "$(git rev-parse --is-shallow-repository 2>/dev/null)" != true ]] \
        || { echo "a shallow clone has no tags: run \`git fetch --unshallow --tags\`" >&2; \
            exit 1; }
    last=$(git describe --tags --abbrev=0 --match 'v[0-9]*' 2>/dev/null) || exit 0; \
        buf breaking --against ".git#tag=$last"
    {{ dev }} generate-api-reference --check

# Write the files that are generated from others: the API's reference.
generate:
    {{ dev }} generate-api-reference

# Build the documentation site, and fail on a broken link.
docs:
    {{ zensical }} build --strict --clean

# Serve the documentation site, rebuilding as its pages change.
docs-serve:
    {{ zensical }} serve

# Build the programs as they ship: `pamir` for the host, and netshim.
release: netshim
    {{ zigbuild }} --release --locked -p pamir --target {{ host }}.{{ glibc }}

# Build netshim as it ships, which is static, for its image.
netshim:
    cargo build --release --locked -p pamir-netshim --target {{ musl }}

# A release is made from a commit tagged with the version `Cargo.toml` has.
# A commit with no tag is not a release, and is let through.
_version:
    tag=$(git describe --tags --exact-match --match 'v[0-9]*' 2>/dev/null) || exit 0; \
        [[ "$tag" == "v{{ version }}" ]] \
        || { echo "this commit is tagged $tag, and Cargo.toml says {{ version }}" >&2; exit 1; }

# systemd refuses a unit whose program is missing, so the units are verified
# as copies that name the `pamir` cargo builds.
#
# Verify the units, and fail if one's exposure is above its recorded score.
units:
    cargo build --locked -p pamir
    rm -rf target/units && mkdir target/units
    for unit in systemd/*; do \
        sed "s|=/usr/local/bin/|=$PWD/target/debug/|" "$unit" \
            > "target/units/${unit##*/}"; \
    done
    systemd-analyze verify --recursive-errors=one target/units/*
    for unit in systemd/*.service; do \
        name=${unit##*/}; \
        [[ " {{ exposure }}" == *" ${name%.service}="* ]] \
            || { echo "$name has no recorded exposure" >&2; exit 1; }; \
    done
    for unit in {{ exposure }}; do \
        systemd-analyze security --offline=true --no-pager \
            --threshold="${unit#*=}" "systemd/${unit%=*}.service" | tail -n 1 \
            || { echo "${unit%=*}.service is above its recorded ${unit#*=}" >&2; exit 1; }; \
    done

# BuildKit is sent a directory that holds netshim's program and nothing
# else, and not the one cargo builds in. It writes the image as a file, as
# `just dist` does the host's program, and every time in the image is
# `SOURCE_DATE_EPOCH`, or the last commit's without one, so that the same
# source makes the same file. BuildKit leaves that file writable by all, and
# its checksum takes the caller's umask, so the mode of each is set.
# `BUILDKIT_HOST` names BuildKit's socket, where that is not the default.
# Only this recipe needs BuildKit, so its version is checked here and not by
# `just ci`.
#
# Make what a release publishes for a pod: netshim's image and its checksum.
image: _version netshim
    [[ "$(buildctl debug info)" == *"moby/buildkit v{{ buildkit_version }} "* ]] \
        || { echo "BuildKit is not {{ buildkit_version }}" >&2; exit 1; }
    rm -rf target/image
    install -D -t target/image target/{{ musl }}/release/pamir-netshim
    mkdir -p target/dist
    output=type=oci,rewrite-timestamp=true,name=pamir-netshim:{{ version }}; \
        buildctl build --frontend dockerfile.v0 \
        --local dockerfile=images/netshim --local context=target/image \
        --opt build-arg:SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}" \
        --output "$output,dest=target/dist/{{ image }}.tar"
    cd target/dist && sha256sum {{ image }}.tar > {{ image }}.tar.sha256
    chmod 644 target/dist/{{ image }}.tar target/dist/{{ image }}.tar.sha256

# The program carries the units, which `pamir install` writes, so it is all
# a host is sent. Its checksum takes the caller's umask, so its mode is set.
#
# Make what a release publishes for a host: the program and its checksum.
dist: _version release
    newest=$(objdump -T target/{{ host }}/release/pamir | grep -o 'GLIBC_[0-9.]*' | sort -V \
        | tail -n 1); \
        [[ "$(printf '%s\n' "$newest" GLIBC_{{ glibc }} | sort -V | tail -n 1)" \
            == GLIBC_{{ glibc }} ]] \
        || { echo "pamir needs $newest, and a host may have {{ glibc }}" >&2; exit 1; }
    install -D target/{{ host }}/release/pamir target/dist/{{ dist }}
    cd target/dist && sha256sum {{ dist }} > {{ dist }}.sha256
    chmod 644 target/dist/{{ dist }}.sha256

# Everything a change must pass.
ci: tools-check lint build test deny proto units docs

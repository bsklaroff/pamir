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
# against the build machine's glibc, since a host may have an older one. zig
# is the linker that can, and uv installs it.
glibc := "2.28"
zigbuild := "uv run --locked --only-group dist cargo zigbuild"

# The version of each tool the recipes run. `just tools` installs the cargo
# tools and buf, and `just ci` fails where the one a recipe would run is
# another version, except BuildKit, whose version `just image` checks.
# systemd comes from the host: the exposure scores below were taken on this
# version. The first two install the rest of the cargo tools, so
# CONTRIBUTING.md has to name them too, and `just ci` fails where it names
# others.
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

# The source release of `pamir-containerd`'s copy of containerd's schema,
# with that release's hash in Go's checksum database. containerd 2.4.1's own
# `go.sum` names the same two. The schema imports one of Google's files, taken
# at this commit of `googleapis`. No public record holds a hash for
# that file, so its hash is written here, as buf's hash is above.
containerd_api_version := "1.12.0"
containerd_api_hash := "h1:kuQm82SbDrCuO4n7hf2L8zsBtZLuympyq5X/VotfX2A="
containerd_api_url := (
    "https://proxy.golang.org/github.com/containerd/containerd/api/@v/v" +
    containerd_api_version + ".zip"
)
containerd_api_module := "github.com/containerd/containerd/api"
containerd_api_database := (
    "https://sum.golang.org/lookup/" + containerd_api_module + "@v" + containerd_api_version
)
containerd_api_record := (
    containerd_api_module + " v" + containerd_api_version + " " + containerd_api_hash
)
containerd_api_kept := justfile_directory() + "/target/containerd-schema"
containerd_api_release := containerd_api_module + "@v" + containerd_api_version
googleapis_commit := "ebd1d23ac613b177828dad42ad8dfb13ba498279"
googleapis_sha256 := "f5bfd262e6705c7ae73f32e0ad8ee20ce8c0a2578df8c4f76ebf76b572f295ed"
googleapis_kept := "status-" + googleapis_commit + ".proto"
googleapis_url := (
    "https://raw.githubusercontent.com/googleapis/googleapis/" + googleapis_commit
)

# containerd 2.4.1's release is built with this Go, a newer one than its
# `go.mod` names. Its JSON reader decides which manifests containerd takes, so
# `just containerd-answers` runs containerd's code with the same one, and
# `just test-system` checks the release's binary names it.
go_version := "go1.27.1"
containerd_answers_kept := justfile_directory() + "/target/containerd-answers"
# The settings `go` runs containerd's code with: the Go above with its own
# default experiments, as the release's binary has them (go1.27.1 turns on
# JSONv2, so `encoding/json` reads on its second engine), Go's checksum
# database whatever the environment says, and every directory Go writes kept
# under `target/`.
go_env := (
    "GOTOOLCHAIN=" + go_version + " GOEXPERIMENT= GOFLAGS=-modcacherw" +
    " GOSUMDB=sum.golang.org GONOSUMDB= GOPRIVATE= GOINSECURE=" +
    " GOMODCACHE=" + containerd_answers_kept + "/mod" +
    " GOCACHE=" + containerd_answers_kept + "/build" +
    " GOPATH=" + containerd_answers_kept + "/path" +
    " GOTMPDIR=" + containerd_answers_kept + "/tmp" +
    " XDG_CONFIG_HOME=" + containerd_answers_kept + "/config"
)

# The containerd release `just test-containerd` runs the tests of
# `pamir-containerd` against: the one Pamir is run on. Its archive is held to
# the hash containerd publishes for it.
containerd_version := "2.4.1"
containerd_sha256 := "02ad3a7e80d7d2c018c7134d5eca7e301283db6895f100b957fb52ad8e5a30fd"
containerd_kept := justfile_directory() + "/target/containerd/" + containerd_version
containerd_archive := "containerd-static-" + containerd_version + "-linux-amd64.tar.gz"

# netshim's tests under gVisor use the gVisor release netshim is built and
# tested for. Its archive is held to the SHA-512 gVisor publishes beside it.
runsc_version := "20261123.2"
runsc_sha512 := (
    "bd0c27a0ad9489d5df82bce740512311db01755e2bc5be66564bbdf8febddf8e" +
    "ec46881a1d02fc79f7b2d167b6a320dc7596259df4d20f2e8dcf36db2273e967"
)
runsc_kept := justfile_directory() + "/target/runsc/" + runsc_version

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
exposure := "pamird=94 pamir-relay=31 pamir-registry=26"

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
# libraries' doc tests. Nothing runs one in a program's own crate. The tests of
# `pamir-containerd` run against the fake, and `just test-system` runs them
# against a real containerd.
#
# Run the tests, against a fake containerd.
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

# `deny-shipped.toml` holds what the shipped programs may link. Cargo builds
# no development dependency into a program, so each program's tree is read
# without them.
#
# Check dependencies for advisories, licenses, sources, and wildcard versions,
# and the shipped programs for crates only tests may use.
deny:
    cargo deny --locked check
    for program in pamir pamir-netshim; do \
        cargo deny --locked --exclude-dev --manifest-path "crates/$program/Cargo.toml" \
            --config deny-shipped.toml check bans || exit 1; \
    done

# The API's schema is compared against the last release, which is the nearest
# tag that names a version. Before the first there is nothing to compare, but a
# shallow clone only looks that way, so it is refused. The records' schemas are
# compared against the schemas their migrations registered instead, by
# `pamir-dev check-records`, whose rules a test that runs `buf` holds to the
# verdict each kind of change meets.
#
# Check the schemas, their comments, their compatibility, and the reference.
proto:
    buf format --diff --exit-code
    buf lint
    [[ "$(git rev-parse --is-shallow-repository 2>/dev/null)" != true ]] \
        || { echo "a shallow clone has no tags: run \`git fetch --unshallow --tags\`" >&2; \
            exit 1; }
    last=$(git describe --tags --abbrev=0 --match 'v[0-9]*' 2>/dev/null) || exit 0; \
        buf breaking proto --against ".git#tag=$last,subdir=proto"
    {{ dev }} check-records
    cargo nextest run --locked -p pamir-dev --run-ignored only
    {{ dev }} generate-references --check

# `pamir-containerd` is generated from a copy of containerd's schema. The
# schema comes from another project, and none of `just proto` checks it. This
# recipe holds the copy to its source release, in three steps:
#
# 1. Go's checksum database is asked for the release's hash, and the hash
#    above has to be the one it holds.
# 2. The release is fetched, and its files have to hash to that.
# 3. Every file of the copy has to match the release's file, byte for byte,
#    with no file more and none fewer.
#
# The one Google file is fetched at its commit, held to the hash above,
# and compared the same way.
#
# The database's answer and the fetched files are kept under `target/`, so
# only the first run for a release uses the network. A later run still
# hashes the kept release and compares every file. The recipe needs python3,
# to unpack the release, and openssl.
#
# Check the copy of containerd's schema against its source release.
containerd-schema:
    mkdir -p "{{ containerd_api_kept }}"
    kept=$(cat "{{ containerd_api_kept }}/database" 2>/dev/null) || kept=; \
        [[ "$kept" == "{{ containerd_api_record }}" ]] \
        || { fetched=$(mktemp -p "{{ containerd_api_kept }}" database-XXXXXX); \
            trap 'rm -f "$fetched"' EXIT; \
            answer=$(curl -sSf {{ containerd_api_database }}) \
                || { echo "Go's checksum database did not answer" >&2; exit 1; }; \
            grep -xF "{{ containerd_api_record }}" <<< "$answer" > "$fetched" \
                || { echo "Go's checksum database does not hold {{ containerd_api_hash }}" >&2; \
                    exit 1; }; \
            mv "$fetched" "{{ containerd_api_kept }}/database"; }
    cd "{{ containerd_api_kept }}"; [[ -d "{{ containerd_api_release }}" ]] \
        || { directory=$(mktemp -d -p .); trap 'rm -rf "$directory"' EXIT; \
            curl -sSfL --output "$directory/api.zip" {{ containerd_api_url }}; \
            python3 -m zipfile -e "$directory/api.zip" "$directory"; \
            mkdir -p "$(dirname "{{ containerd_api_release }}")"; \
            mv -T "$directory/{{ containerd_api_release }}" "{{ containerd_api_release }}" \
                2>/dev/null || [[ -d "{{ containerd_api_release }}" ]]; }
    cd "{{ containerd_api_kept }}"; [[ -f "{{ googleapis_kept }}" ]] \
        || { fetched=$(mktemp -p . status-XXXXXX); trap 'rm -f "$fetched"' EXIT; \
            curl -sSfL --output "$fetched" {{ googleapis_url }}/google/rpc/status.proto; \
            mv "$fetched" "{{ googleapis_kept }}"; }
    hash=$(cd "{{ containerd_api_kept }}" && find "{{ containerd_api_release }}" -type f \
            | LC_ALL=C sort | xargs sha256sum | openssl dgst -sha256 -binary | base64); \
        [[ "h1:$hash" == "{{ containerd_api_hash }}" ]] \
            || { echo "the release kept under target/ is h1:$hash, not {{ containerd_api_hash }}:" \
                "remove {{ containerd_api_kept }} and run this again" >&2; exit 1; }
    release="{{ containerd_api_kept }}/{{ containerd_api_release }}"; \
        cd crates/pamir-containerd/proto; \
        diff <(cd "$release" && { echo LICENSE; find events services types -name '*.proto'; } \
                | LC_ALL=C sort) \
            <(find . -type f -not -path ./README.md -not -path ./google/rpc/status.proto \
                | sed 's|^\./||' | LC_ALL=C sort); \
        for file in LICENSE $(find events services types -name '*.proto'); do \
            cmp "$release/$file" "$file"; \
        done; \
        echo "{{ googleapis_sha256 }}  {{ containerd_api_kept }}/{{ googleapis_kept }}" \
            | sha256sum --check --quiet; \
        cmp "{{ containerd_api_kept }}/{{ googleapis_kept }}" google/rpc/status.proto

# `pamir-image-store` reads manifests and image configs as containerd does.
# Each case in `crates/pamir-image-store/tests/it/manifests/containerd.json`
# holds a document and the answer containerd's own code gives for it, and the
# tests hold Pamir's reader to every answer. This recipe runs containerd's
# code, from `crates/pamir-image-store/tests/containerd`, over the cases
# again. The Go installed only fetches the Go named above, held to Go's
# checksum database. Go keeps that toolchain, the modules it fetches, its
# build cache, and its config, telemetry included, under `target/`.
#
# Check the recorded answers against containerd's code, or record them anew.
containerd-answers mode="check":
    mkdir -p "{{ containerd_answers_kept }}/tmp"
    answers=$(mktemp -p "{{ containerd_answers_kept }}" answers-XXXXXX.json); \
        trap 'rm -f "$answers"' EXIT; \
        (cd crates/pamir-image-store/tests/containerd \
            && env {{ go_env }} go run . ../it/manifests/containerd.json) > "$answers"; \
        case "{{ mode }}" in \
            check) diff -u crates/pamir-image-store/tests/it/manifests/containerd.json "$answers" \
                || { echo "the answers are not the ones containerd's code gives: run \`just containerd-answers record\`" >&2; \
                    exit 1; } ;; \
            record) cp "$answers" crates/pamir-image-store/tests/it/manifests/containerd.json ;; \
            *) echo "the mode is \`check\` or \`record\`" >&2; exit 1 ;; \
        esac

# The tests of `pamir-containerd` run against the fake unless they are given
# containerd's binary. This recipe fetches the release the `justfile` names
# and keeps its archive under `target/`, so only the first run uses the
# network. Each run checks the archive against the hash containerd
# publishes, and runs the tests against the containerd and the shim taken
# from it. It needs what `docs/reference/internals/containerd.md`
# lists beside them.
#
# Run the tests of `pamir-containerd` against a real containerd release.
test-containerd: containerd-release
    PATH="{{ containerd_kept }}/bin:$PATH" \
        PAMIR_TEST_CONTAINERD="{{ containerd_kept }}/bin/containerd" \
        cargo nextest run --locked -p pamir-containerd

# Each of the netwall's and the worker's system tests runs as root of a user
# namespace that rootlesskit makes, and makes network namespaces of its own
# inside it, so it touches nothing on the machine.
#
# Run the netwall's system tests, against the kernel, `nft`, and `ip`.
test-netwall:
    rootlesskit cargo nextest run --locked -p pamir-netwall -p pamir-worker --test system \
        --run-ignored only

# The database's system test runs as root of a user namespace that
# rootlesskit makes, and mounts a small filesystem in the mount namespace it
# makes, so it touches nothing on the machine.
#
# Run the database's system test, on a filesystem that fills.
test-database:
    rootlesskit cargo nextest run --locked -p pamir-database --test system \
        --run-ignored only

# Each of the services' system tests starts the built `pamir` as a transient
# unit of the user's own systemd, which runs a `Type=notify` service with a
# watchdog as the system's does. Nothing here needs root or a namespace of its
# own.
#
# Run the services' system tests, under the user's systemd.
test-services:
    cargo nextest run --locked -p pamir --test system --run-ignored only

# netshim's system tests run its program in network namespaces of their own,
# under rootlesskit as the netwall's system tests do, and in rootless gVisor
# sandboxes. A sandbox takes the runsc this recipe fetches. That runsc runs its
# sentry from the directory beside it.
#
# Run netshim's system tests, against the kernel, `nft`, `ip`, and gVisor.
test-netshim: runsc-release
    PAMIR_TEST_RUNSC="{{ runsc_kept }}/runsc" rootlesskit cargo nextest run --locked \
        -p pamir-netshim --test system --run-ignored only

# Fetches the gVisor release for the tests, checks it against its hash, and
# takes runsc and its sentry's directory out of it, as `containerd-release`
# does for containerd.
[private]
runsc-release:
    mkdir -p "{{ runsc_kept }}"
    cd "{{ runsc_kept }}"; [[ -f gvisor.tar.bz2 ]] \
        || { fetched=$(mktemp -p . fetched-XXXXXX); trap 'rm -f "$fetched"' EXIT; \
            curl -sSfL --output "$fetched" \
                "https://storage.googleapis.com/gvisor/releases/release/{{ runsc_version }}/x86_64/gvisor.tar.bz2"; \
            mv "$fetched" gvisor.tar.bz2; }
    cd "{{ runsc_kept }}"; \
        echo "{{ runsc_sha512 }}  gvisor.tar.bz2" | sha512sum --check --quiet \
            || { echo "the archive kept under target/ is not gVisor's release:" \
                "remove {{ runsc_kept }} and run this again" >&2; exit 1; }; \
        [[ -f runsc ]] \
            || { taken=$(mktemp -d -p . taken-XXXXXX); trap 'rm -rf "$taken"' EXIT; \
                tar -xjf gvisor.tar.bz2 -C "$taken" runsc gvisor-bin; \
                mv -T "$taken/gvisor-bin" gvisor-bin 2>/dev/null || [[ -d gvisor-bin ]]; \
                mv "$taken/runsc" runsc; }

# Fetches the containerd release the tests run against, checks it against
# its hash, and takes containerd and its shim out of it. A run beside
# another in the same checkout meets whole files: the archive and the
# binaries each arrive under a name of their own and are renamed into place.
[private]
containerd-release:
    mkdir -p "{{ containerd_kept }}"
    cd "{{ containerd_kept }}"; [[ -f "{{ containerd_archive }}" ]] \
        || { fetched=$(mktemp -p . fetched-XXXXXX); trap 'rm -f "$fetched"' EXIT; \
            curl -sSfL --output "$fetched" \
                "https://github.com/containerd/containerd/releases/download/v{{ containerd_version }}/{{ containerd_archive }}"; \
            mv "$fetched" "{{ containerd_archive }}"; }
    cd "{{ containerd_kept }}"; \
        echo "{{ containerd_sha256 }}  {{ containerd_archive }}" | sha256sum --check --quiet \
            || { echo "the archive kept under target/ is not containerd's release:" \
                "remove {{ containerd_kept }} and run this again" >&2; exit 1; }; \
        [[ -d bin ]] \
            || { taken=$(mktemp -d -p . taken-XXXXXX); trap 'rm -rf "$taken"' EXIT; \
                tar -xzf "{{ containerd_archive }}" -C "$taken" \
                    bin/containerd bin/containerd-shim-runc-v2; \
                mv -T "$taken/bin" bin 2>/dev/null || [[ -d bin ]]; }

# Write the files that are generated from others: the API's reference, and
# the internal schemas' reference.
generate:
    {{ dev }} generate-references

# Build the documentation site, and fail on a broken link.
docs:
    {{ zensical }} build --strict --clean

# Serve the documentation site, rebuilding as its pages change.
docs-serve:
    {{ zensical }} serve

# Build the programs as they ship: `pamir` for the host, and netshim.
release: netshim
    {{ zigbuild }} --release --locked -p pamir --target {{ host }}.{{ glibc }}

# Build netshim as it ships, statically linked, for its image.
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
ci: tools-check lint build test deny proto containerd-schema units docs

# The system tests: the tests against the real software Pamir meets. They
# need more than `just tools` installs. They hold the manifest reader to
# containerd's own code, run the client's tests against a real containerd,
# run the netwall's tests against the kernel, `nft`, and `ip`, run the
# services under the user's systemd, and run netshim's tests under the kernel
# and gVisor. They need Go, the network on a first run, and what
# `docs/reference/internals/containerd.md` lists for a real containerd. Go's
# reader also follows the defaults a program's `go.mod` sets for `GODEBUG`,
# and the experiments it was built with, as they pick Go's JSON decoder.
# Before the tests, the recipe checks that containerd's code here reads as
# the release does on both, and with the same `image-spec` and `go-digest`.
#
# Run the system tests, against containerd, the kernel, `nft`, `ip`, systemd, and gVisor.
test-system: containerd-release && containerd-answers test-containerd test-netwall test-services \
    test-netshim test-database
    [[ "$(GOTOOLCHAIN=local go version "{{ containerd_kept }}/bin/containerd")" \
        == *": {{ go_version }}" ]] \
        || { echo "containerd {{ containerd_version }} is not built with {{ go_version }}:" \
            "set \`go_version\` to its Go and record the answers again" >&2; exit 1; }
    mkdir -p "{{ containerd_answers_kept }}/tmp"
    built=$(GOTOOLCHAIN=local go version -m "{{ containerd_kept }}/bin/containerd"); \
        release=$(sed -n 's/^[[:space:]]*build[[:space:]]*DefaultGODEBUG=//p' <<< "$built"); \
        answers=$(cd crates/pamir-image-store/tests/containerd \
            && env {{ go_env }} go list -f '{{{{ .DefaultGODEBUG }}' .); \
        [[ "$release" == "$answers" ]] \
            || { echo "containerd's GODEBUG is \"$release\", and its code's here is \"$answers\":" \
                "give crates/pamir-image-store/tests/containerd/go.mod" \
                "the release's \`go\` line" >&2; exit 1; }; \
        experiments=$(sed -n 's/^[[:space:]]*build[[:space:]]*GOEXPERIMENT=//p' <<< "$built"); \
        [[ -z "$experiments" ]] \
            || { echo "containerd is built with GOEXPERIMENT=$experiments:" \
                "set the same in \`just containerd-answers\` and record the answers again" >&2; \
                exit 1; }; \
        used=$(awk '$1 == "mod" && $2 == "github.com/containerd/containerd/v2" { print $3 }' \
            <<< "$built"); \
        here=$(cd crates/pamir-image-store/tests/containerd \
            && env {{ go_env }} go list -m -f '{{{{ .Version }}' github.com/containerd/containerd/v2); \
        [[ "$used" == "$here" ]] \
            || { echo "the release is containerd $used, and the code that records the answers is" \
                "$here: give crates/pamir-image-store/tests/containerd/go.mod" \
                "the release's version" >&2; exit 1; }; \
        for module in github.com/opencontainers/image-spec github.com/opencontainers/go-digest; do \
            used=$(awk -v module="$module" '$1 == "dep" && $2 == module { print $3 }' <<< "$built"); \
            here=$(cd crates/pamir-image-store/tests/containerd \
                && env {{ go_env }} go list -m -f '{{{{ .Version }}' "$module"); \
            [[ "$used" == "$here" ]] \
                || { echo "containerd reads JSON with $module $used, and its code here with $here:" \
                    "give crates/pamir-image-store/tests/containerd/go.mod" \
                    "the release's version" >&2; exit 1; }; \
        done

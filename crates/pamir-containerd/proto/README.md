# containerd's schema

The `.proto` files here are containerd's own, and Pamir changes none of them. `pamir-containerd`
generates its client and the services its fake implements from them.

| Files | From | At |
|---|---|---|
| `events/`, `services/`, `types/` and `LICENSE` | the Go module `github.com/containerd/containerd/api` | `v1.12.0`, the release containerd 2.4.1 is built against |
| `google/rpc/status.proto` | `github.com/googleapis/googleapis` | the commit the `justfile` names, held to the hash beside it |

The `justfile` names the release and the hash Go's checksum database holds for it. `just
containerd-schema` holds the copy to that release in three steps:

1. It asks the checksum database for the release's hash. The hash in the `justfile` has to be the
   one the database holds.
2. It fetches the release. The release's files have to hash to that value.
3. It compares every file here with the release's, byte for byte. A file that differs, is missing
   or has no counterpart fails the check.

`just ci` runs the recipe. It keeps the database's answer and the fetched release under
`target/containerd-schema`, so only the first run for a release uses the network. A later run
still hashes the kept release and compares every file.

To take a newer release:

1. Write its version and its hash in the `justfile`. The hash is the `h1:` value for the module in
   the `go.sum` of the containerd release Pamir needs.
2. Copy the release's `events/`, `services/` and `types/` directories and its `LICENSE` over these.
3. Run `just containerd-schema`.

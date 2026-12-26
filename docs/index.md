# Pamir

A small, fast, security-minded container orchestrator, written in Rust. On a node it is one program,
`pamir`, run as three services: pamird, the relay, and the registry. netshim runs in the pods that
carry connections. Together they start containers, watch them, and carry connections to and from
them.

pamird does not run pods yet, and the relay and the registry are stubs. `pamir install` and netshim
are built. Install checks a host, writes the services' units and pamird's settings, and starts the
services, as the [installer's reference](reference/installer.md) describes.

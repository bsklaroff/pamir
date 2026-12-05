# Pamir

A small, fast, security-minded container orchestrator, written in Rust. On a node it is one program,
`pamir`, run as three services (`pamird`, the relay, and the registry), and netshim, which runs in
the pods that carry connections. Together they start containers, watch them, and carry connections
to and from them.

None of it is built. Each is a stub, but for `pamir install`, which writes the services' units.

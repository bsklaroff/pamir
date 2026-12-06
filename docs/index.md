# Pamir

A small, fast, security-minded container orchestrator, written in Rust. On a node it is one program,
`pamir`, run as three services (`pamird`, the relay, and the registry), and netshim, which runs in
the pods that carry connections. Together they start containers, watch them, and carry connections
to and from them.

The three services are stubs. `pamir install` is built: it checks a host, writes the services'
units and `pamird`'s settings, and starts the services, as the
[installer's reference](reference/installer.md) describes.

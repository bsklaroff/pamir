//! Integration tests of `pamir-relay-api`: the values both ends work with, each
//! to its message and back, and the service that the schema generates, served
//! on a unix socket and called through its client.

mod answers;
mod served;
mod told;

//! Integration tests of `pamir-service-lifecycle`, through the interface the
//! services use. The services as programs are tested in `pamir`'s own tests.

mod backoff;
mod log_limit;
mod socket;
mod stop;
mod watch;

//! What netshim and the relay share: the header netshim writes the relay
//! ahead of each connection, and the type both read a name as.
//!
//! Both programs build their paths from names parsed here, so that neither
//! makes a path outside its own directory for a name the other sent.

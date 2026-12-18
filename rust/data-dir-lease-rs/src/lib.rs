//! The data-directory lease of OpenMausBot v0.1.177 (`f02fb41`, `electron/data-dir-lease.mjs`) in
//! Rust: one live server per data directory.
//!
//! The record format and every step of the protocol are the original's, so the two programs exclude
//! each other on one directory, recover each other's dead holders, and delegate to each other's
//! utility servers: `scripts/lease-interop.sh` runs both on the same directories and compares.
//!
//! - [`lease`]: acquiring, releasing, delegating, clearing and describing ([`Leases`], [`Lease`]).
//! - [`record`]: the one line of JSON a lease is.
//! - [`host`]: what is asked of the machine ([`Host`]), the real answers for macOS and Linux
//!   ([`SystemHost`]), and the original's pure rules for all three platforms.
//! - [`path`]: Node's `path.join` and `path.dirname`, whose text the refusals quote.
//!
//! Not ported: asking Windows itself (process list, creation time, machine id, uptime); the
//! translated advice of the desktop app (`options.t`). The rules for Windows are here and tested.
//!
//! Feature: `F02` data directory, `F30` rollback (either program opens the other's directory safely).

pub mod host;
pub mod lease;
pub mod path;
pub mod record;

#[cfg(unix)]
pub use host::SystemHost;
pub use host::{Host, Platform, Signalled};
pub use lease::{
    AcquireOptions, CHILD_LEASE_ENV, Cleared, Description, Holder, Lease, LeaseError, LeaseState,
    Leases,
};
pub use record::Record;

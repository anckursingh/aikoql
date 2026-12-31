#![allow(dead_code)] // Shared phase-a foundation type used by identity.rs and postings.rs (118-R2-01).
//! Shared opaque persisted owner scope for memory-evidence derived indexes.
//!
//! Never stores raw tenant or owner identifiers in persisted storage keys.

/// Opaque persisted owner scope shared by identity/capacity (`me/`, `mb/`, `mc/`, `mr/`)
/// and temporal posting (`mt/`, `mte/`, `mp/`) index keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PersistedOwnerScope {
    pub key_version: u32,
    pub owner_token: [u8; 32],
}

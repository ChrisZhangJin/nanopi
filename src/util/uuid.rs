//! UUID v7 (time-ordered) wrapper.
//!
//! UUID v7 layout:
//!   - 48-bit unix-ms timestamp
//!   - 4-bit version (7)
//!   - 12-bit random
//!   - 2-bit variant (10)
//!   - 62-bit random
//!
//! Sorted lexicographically = sorted chronologically. Useful for JSONL
//! session entries where we want stable, time-ordered ids.

pub use uuid::Uuid;

/// Generate a new UUID v7 (time-ordered).
///
/// Calls `Uuid::now_v7()` which extracts the unix-ms timestamp from the
/// first 48 bits and fills the rest with system entropy.
pub fn v7() -> Uuid {
    Uuid::now_v7()
}

/// Parse a UUID from its canonical hyphenated form.
///
/// Returns an error if the string is not a valid UUID.
pub fn parse(s: &str) -> Result<Uuid, uuid::Error> {
    Uuid::parse_str(s)
}

#[cfg(test)]
mod tests;

//! Two-tier crash-consistent in-memory filesystem (`SimFs`) with `fsync`/directory-fsync
//! durability barriers, volatile `SyncMode::Ordered` epochs, file/range locks, deterministic
//! mutating-edge cuts, and intra-512 B subsector write tears.
//!
//! Adapted from `anomalyco/blood` (`std/sim/fs.blood`, MIT).

// Populated by Wave 2B SimFs slice.

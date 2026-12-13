//! Offline LOD compiler: terrain LOD chunks (`terrain`, `retail_terrain`), retail `.bto`
//! object LOD chunks (`objects`, `object_stage`), and manifest/database index maintenance
//! (`ADR-0010`, `lod-compiler.md`).

pub mod albedo;
pub(crate) mod generation;
pub mod near_match;
pub mod object_stage;
pub mod objects;
pub(crate) mod reconciliation;
pub mod retail;
pub mod retail_terrain;
pub(crate) mod retail_terrain_import;
pub mod retail_terrain_source;
pub(crate) mod reuse;
pub mod terrain;
pub mod tree_stage;
pub mod trees;

/// Explicit LOD producer revision; ordinary conversion bytes are unchanged.
pub(crate) const TERRAIN_COMPILER_VERSION: u32 = 5;

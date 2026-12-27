//! The memory backend: read a source's rows once, hold them in a compact
//! in-memory store, and cut every tile from there (`generation_backend =
//! "memory"`; `"auto"`, which does that, or does it by chunks, or renders
//! tile by tile, whichever fits its budget; and the pre-build of an
//! on-demand source with `[sources.memory] prebuild_max_zoom`, as `auto`).
//!
//! - [`load`] reads the rows into a [`store::Store`]: geometries projected to
//!   Web Mercator once, an R-tree over their boxes, properties interned.
//! - [`cut`] draws one tile: features clipped to the tile and its buffer,
//!   simplified, encoded, and reduced when the tile is over its size limits.
//! - [`build`] walks the tiles and writes them; [`plan`] estimates a load
//!   before it happens; [`budget`] keeps every build within its memory
//!   limits; [`jobs`] decides how many tiles are cut at once from the memory
//!   left ([`sysmem`] reads the system's); [`status`] reports progress.
//!
//! Tiles of a source drawn this way look the same however they are produced:
//! a build, an on-demand render and an incremental update all go through
//! [`cut`] (the last two loading one tile's rows from PostGIS).

pub(crate) mod budget;
pub(crate) mod build;
pub(crate) mod clip;
pub mod crash;
pub(crate) mod cut;
pub(crate) mod jobs;
pub(crate) mod load;
pub(crate) mod plan;
pub mod status;
pub(crate) mod store;
pub(crate) mod sysmem;
pub(crate) mod wkb;
pub(crate) mod work;

pub(crate) use build::{
    discard_work, generate, generate_auto, is_panicked, prebuild, prebuild_work, remove_build_work,
    remove_build_work_file, remove_stale_work, render_tile, reset_prebuild, spawn_prebuild,
    spawn_prebuild_with, start_prebuilds, Start,
};

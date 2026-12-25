//! The memory backend: read a source's rows once, hold them in a compact
//! in-memory store, and cut every tile from there (`generation_backend =
//! "memory"`, and the pre-build of an on-demand source with
//! `[sources.memory] prebuild_max_zoom`).
//!
//! - [`load`] reads the rows into a [`store::Store`]: geometries projected to
//!   Web Mercator once, an R-tree over their boxes, properties interned.
//! - [`cut`] draws one tile: features clipped to the tile and its buffer,
//!   simplified, encoded, and reduced when the tile is over its size limits.
//! - [`build`] walks the tiles and writes them; [`budget`] keeps every
//!   build within its memory limits; [`status`] reports progress.
//!
//! Tiles of a source drawn this way look the same however they are produced:
//! a build, an on-demand render and an incremental update all go through
//! [`cut`] (the last two loading one tile's rows from PostGIS).

pub(crate) mod budget;
pub(crate) mod build;
pub(crate) mod clip;
pub(crate) mod cut;
pub(crate) mod load;
pub mod status;
pub(crate) mod store;
pub(crate) mod wkb;

pub(crate) use build::{generate, prebuild, render_tile, spawn_prebuild};

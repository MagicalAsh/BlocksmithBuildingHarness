//! Minecraft schematic generation harness.
//!
//! A deterministic, layered voxel world ([`world::World`]) whose every
//! mutation is a small, validatable tool call, wrapped for the `rig`
//! agent runtime in [`tools`], driven from the command line in
//! [`session`] (the input/output seam a future web UI can reuse), and
//! serialised to/from `.litematic` files via [`litematic_io`] on top of
//! the `litematica` crate.

pub mod io;
pub mod openrouter;
pub mod session;
pub mod tools;
#[cfg(feature = "web")]
pub mod web;

pub use blocksmith_world_manager::{blocks, litematic_io, world};

pub use blocksmith_world_manager::{Axis, HarnessError, Layer, Pos, Region, World};
pub use io::{CliIo, HarnessIo, NullIo};
pub use tools::{all_tools, SharedWorld};

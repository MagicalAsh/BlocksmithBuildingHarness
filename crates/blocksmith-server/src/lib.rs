//! Server-side build session management and web hosting.

pub mod config;
pub mod coordinator;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod registry;
#[cfg(feature = "web")]
pub mod runtime;
#[cfg(feature = "web")]
pub mod web;

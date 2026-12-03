//! `nuc`, Nucleus's client: API-mode commands against the server, a machine-wide object
//! cache, and views whose files arrive when read.

pub mod api;
pub mod cache;
pub mod cat_file;
pub mod config;
pub mod daemon;
pub mod failpoint;
pub mod grep;
pub mod grep_tool;
pub mod hook;
pub mod hydration;
pub mod mcp;
pub mod view;

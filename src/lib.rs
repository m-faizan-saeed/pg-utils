//! PostgreSQL column reorder tool.
//!
//! - [`model`]: plain data describing a table and everything attached to it
//! - [`config`]: saved connections (TOML)
//! - [`db`]: async connection handling and `pg_catalog` introspection
//! - [`sql`]: deterministic migration script generator and safety analysis
//! - [`ui`]: the egui front end

pub mod config;
pub mod db;
pub mod model;
pub mod sql;
pub mod ui;

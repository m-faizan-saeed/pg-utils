//! PostgreSQL workbench: column reorderer, migration generator and
//! parameterized query dashboards.
//!
//! - [`model`]: plain data describing a table and everything attached to it
//! - [`config`]: saved connections (TOML)
//! - [`storage`]: config-directory files, saved queries (TOML)
//! - [`db`]: async connection handling and `pg_catalog` introspection
//! - [`sql`]: deterministic migration script generator and safety analysis
//! - [`query`]: placeholder templates, typed execution, result decoding, exports
//! - [`ui`]: the egui front end (tabbed workspace)

pub mod config;
pub mod db;
pub mod model;
pub mod query;
pub mod sql;
pub mod storage;
pub mod ui;

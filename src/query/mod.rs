//! Parameterized query dashboards: placeholder templates, execution with
//! typed binary parameters, result decoding and exports.

pub mod decode;
pub mod executor;
pub mod export;
pub mod template;

pub use executor::{QueryOutput, QueryRequest, ResultColumn};
pub use template::{CompiledQuery, ParamType, ParamValue, Placeholder, TemplateError, compile};

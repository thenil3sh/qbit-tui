#[allow(clippy::module_inception)]
pub mod cache;
pub mod error;
mod r#type;

pub use cache::Cache;
pub use error::{Error, Result};
pub use r#type::Type as CacheType;

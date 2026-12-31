mod error;
mod store;
mod r#type;

pub use error::{Error, Result};
pub use store::Cache;
pub use r#type::Type as CacheType;

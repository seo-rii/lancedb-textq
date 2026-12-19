//! A self-hosted HTTP search service with versioned documents and scoped readers.

mod api;
mod cache;
mod create;
mod encryption;
mod error;
mod filter;
mod model;
mod search;
mod store;
mod text;

pub use api::{SearchKey, app, app_with_cache, app_with_encryption};
pub use cache::CacheConfig;
pub use encryption::EncryptionConfig;

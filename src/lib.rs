//! A self-hosted HTTP search service with versioned documents and scoped readers and writers.

mod api;
mod cache;
mod create;
mod embedding;
mod encryption;
mod error;
mod facets;
mod filter;
mod ingest;
mod model;
mod natural;
mod profiles;
mod query;
mod search;
mod store;
mod text;
mod vector;

pub use api::{
    SearchKey, WriteKey, app, app_with_cache, app_with_encryption, app_with_profiles,
    app_with_write_keys,
};
pub use cache::CacheConfig;
pub use encryption::EncryptionConfig;
pub use profiles::SearchProfiles;

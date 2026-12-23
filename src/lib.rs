//! A self-hosted HTTP search service with versioned documents and scoped readers and writers.

mod api;
mod auth;
mod cache;
mod columns;
mod commit;
mod document;
mod embedding;
mod encryption;
mod env;
mod error;
mod facets;
mod file_cache;
mod filter;
mod group;
mod index_cache;
mod ingest;
mod lease;
mod maintenance;
mod metrics;
mod model;
mod natural;
mod outbound;
mod profiles;
mod query;
mod queue;
mod request;
mod schema;
mod search;
mod server;
mod store;
mod text;
mod vector;

pub use auth::{SearchKey, WriteKey};
pub use cache::CacheConfig;
pub use encryption::EncryptionConfig;
pub use maintenance::MaintenanceConfig;
pub use profiles::SearchProfiles;
pub use queue::QueueConfig;
pub use server::{
    App, AppBuilder, app, app_with_cache, app_with_encryption, app_with_profiles,
    app_with_write_keys,
};

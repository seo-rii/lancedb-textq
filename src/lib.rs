//! A self-hosted HTTP search service with versioned documents and scoped readers.

mod api;
mod error;
mod filter;
mod model;
mod search;
mod store;
mod text;

pub use api::{SearchKey, app};

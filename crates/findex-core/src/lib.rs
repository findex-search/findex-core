//! Core types shared by the Server, Agents and Compat Endpoints.
//!
//! The [`SearchBackend`] trait is the boundary Compat Endpoints talk to. They never reach into the
//! Catalog or Search Engine directly.

mod memory;

pub use memory::MemorySearch;

use findex_proto::v1::{QueryRequest, QueryResponse};

/// Errors a [`SearchBackend`] can report.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SearchError {
    /// The Query could not be parsed or compiled (bad regex, unknown Filter...).
    #[error("invalid query: {0}")]
    InvalidQuery(String),
}

/// Answers Queries. Implemented by the Search Engine; Compat Endpoints depend only on this.
pub trait SearchBackend: Send + Sync {
    /// Runs one Query.
    ///
    /// # Errors
    /// Returns [`SearchError::InvalidQuery`] when the Query can't be compiled.
    fn query(&self, request: &QueryRequest) -> Result<QueryResponse, SearchError>;
}

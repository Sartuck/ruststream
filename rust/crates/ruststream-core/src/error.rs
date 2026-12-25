use thiserror::Error;

/// Unified error type for RustStream core, networking, parsing, and plugin operations.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum RustStreamError {
    #[error("error loading content: {0}")]
    ErrorLoading(String),

    #[error("network error: {0}")]
    Network(String),

    #[error("parse error: {0}")]
    Parse(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("unsupported operation: {0}")]
    Unsupported(String),

    #[error("Cloudflare verification needed for {}", without_query(.0))]
    CloudflareChallenge(String),
}

// Query strings carry tokens; keep them out of messages and logs.
fn without_query(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

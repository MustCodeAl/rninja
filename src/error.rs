//! Core error types for parsing, graph construction, execution, and caching.

use thiserror::Error;

#[derive(Error, Debug)]
pub enum ParseError {
    #[error("line {line}: {message}")]
    Syntax { line: usize, message: String },

    #[error("unknown rule '{name}'")]
    UnknownRule { name: String },

    #[error("duplicate rule '{name}'")]
    DuplicateRule { name: String },

    #[error("missing required variable '{var}' in rule '{rule}'")]
    MissingVariable { var: String, rule: String },

    #[error("circular include detected: {path}")]
    CircularInclude { path: String },
}

#[derive(Error, Debug)]
pub enum GraphError {
    #[error("unknown target '{target}'")]
    UnknownTarget { target: String },

    #[error("dependency cycle detected involving '{target}'")]
    Cycle { target: String },

    #[error("multiple rules generate '{output}'")]
    DuplicateOutput { output: String },

    #[error("{0}")]
    InvalidBinding(&'static str),

    #[error("dyndep '{dyndep}' is not an input of build edge for '{output}'")]
    DyndepNotAnInput { dyndep: String, output: String },
}

/// Errors produced while reading or parsing a Ninja 1.10 `dyndep` file.
#[derive(Error, Debug)]
pub enum DyndepError {
    /// Failed to read the dyndep file from disk.
    #[error("failed to read dyndep file '{path}': {source}")]
    Io {
        /// Path of the dyndep file.
        path: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// Required `ninja_dyndep_version` declaration was missing.
    #[error("dyndep file '{path}': missing 'ninja_dyndep_version' declaration")]
    MissingVersion {
        /// Path of the dyndep file.
        path: String,
    },

    /// Unsupported or malformed `ninja_dyndep_version` value.
    #[error(
        "dyndep file '{path}' line {line}: unsupported ninja_dyndep_version '{version}' (expected 1 or 1.0)"
    )]
    UnsupportedVersion {
        /// Path of the dyndep file.
        path: String,
        /// 1-based line number of the version declaration.
        line: usize,
        /// Raw version text found in the file.
        version: String,
    },

    /// Syntax or semantic error inside a dyndep file.
    #[error("dyndep file '{path}' line {line}: {message}")]
    Syntax {
        /// Path of the dyndep file.
        path: String,
        /// 1-based line number where the error occurred.
        line: usize,
        /// Human-readable description of the syntax error.
        message: String,
    },
}

#[derive(Error, Debug)]
pub enum ExecError {
    #[error("command failed with exit code {code}: {command}")]
    CommandFailed { command: String, code: i32 },

    #[error("subcommand failed")]
    SubcommandFailed,

    #[error("build stalled: {0}")]
    BuildStalled(String),

    #[error("failed to spawn command: {0}")]
    SpawnError(#[from] std::io::Error),

    #[error("build stopped: {0} targets failed")]
    BuildFailed(usize),

    #[error("dyndep error: {0}")]
    Dyndep(#[from] DyndepError),

    #[error("dependency cycle detected involving '{target}'")]
    Cycle { target: String },
}

/// Errors that can occur during cache operations.
///
/// This error type wraps the various failure modes of the content-addressed
/// cache including database errors, blob I/O errors, and serialization errors.
#[derive(Error, Debug)]
pub enum CacheError {
    /// Database operation failed (sled)
    #[error("database error: {0}")]
    Database(#[from] sled::Error),

    /// File I/O error
    #[error("blob I/O error: {0}")]
    BlobIo(#[from] std::io::Error),

    /// Failed to serialize or deserialize cache data
    #[error("serialization error: {0}")]
    Serialization(String),

    /// Failed to compute content hash
    #[error("hash computation failed: {0}")]
    HashError(String),

    /// The cache directory could not be created or accessed
    #[error("cache directory error: {0}")]
    CacheDir(String),
}

impl From<anyhow::Error> for CacheError {
    /// Convert an anyhow error to CacheError.
    ///
    /// This allows external errors (e.g., from optional dependencies) to be
    /// handled within the cache error hierarchy.
    fn from(e: anyhow::Error) -> Self {
        CacheError::Serialization(e.to_string())
    }
}

impl From<CacheError> for ExecError {
    /// Convert a CacheError to ExecError for build context.
    ///
    /// This allows cache operations to fail gracefully within the build
    /// pipeline without stopping the entire build.
    fn from(e: CacheError) -> Self {
        ExecError::SpawnError(std::io::Error::other(format!("cache error: {}", e)))
    }
}

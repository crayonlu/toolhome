//! Domain core: configuration, models, naming and canonical JSON.
//!
//! This crate has no I/O beyond reading the environment and creating the data
//! directory, which keeps it cheap to test and safe to depend on everywhere.

pub mod config;
pub mod error;
pub mod models;
pub mod naming;
pub mod stable_json;

pub use config::{LogLevel, McpToolMode, RuntimeConfig};
pub use error::{AppError, AppResult, ErrorBody, ErrorCode};
pub use models::*;

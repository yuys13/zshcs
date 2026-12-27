pub mod analysis;
pub mod cli;
pub mod config;
pub mod doctor;
pub mod document;
pub mod error;
#[cfg(kani)]
pub(crate) mod kani_utils;
pub mod logging;
pub mod lsp;
pub mod runtime;
#[cfg(test)]
pub(crate) mod test_utils;

pub use cli::{Cli, Commands};
pub use config::{Config, ExperimentalConfig};
pub use doctor::{CheckResult, CheckStatus, DoctorReport, run_doctor};
pub use document::{DocumentError, DocumentManager, DocumentState};
pub use error::{ZshcsError, ZshcsResult};
pub use logging::{create_env_filter, init_logging, try_init_logging};
pub use lsp::server::Backend;

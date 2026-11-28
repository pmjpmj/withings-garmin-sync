pub mod cli;
pub mod config;
pub mod garmin;
pub mod http;
pub mod metric;
pub mod ntfy;
pub mod session;
pub mod timefmt;
pub mod transform;
pub mod withings;

use std::process::ExitCode;

pub const EXIT_OK: i32 = 0;
pub const EXIT_METRIC_FAILURE: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_CONFIG: i32 = 3;
pub const EXIT_AUTH: i32 = 4;

/// Built-in sync window when neither --since/--until nor `sync.since` are
/// set: the rolling last 24 hours (ADR-0001).
pub use metric::Metric;

#[derive(Debug)]
pub enum Fault {
    Unauthorized,
    Failed(AppError),
}

pub const DEFAULT_WINDOW_SECS: i64 = 86400;

#[derive(Debug)]
pub struct AppError {
    pub code: i32,
    pub message: String,
}

impl AppError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    pub fn config(message: impl Into<String>) -> Self {
        Self::new(EXIT_CONFIG, message)
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AppError {}

mod app;
mod auth;
mod sync;

fn main() -> ExitCode {
    use clap::Parser;

    let cli = cli::Cli::parse();
    match app::run(cli) {
        Ok(code) => ExitCode::from(code as u8),
        Err(error) => {
            eprintln!("error: {}", error.message);
            ExitCode::from(error.code as u8)
        }
    }
}

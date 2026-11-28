use crate::{
    AppError,
    cli::{self, Command},
};

pub fn run(cli: cli::Cli) -> Result<i32, AppError> {
    match cli.command {
        Command::Auth(args) => crate::auth::run_auth(args),
        Command::Sync(args) => crate::sync::run_sync(args),
    }
}

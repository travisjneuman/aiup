use std::process::ExitCode;

use aiup::error::{AiupError, Result};

fn main() -> ExitCode {
    // PATH and console changes must happen before Tokio starts worker threads.
    aiup::platform::init_process();
    aiup::engine::selfupdate::cleanup_old_windows_binary();

    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", error.render());
            ExitCode::from(error.exit_code() as u8)
        }
    }
}

fn run() -> Result<()> {
    let Some(cli) = aiup::cli::Cli::parse_env()? else {
        return Ok(());
    };
    if aiup::platform::is_root()
        && !cli.allows_root()
        && std::env::var("AIUP_ALLOW_ROOT").as_deref() != Ok("1")
    {
        return Err(AiupError::Privilege(
            "refusing to run as root. Run aiup as your own user (AIUP_ALLOW_ROOT=1 allows it, for containers).".into(),
        ));
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(aiup::cli::run(cli))
}

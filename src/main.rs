use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, ValueEnum};

use ipclue::config::Config;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Bus {
    System,
    Session,
}

#[derive(Debug, Parser)]
#[command(
    name = "ipclue",
    version,
    about = "GeoClue2-compatible IP location service"
)]
struct Args {
    /// Path to the TOML configuration file.
    #[arg(long, default_value = "/etc/ipclue/config.toml")]
    config: PathBuf,
    /// Which D-Bus to register org.freedesktop.GeoClue2 on.
    #[arg(long, value_enum, default_value_t = Bus::System)]
    bus: Bus,
    /// Validate config and parser runtime, then exit without serving.
    #[arg(long)]
    validate_only: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let config = match Config::from_path(&args.config) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("ipclue: {err}");
            return ExitCode::from(1);
        }
    };

    if args.validate_only {
        if let Err(err) = ipclue::parser::validate_runtime(&config).await {
            eprintln!("ipclue: {err}");
            return ExitCode::from(1);
        }
        eprintln!("ipclue: configuration is valid");
        return ExitCode::SUCCESS;
    }

    let use_session_bus = matches!(args.bus, Bus::Session);
    if let Err(err) = ipclue::dbus::run_service(config, use_session_bus).await {
        eprintln!("ipclue: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

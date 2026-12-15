//! Binary entry point.

use std::path::PathBuf;
use std::process::ExitCode;

use free_proxy_gateway::app;
use free_proxy_gateway::config::Config;

const HELP: &str = "\
free-proxy-gateway - discovers, validates and rotates free proxies

USAGE:
    free-proxy-gateway [OPTIONS]

OPTIONS:
    -c, --config <PATH>   Load a TOML configuration file
        --print-config    Print the effective configuration and exit
        --check           Validate the configuration and exit
    -V, --version         Print the version and exit
    -h, --help            Print this help and exit

ENVIRONMENT:
    FPG_CONFIG, FPG_BIND, FPG_CONNECT_BIND, FPG_ADMIN_TOKEN, FPG_SOURCES,
    FPG_REFRESH_SECS, FPG_JUDGE_URL, FPG_MIN_POOL_SIZE, FPG_MAX_PROXIES,
    FPG_RETRIES, FPG_TIMEOUT_MS, FPG_MAX_BODY_BYTES, FPG_ALLOW_DIRECT,
    FPG_CACHE_ENABLED, FPG_CACHE_TTL_SECS, FPG_LOG
";

struct Args {
    config: Option<PathBuf>,
    print_config: bool,
    check: bool,
}

enum Parsed {
    Run(Args),
    Version,
    Help,
    Unknown(String),
}

fn parse_args() -> Parsed {
    let mut args = Args {
        config: std::env::var("FPG_CONFIG").ok().map(PathBuf::from),
        print_config: false,
        check: false,
    };
    let mut argv = std::env::args().skip(1);
    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "-h" | "--help" => return Parsed::Help,
            "-V" | "--version" => return Parsed::Version,
            "--print-config" => args.print_config = true,
            "--check" => args.check = true,
            "-c" | "--config" => match argv.next() {
                Some(value) => args.config = Some(PathBuf::from(value)),
                None => return Parsed::Unknown("--config needs a path".to_string()),
            },
            other if other.starts_with("--config=") => {
                args.config = Some(PathBuf::from(other.trim_start_matches("--config=")));
            }
            other => return Parsed::Unknown(other.to_string()),
        }
    }
    Parsed::Run(args)
}

fn init_tracing(filter: &str) {
    let filter = if filter.trim().is_empty() {
        "info"
    } else {
        filter
    };
    let env = tracing_subscriber::EnvFilter::try_new(filter)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env)
        .with_target(false)
        .try_init();
}

#[tokio::main]
async fn main() -> ExitCode {
    match parse_args() {
        Parsed::Help => {
            println!("{HELP}");
            ExitCode::SUCCESS
        }
        Parsed::Version => {
            println!("free-proxy-gateway {}", free_proxy_gateway::VERSION);
            ExitCode::SUCCESS
        }
        Parsed::Unknown(arg) => {
            eprintln!("unknown argument: {arg}");
            eprintln!("try --help");
            ExitCode::from(2)
        }
        Parsed::Run(args) => {
            let config = match Config::load(args.config.as_deref()) {
                Ok(config) => config,
                Err(err) => {
                    eprintln!("{err}");
                    return ExitCode::from(2);
                }
            };
            if args.print_config {
                print!("{}", config.to_toml());
                return ExitCode::SUCCESS;
            }
            init_tracing(&config.log);
            if args.check {
                tracing::info!("configuration is valid");
                println!("ok");
                return ExitCode::SUCCESS;
            }
            match app::run(config).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    tracing::error!(error = %err, "gateway stopped");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

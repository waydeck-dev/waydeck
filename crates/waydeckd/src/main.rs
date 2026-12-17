mod supervisor;

use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Args, Parser};

use supervisor::SupervisorConfig;

#[derive(Args, Debug, Clone)]
struct SupervisorOpts {
    /// Path to waydeck-core (defaults to $WAYDECK_CORE_BIN, sibling binary, or PATH lookup).
    #[arg(long, value_name = "PATH")]
    core_bin: Option<PathBuf>,
    /// Initial restart delay in seconds (doubled on consecutive quick crashes).
    #[arg(long, default_value_t = 1)]
    restart_delay_secs: u64,
    /// Maximum exponential backoff delay in seconds.
    #[arg(long, default_value_t = 10)]
    max_restart_delay_secs: u64,
    /// Child uptime above which the crash backoff counter is reset.
    #[arg(long, default_value_t = 60)]
    stable_secs: u64,
    /// Maximum restarts in this supervisor lifetime (0 = unlimited).
    #[arg(long, default_value_t = 0)]
    max_restarts: u32,
    /// Grace period for the child process group to exit on shutdown before SIGKILL.
    #[arg(long, default_value_t = 10)]
    shutdown_timeout_secs: u64,
    /// Optional HTTP health probe URL, e.g. http://127.0.0.1:47990/api/status
    /// (can also be set via WAYDECK_HEALTH_URL). Disabled by default.
    #[arg(long)]
    health_check_url: Option<String>,
    /// Interval between HTTP health probes in seconds.
    #[arg(long, default_value_t = 3)]
    health_check_interval_secs: u64,
    /// Consecutive health probe failures before the child is killed and restarted.
    #[arg(long, default_value_t = 3)]
    health_check_failures: u32,
    /// Grace period after child startup before health probe failures count.
    #[arg(long, default_value_t = 5)]
    health_check_grace_secs: u64,
}

#[derive(Parser, Debug)]
#[command(
    name = "waydeckd",
    about = "Waydeck supervisor daemon: launches and keeps waydeck-core alive"
)]
struct Cli {
    #[command(flatten)]
    supervisor: SupervisorOpts,
    /// waydeck-core subcommand and arguments; all tokens from the first positional
    /// onward are forwarded verbatim (e.g. `waydeckd run --mode compositor`).
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "CORE_ARGS"
    )]
    core_args: Vec<OsString>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(env_filter).init();

    if cli.core_args.is_empty() {
        bail!("missing waydeck-core arguments (try `waydeckd run --mode compositor`)");
    }

    let cfg = SupervisorConfig {
        core_bin: cli.supervisor.core_bin,
        restart_delay_secs: cli.supervisor.restart_delay_secs,
        max_restart_delay_secs: cli.supervisor.max_restart_delay_secs,
        stable_secs: cli.supervisor.stable_secs,
        max_restarts: cli.supervisor.max_restarts,
        shutdown_timeout_secs: cli.supervisor.shutdown_timeout_secs,
        health_check_url: cli
            .supervisor
            .health_check_url
            .or_else(|| std::env::var("WAYDECK_HEALTH_URL").ok())
            .filter(|s| !s.trim().is_empty()),
        health_check_interval_secs: cli.supervisor.health_check_interval_secs,
        health_check_failures: cli.supervisor.health_check_failures,
        health_check_grace_secs: cli.supervisor.health_check_grace_secs,
    };

    supervisor::run(cfg, &cli.core_args)
}

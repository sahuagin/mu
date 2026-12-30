//! `mu-irc`: the operator's IRC client for mu sessions.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use mu_coding::serve::registry::RegistryReader;
use mu_core::config::Config;
use mu_irc::client;
use mu_irc::config::Settings;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "mu-irc",
    version,
    about = "Show live mu sessions to their operator over IRC",
    long_about = "Joins one IRC server as one nick and answers its operator, by account, in a \
query: `list` gives one line per live mu session, read from the fleet registry on NATS (what \
`mu live-sessions` prints), and it says when a session starts, waits on the operator, fails or \
ends. Settings are the [irc] section of mu's config; the NATS address is [mesh] nats_url."
)]
struct Cli {
    /// Read this one config file. Without it: the file $MU_CONFIG names,
    /// else mu's layered config (/etc/mu/config.toml, then
    /// ~/.config/mu/config.toml).
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// The NATS server holding the registry, overriding [mesh] nats_url.
    #[arg(long, value_name = "URL")]
    nats_url: Option<String>,
    /// Load and validate the config, print what would be used, and exit.
    #[arg(long)]
    check_config: bool,
}

/// What this run is configured with, or the lines that say why it cannot run.
fn load(cli: &Cli) -> Result<(Settings, String, Duration), Vec<String>> {
    // `$MU_CONFIG` names the one file to read for every mu program that
    // takes it (the gateway, mu-dialogue); only --config comes before it.
    let paths = match (&cli.config, std::env::var_os("MU_CONFIG")) {
        (Some(p), _) => vec![p.clone()],
        (None, Some(p)) if !p.is_empty() => vec![PathBuf::from(p)],
        (None, _) => Config::default_paths(),
    };
    // A layer the general loader would drop (and run on defaults) is a
    // refusal here: the address this client was given would be lost with it.
    let (config, _sources, drops) = Config::load_with_sources_quiet(&paths);
    if !drops.is_empty() {
        return Err(drops
            .iter()
            .map(|d| {
                format!(
                    "{} ({}); {} was not applied",
                    d.headline, d.detail, d.what_dropped
                )
            })
            .collect());
    }
    let settings = Settings::from_section(config.irc.as_ref()).map_err(|e| vec![e.to_string()])?;
    let nats_url = cli
        .nats_url
        .clone()
        .unwrap_or_else(|| config.mesh.nats_url.clone());
    // The deadline the registry's writer uses, refused at 0 as it is there.
    if config.mesh.registry_call_timeout_secs == 0 {
        return Err(vec![
            "[mesh].registry_call_timeout_secs must be at least 1 (default 5)".to_string(),
        ]);
    }
    let call_timeout = Duration::from_secs(config.mesh.registry_call_timeout_secs);
    Ok((settings, nats_url, call_timeout))
}

async fn serve(settings: Settings, nats_url: String, call_timeout: Duration) -> anyhow::Result<()> {
    let reader = RegistryReader::connect(&nats_url, call_timeout).await?;
    let mut changes = Box::pin(reader.watch_sessions().await?);
    info!(
        "reading the registry on {nats_url}; answering account {} as {} on {}",
        settings.operator, settings.nick, settings.server
    );
    tokio::select! {
        ended = client::run(&settings, &reader, &mut changes) => ended,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            info!("interrupted; closing");
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let (settings, nats_url, call_timeout) = match load(&cli) {
        Ok(loaded) => loaded,
        Err(problems) => {
            for p in &problems {
                eprintln!("mu-irc: {p}");
            }
            return ExitCode::from(2);
        }
    };
    if cli.check_config {
        // `Settings`' Debug redacts the password.
        println!("{settings:#?}");
        println!("nats_url = {nats_url:?}");
        println!("registry call timeout = {}s", call_timeout.as_secs());
        return ExitCode::SUCCESS;
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("mu-irc: cannot start the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(serve(settings, nats_url, call_timeout)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e}");
            eprintln!("mu-irc: {e}");
            // A server this client cannot work on is not a crash: a
            // supervisor restarting it would get the same answer.
            if e.downcast_ref::<client::Unusable>().is_some() {
                ExitCode::from(3)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

#![forbid(unsafe_code)]
//! `AiKv` 服务端可执行入口.

use std::path::PathBuf;
use std::process;

use aikv::{AiKvConfig, AiKvServer, Result, init_tracing, load_config_file};

struct CliArgs {
    config: Option<PathBuf>,
    bind: Option<String>,
    data_dir: Option<String>,
    requirepass: Option<String>,
    help: bool,
}

fn parse_args() -> Result<CliArgs> {
    let mut out = CliArgs {
        config: None,
        bind: None,
        data_dir: None,
        requirepass: None,
        help: false,
    };
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => out.help = true,
            "-c" | "--config" => out.config = Some(PathBuf::from(next_val(&mut iter, "--config")?)),
            "-b" | "--bind" => out.bind = Some(next_val(&mut iter, "--bind")?),
            "-d" | "--data-dir" => out.data_dir = Some(next_val(&mut iter, "--data-dir")?),
            "--requirepass" => out.requirepass = Some(next_val(&mut iter, "--requirepass")?),
            other => {
                return Err(aikv::Error::Config(format!("unknown argument: {other}")));
            }
        }
    }
    Ok(out)
}

fn next_val(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    iter.next()
        .ok_or_else(|| aikv::Error::Config(format!("missing value for {flag}")))
}

#[tokio::main]
async fn main() {
    init_tracing("info");
    if let Err(err) = run().await {
        eprintln!("aikv startup failed: {err}");
        process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = parse_args()?;
    if cli.help {
        println!("Usage: aikv [--config PATH] [--bind ADDR] [--data-dir DIR] [--requirepass PASS]");
        return Ok(());
    }
    let mut cfg = match cli.config {
        Some(ref path) => load_config_file(path)?,
        None => AiKvConfig::default(),
    };
    if let Some(bind) = cli.bind {
        cfg.server.bind = bind;
    }
    if let Some(dir) = cli.data_dir {
        cfg.storage.data_dir = dir;
    }
    if let Some(pass) = cli.requirepass {
        cfg.server.requirepass = Some(pass);
    }

    let server = AiKvServer::start(cfg).await?;
    let mut shutdown_rx = server.subscribe_shutdown();
    tokio::select! {
        _ = wait_signal() => {}
        _ = shutdown_rx.changed() => {}
    }
    server.shutdown().await
}

async fn wait_signal() {
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

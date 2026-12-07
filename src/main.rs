#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
//! `AiKv` 服务端可执行入口.

use std::path::PathBuf;
use std::process;

use aikv::{AiKvConfig, AiKvServer, Result, init_tracing, load_config_file};

#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

struct CliArgs {
    config: Option<PathBuf>,
    bind: Option<String>,
    data_dir: Option<String>,
    requirepass: Option<String>,
    metrics_bind: Option<String>,
    raft_bind: Option<String>,
    raft_log_dir: Option<String>,
    node_id: Option<u16>,
    cluster: bool,
    bootstrap: bool,
    join: bool,
    help: bool,
}

fn parse_args() -> Result<CliArgs> {
    let mut out = CliArgs {
        config: None,
        bind: None,
        data_dir: None,
        requirepass: None,
        metrics_bind: None,
        raft_bind: None,
        raft_log_dir: None,
        node_id: None,
        cluster: false,
        bootstrap: false,
        join: false,
        help: false,
    };
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        apply_cli_flag(&mut out, &arg, &mut iter)?;
    }
    Ok(out)
}

fn apply_cli_flag(
    out: &mut CliArgs,
    arg: &str,
    iter: &mut impl Iterator<Item = String>,
) -> Result<()> {
    match arg {
        "-h" | "--help" => out.help = true,
        "-c" | "--config" => out.config = Some(PathBuf::from(next_val(iter, "--config")?)),
        "-b" | "--bind" => out.bind = Some(next_val(iter, "--bind")?),
        "-d" | "--data-dir" => out.data_dir = Some(next_val(iter, "--data-dir")?),
        "--requirepass" => out.requirepass = Some(next_val(iter, "--requirepass")?),
        "--metrics-bind" => out.metrics_bind = Some(next_val(iter, "--metrics-bind")?),
        "--raft-bind" => out.raft_bind = Some(next_val(iter, "--raft-bind")?),
        "--raft-log-dir" => out.raft_log_dir = Some(next_val(iter, "--raft-log-dir")?),
        "--node-id" => {
            let raw = next_val(iter, "--node-id")?;
            let id = raw
                .parse::<u16>()
                .map_err(|_| aikv::Error::Config(format!("invalid --node-id: {raw}")))?;
            out.node_id = Some(id);
        }
        "--cluster" => out.cluster = true,
        "--bootstrap" => out.bootstrap = true,
        "--join" => out.join = true,
        other => return Err(aikv::Error::Config(format!("unknown argument: {other}"))),
    }
    Ok(())
}

fn next_val(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    iter.next()
        .ok_or_else(|| aikv::Error::Config(format!("missing value for {flag}")))
}

#[tokio::main(flavor = "current_thread")]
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
        println!(
            "Usage: aikv [--config PATH] [--bind ADDR] [--metrics-bind ADDR] [--data-dir DIR] [--requirepass PASS]"
        );
        return Ok(());
    }
    let config_path = cli
        .config
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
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
    if let Some(mb) = cli.metrics_bind {
        cfg.server.metrics_bind = Some(mb);
    }
    if let Some(rb) = cli.raft_bind {
        cfg.cluster.raft_bind = rb;
    }
    if let Some(rdir) = cli.raft_log_dir {
        cfg.cluster.raft_log_dir = rdir;
    }
    if let Some(id) = cli.node_id {
        cfg.cluster.node_id = id;
    }
    if cli.cluster {
        cfg.cluster.enabled = true;
    }
    if cli.bootstrap {
        cfg.cluster.bootstrap = true;
    }
    if cli.join {
        cfg.cluster.join = true;
    }

    let server = AiKvServer::start_with_config_path(cfg, config_path).await?;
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

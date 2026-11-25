use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use rmcp::ServiceExt;

use autobahn_client::Client;
use autobahn_client::mcp::Mcp;
use autobahn_client::tracker::Tracker;

/// Local MCP server for one agent: couples git checkpoint and pickup with
/// the autobahn tracker. Speaks MCP over stdio; logs go to stderr.
///
/// Register it once per agent, with that agent's token, e.g.
/// `claude mcp add autobahn-client -e AUTOBAHN_TOKEN=... -- autobahn-client --agent claude-code`
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Agent program this server acts for, e.g. claude-code, codex, pi.
    #[arg(long, env = "AUTOBAHN_AGENT")]
    agent: String,
    /// autobahn-server base URL.
    #[arg(long, env = "AUTOBAHN_URL", default_value = "http://127.0.0.1:7400")]
    server: String,
    /// Bearer token for this agent's actor on the server.
    #[arg(long, env = "AUTOBAHN_TOKEN", hide_env_values = true)]
    token: String,
    /// Default repository directory. Default: the current directory.
    #[arg(long)]
    repo: Option<PathBuf>,
    /// Machine label recorded in handoffs. Default: the hostname.
    #[arg(long, env = "AUTOBAHN_MACHINE")]
    machine: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();
    let cli = Cli::parse();
    let default_dir = match cli.repo {
        Some(d) => d,
        None => std::env::current_dir().context("no current directory")?,
    };
    let machine = match cli.machine {
        Some(m) => Some(m),
        None => hostname().await,
    };
    let tracker = Tracker::new(&cli.server, &cli.token);
    let client = Client {
        tracker,
        agent: cli.agent,
        default_dir,
        machine,
    };
    let service = Mcp::new(client)
        .serve(rmcp::transport::stdio())
        .await
        .context("MCP stdio setup failed")?;
    service.waiting().await?;
    Ok(())
}

async fn hostname() -> Option<String> {
    let out = tokio::process::Command::new("hostname")
        .output()
        .await
        .ok()?;
    let h = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!h.is_empty()).then_some(h)
}

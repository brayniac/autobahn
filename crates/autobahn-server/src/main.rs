use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};

use autobahn_server::api;
use autobahn_server::service::Service;

#[derive(Parser)]
#[command(
    version,
    about = "Project tracker and knowledge base for people and agents"
)]
struct Cli {
    /// SQLite database file.
    #[arg(
        long,
        env = "AUTOBAHN_DB",
        default_value = "autobahn.db",
        global = true
    )]
    db: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the HTTP server (MCP at /mcp, JSON API at /api).
    Serve {
        #[arg(long, env = "AUTOBAHN_LISTEN", default_value = "127.0.0.1:7400")]
        listen: String,
        /// Extra hostnames accepted on /mcp, e.g. autobahn.internal. Repeatable.
        #[arg(
            long = "allowed-host",
            env = "AUTOBAHN_ALLOWED_HOSTS",
            value_delimiter = ','
        )]
        allowed_hosts: Vec<String>,
    },
    /// Create a user.
    UserAdd {
        handle: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        admin: bool,
    },
    /// Issue a bearer token for a user, or for one of their agents.
    TokenCreate {
        handle: String,
        /// Agent name, e.g. claude-code. Omit for the user's own token.
        #[arg(long)]
        agent: Option<String>,
        #[arg(long, default_value = "")]
        label: String,
    },
    /// Revoke a bearer token.
    TokenRevoke { token: String },
    /// Create a customer.
    CustomerAdd {
        slug: String,
        #[arg(long)]
        name: String,
    },
    /// Give a user access to a customer.
    MemberAdd { customer: String, handle: String },
    /// Opt a customer in to training (or out, with --off). While on, worker
    /// attempts' prompts, trajectories and diffs are stored, and
    /// training-export includes the customer.
    TrainingOptIn {
        customer: String,
        #[arg(long)]
        off: bool,
    },
    /// Write reviewed attempts from opted-in customers as fine-tuning data
    /// (JSON Lines) to a directory.
    TrainingExport {
        dir: PathBuf,
        /// Drop records containing text written by a model matching this
        /// glob, e.g. 'claude-*'. Repeatable.
        #[arg(long = "exclude-model")]
        exclude_models: Vec<String>,
        /// Keep records whose prompt (the task body, or a handoff it
        /// carries) was written by an excluded model, as long as no
        /// completion was. By default they are dropped too.
        #[arg(long)]
        prompts_may_contain_excluded: bool,
    },
    /// Write all docs to a directory as markdown.
    Export {
        dir: PathBuf,
        /// Commit the result (initialises a git repo if needed).
        #[arg(long)]
        commit: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    let url = format!("sqlite://{}", cli.db.display());
    let svc = Service::open(&url).await?;

    match cli.cmd {
        Cmd::Serve {
            listen,
            allowed_hosts,
        } => {
            let sweeper = svc.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(60));
                loop {
                    tick.tick().await;
                    match sweeper.sweep_expired_leases().await {
                        Ok(0) => {}
                        Ok(n) => tracing::info!(cleared = n, "expired leases"),
                        Err(e) => tracing::error!(error = %e, "lease sweep failed"),
                    }
                }
            });
            let app = api::router(svc, api::Config { allowed_hosts });
            let listener = tokio::net::TcpListener::bind(&listen).await?;
            tracing::info!(%listen, "serving");
            axum::serve(listener, app).await?;
        }
        Cmd::UserAdd {
            handle,
            name,
            admin,
        } => {
            svc.create_user(&handle, &name, admin).await?;
            println!("created user {handle}");
        }
        Cmd::TokenCreate {
            handle,
            agent,
            label,
        } => {
            let (actor, token) = svc.create_token(&handle, agent.as_deref(), &label).await?;
            eprintln!("token for {} (shown once):", actor.display);
            println!("{token}");
        }
        Cmd::TokenRevoke { token } => {
            svc.revoke_token(&token).await?;
            println!("revoked");
        }
        Cmd::CustomerAdd { slug, name } => {
            svc.create_customer(None, &slug, &name).await?;
            println!("created customer {slug}");
        }
        Cmd::MemberAdd { customer, handle } => {
            svc.add_member(&customer, &handle).await?;
            println!("{handle} can now see {customer}");
        }
        Cmd::TrainingOptIn { customer, off } => {
            svc.set_training_opt_in(&customer, !off).await?;
            let state = if off { "opted out of" } else { "opted in to" };
            println!("{customer} is {state} training");
        }
        Cmd::TrainingExport {
            dir,
            exclude_models,
            prompts_may_contain_excluded,
        } => {
            let opts = autobahn_server::dataset::Options {
                exclude_models,
                check_prompts: !prompts_may_contain_excluded,
            };
            let c = autobahn_server::dataset::export(&svc, &dir, &opts).await?;
            println!(
                "{} attempts: {} sft, {} dpo_attempts, {} dpo_handoff, {} claims written to {}",
                c.attempts,
                c.sft,
                c.dpo_attempts,
                c.dpo_handoff,
                c.claims,
                dir.display()
            );
            for (why, n) in &c.skipped {
                println!("  skipped {n}: {why}");
            }
        }
        Cmd::Export { dir, commit } => {
            let n = autobahn_server::export::export(&svc, &dir, commit).await?;
            println!("exported {n} docs to {}", dir.display());
        }
    }
    Ok(())
}

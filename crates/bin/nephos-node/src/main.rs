//! `nephos-node`: the host agent. Enrols with the panel, pulls desired config and applies it.

mod addon_snippets;
mod apply_file;
mod arp_probe;
mod cycle;
mod dataplane;
mod egress;
mod enrol;
mod gateway;
mod host;
mod keepalived;
mod panel;
mod state;
mod update;
mod vpc_firewall;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, bail};
use clap::{Parser, Subcommand};

use crate::cycle::{Agent, CycleOutcome, print_plan};
use crate::dataplane::{DataPlane, FileDataPlane};
use crate::egress::plane::EgressPlane;
use crate::egress::routes::RoutePlane;
use crate::enrol::EnrolParams;
use crate::gateway::{GatewayPlane, RealPct};
use crate::host::RealHost;
use crate::keepalived::KeepalivedPlane;
use crate::panel::HttpPanel;
use crate::state::StateDir;

#[derive(Parser)]
#[command(version, about = "Nephos host agent")]
struct Cli {
    /// Where the agent keeps its identity and last config.
    #[arg(
        long,
        env = "NEPHOS_NODE_STATE_DIR",
        default_value = "/var/lib/nephos-node",
        global = true
    )]
    state_dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Join the panel with a one-time token (run once per host).
    Enrol {
        /// Panel base URL, e.g. https://cloud.example.com
        #[arg(long, env = "NEPHOS_PANEL_URL")]
        panel_url: String,
        /// The single-use token from the panel.
        #[arg(long, env = "NEPHOS_ENROLMENT_TOKEN", hide_env_values = true)]
        token: Option<String>,
        /// Read the token from this file, or from stdin when `-` (keeps it out of /proc).
        #[arg(long, conflicts_with = "token")]
        token_file: Option<PathBuf>,
        /// Host name as registered on the panel.
        #[arg(long)]
        hostname: String,
        /// Proxmox node name.
        #[arg(long)]
        pve_node: String,
        /// PEM file with the CA to trust for this call (private panel CA).
        #[arg(long)]
        ca_file: Option<PathBuf>,
    },
    /// Pull, apply and report; repeats until stopped.
    Run {
        /// Print the planned changes once and exit; touches nothing.
        #[arg(long)]
        dry_run: bool,
        /// Run one cycle and exit.
        #[arg(long)]
        once: bool,
        /// Seconds between cycles.
        #[arg(long, default_value_t = 30)]
        interval: u64,
    },
    /// Apply one config file once and exit; no panel, no enrolment (lab/debug).
    ApplyFile {
        /// The `DesiredHostConfig` JSON to apply.
        config: PathBuf,
    },
    #[command(hide = true)]
    KeepalivedPairs {
        directory: PathBuf,
        instance: String,
        state: String,
    },
}

/// The agent's data plane, composed as the egress issues specify: the gateway
/// plane outermost (it holds the PCT host), with egress, routes and keepalived
/// wrapping the rendered files. Keepalived holds the hook lock across NAT
/// replacement so retired lookups are withdrawn before nftables changes.
/// The cycle applies the sections in
/// [`SECTIONS`](crate::dataplane::SECTIONS) order.
fn data_plane(rendered: PathBuf) -> impl DataPlane {
    addon_snippets::AddonSnippetPlane::new(
        vpc_firewall::VpcFirewallPlane::new(GatewayPlane::new(
            KeepalivedPlane::new(EgressPlane::new(RoutePlane::new(FileDataPlane::new(
                rendered,
            )))),
            RealPct,
        )),
        "/etc/pve/storage.cfg",
    )
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    if let Command::KeepalivedPairs {
        directory,
        instance,
        state,
    } = &cli.command
    {
        return keepalived::pair_event(directory, instance, state);
    }
    let state = StateDir::new(cli.state_dir);
    state.initialize().context("secure state directory")?;
    match cli.command {
        Command::Enrol {
            panel_url,
            token,
            token_file,
            hostname,
            pve_node,
            ca_file,
        } => {
            let token = read_token(token, token_file)?;
            let ca_pem = ca_file
                .map(|path| {
                    std::fs::read(&path).with_context(|| format!("read {}", path.display()))
                })
                .transpose()?;
            enrol::enrol(
                &state,
                &EnrolParams {
                    panel_url,
                    token,
                    hostname,
                    pve_node,
                    ca_pem,
                },
            )
            .await
        }
        Command::Run {
            dry_run,
            once,
            interval,
        } => {
            let Some(enrolled) = state.load_enrolled()? else {
                bail!("not enrolled: run `nephos-node enrol` first");
            };
            let identity = std::fs::read(state.identity_pem_path()).context("read identity")?;
            let ca = std::fs::read(state.ca_pem_path()).context("read CA bundle")?;
            let agent = Agent {
                panel: HttpPanel::new(&enrolled.panel_url, &identity, &ca)?,
                dataplane: data_plane(state.rendered_dir()),
                host: RealHost,
                state,
            };
            if dry_run {
                match agent.run_once(true).await? {
                    CycleOutcome::DryRun(plan) => print_plan(&plan),
                    CycleOutcome::PanelUnreachable => println!("panel unreachable; no plan"),
                    other => println!("no plan: {other:?}"),
                }
            } else if once {
                agent.run_once(false).await?;
            } else {
                agent.run_forever(Duration::from_secs(interval)).await;
            }
            Ok(())
        }
        Command::ApplyFile { config } => {
            apply_file::command(&config, &data_plane(state.rendered_dir()))
        }
        Command::KeepalivedPairs { .. } => unreachable!("handled before enrollment state"),
    }
}

/// The token from `--token`/the environment, or from a file (`-` is stdin).
fn read_token(token: Option<String>, file: Option<PathBuf>) -> anyhow::Result<String> {
    let raw = match (token, file) {
        (Some(token), _) => token,
        (None, Some(path)) if path.as_os_str() == "-" => {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
                .context("read the token from stdin")?;
            text
        }
        (None, Some(path)) => {
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?
        }
        (None, None) => bail!("give the token with --token-file (or NEPHOS_ENROLMENT_TOKEN)"),
    };
    Ok(raw.trim().to_owned())
}

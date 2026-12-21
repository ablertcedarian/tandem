//! `tandem-relay serve` (Cloud Run entry point) and `tandem-relay token` (registration tokens
//! for the owner allowlist: the relay keeps only their SHA-256).

use std::io::Read;

use anyhow::Context;
use clap::{Parser, Subcommand};
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use sha2::{Digest, Sha256};
use tandem_relay::{Config, Relay};

#[derive(Parser)]
#[command(name = "tandem-relay", version, about = "tandem relay (SPEC §10.1)")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the relay (default). Configuration comes from TANDEM_RELAY_* and PORT.
    Serve,
    /// Registration tokens.
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Mint a token: prints the token (give it to the daemon owner, `tandem relay set-token`)
    /// on the first line and its SHA-256 (add it to the relay's token-hashes secret) on the
    /// second.
    New,
    /// Print the SHA-256 of a token read from stdin.
    Hash,
}

fn token_hash(token: &str) -> String {
    HEXLOWER.encode(&Sha256::digest(token.trim().as_bytes()))
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Serve) {
        Command::Token {
            command: TokenCommand::New,
        } => {
            let mut raw = [0u8; 32];
            rand::fill(&mut raw);
            let token = format!("trt_{}", BASE64URL_NOPAD.encode(&raw));
            println!("{token}");
            println!("{}", token_hash(&token));
            Ok(())
        }
        Command::Token {
            command: TokenCommand::Hash,
        } => {
            let mut token = String::new();
            std::io::stdin().read_to_string(&mut token)?;
            println!("{}", token_hash(&token));
            Ok(())
        }
        Command::Serve => serve(),
    }
}

fn serve() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("TANDEM_RELAY_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .json()
        .with_current_span(false)
        .with_writer(std::io::stderr)
        .init();
    let config = Config::from_env(|k| std::env::var(k).ok())?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let listener = tokio::net::TcpListener::bind(config.listen)
            .await
            .with_context(|| config.listen.to_string())?;
        let addr = listener.local_addr()?;
        tracing::info!(%addr, version = tandem_relay::VERSION, push = ?config.push, tokens = config.token_hashes.len(), "listening");
        // Tests and local runs read the bound port from this line.
        println!("listening on {addr}");
        let relay = Relay::new(config)?;
        tandem_relay::serve(listener, relay, shutdown_signal()).await?;
        Ok(())
    })
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        std::future::pending::<()>().await;
        return;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

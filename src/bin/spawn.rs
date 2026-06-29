//! Claude Spawn CLI
//!
//! Simple CLI for spawning Claude processes through the orchestrator.
//! Use this instead of calling claude directly.
//!
//! Usage:
//!   echo "your prompt" | claude-spawn --task-type research
//!   claude-spawn --task-type trading --prompt "analyze BTC"

use anyhow::{Context, Result};
use clap::Parser;
use claude_orchestrator::{SpawnRequest, DEFAULT_PORT};
use std::io::{self, Read};

#[derive(Parser, Debug)]
#[command(name = "claude-spawn")]
#[command(about = "Spawn Claude through the orchestrator")]
struct Args {
    /// Task type for categorization
    #[arg(short, long)]
    task_type: String,

    /// Prompt to send (reads from stdin if not provided)
    #[arg(short, long)]
    prompt: Option<String>,

    /// Description for logging
    #[arg(short, long)]
    description: Option<String>,

    /// Model to use (e.g., opus, sonnet)
    #[arg(short, long)]
    model: Option<String>,

    /// Maximum turns
    #[arg(long, default_value_t = 10)]
    max_turns: u32,

    /// Timeout in seconds
    #[arg(long, default_value_t = 600)]
    timeout: u64,

    /// Who/what is spawning this
    #[arg(long)]
    spawned_by: Option<String>,

    /// Working directory for the process
    #[arg(long)]
    working_dir: Option<String>,

    /// Orchestrator URL
    #[arg(long, default_value_t = format!("http://127.0.0.1:{}", DEFAULT_PORT))]
    orchestrator_url: String,

    /// Output format: text (default) or json
    #[arg(long, default_value = "text")]
    output: String,

    /// Don't wait for completion, return process ID immediately
    #[arg(long)]
    async_mode: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    // Get prompt from args or stdin
    let prompt = if let Some(p) = args.prompt {
        p
    } else {
        let mut buffer = String::new();
        io::stdin()
            .read_to_string(&mut buffer)
            .context("Failed to read prompt from stdin")?;
        buffer
    };

    if prompt.trim().is_empty() {
        eprintln!("Error: Empty prompt");
        std::process::exit(1);
    }

    // Build spawn request
    let request = SpawnRequest {
        task_type: args.task_type.clone(),
        prompt,
        description: args.description,
        model: args.model,
        max_turns: Some(args.max_turns),
        working_dir: args.working_dir,
        extra_args: None,
        spawned_by: args.spawned_by,
        timeout_secs: Some(args.timeout),
    };

    // Send to orchestrator
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{}/spawn", args.orchestrator_url))
        .json(&request)
        .send()
        .await
        .context("Failed to connect to orchestrator")?;

    if !response.status().is_success() {
        let error_text = response.text().await.unwrap_or_default();
        eprintln!("Orchestrator error: {}", error_text);
        std::process::exit(1);
    }

    let spawn_response: claude_orchestrator::process::SpawnResponse = response
        .json()
        .await
        .context("Failed to parse orchestrator response")?;

    // Output based on format
    match args.output.as_str() {
        "json" => {
            println!("{}", serde_json::to_string_pretty(&spawn_response)?);
        }
        _ => {
            if let Some(error) = &spawn_response.error {
                eprintln!("Error: {}", error);
                std::process::exit(1);
            }

            if let Some(result) = &spawn_response.result {
                println!("{}", result);
            }

            // Print usage summary to stderr
            if let Some(usage) = &spawn_response.usage {
                eprintln!(
                    "\n[Process {} | ${:.4} | {} turns | {}ms]",
                    spawn_response.process_id,
                    usage.cost_usd,
                    usage.turns_used,
                    usage.duration_ms
                );
            }
        }
    }

    Ok(())
}

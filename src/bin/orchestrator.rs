//! Claude Orchestrator Daemon
//!
//! This is the central daemon that manages all Claude process spawning.
//! Run this as a service - all Claude spawns must go through its HTTP API.

use anyhow::{Context, Result};
use clap::Parser;
use claude_orchestrator::{
    api::{create_router, AppState},
    loop_controller::{run_loop, LoopController},
    AgentRegistry, Board, BoardStore, MetricsStore, ObjectiveStore, OutputManager,
    ProcessManager, PromptRegistry, WorktreeManager, DEFAULT_PORT,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::net::TcpListener;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Parser, Debug)]
#[command(name = "orchestrator")]
#[command(about = "Claude Orchestrator - centralized process management")]
struct Args {
    /// Port to listen on
    #[arg(short, long, default_value_t = DEFAULT_PORT)]
    port: u16,

    /// Database file path
    #[arg(short, long, default_value = "state/orchestrator/metrics.db")]
    database: PathBuf,

    /// Working directory for spawned processes
    #[arg(short, long, default_value = ".")]
    working_dir: String,

    /// Directory containing prompt templates
    #[arg(long, default_value = "agents/prompts")]
    prompts_dir: PathBuf,

    /// Agent configuration file (TOML) - single source of truth
    #[arg(long, default_value = "config/agents.toml")]
    agents_config: PathBuf,

    /// Maximum concurrent processes (0 = unlimited)
    #[arg(long, default_value_t = 0)]
    max_concurrent: usize,

    /// Write secret to file (for wrapper script)
    #[arg(long)]
    write_secret: Option<PathBuf>,

    /// Enable board integration (boards stored in database)
    #[arg(long, action = clap::ArgAction::Set, default_value_t = true)]
    enable_boards: bool,

    /// Enable git worktree management for coder soldiers
    #[arg(long, action = clap::ArgAction::Set, default_value_t = true)]
    enable_worktrees: bool,

    /// Enable the agent spawning loop (capo heartbeat)
    #[arg(long, action = clap::ArgAction::Set, default_value_t = true)]
    enable_loop: bool,

    /// Loop interval in seconds (default: 1200 = 20 minutes)
    #[arg(long, default_value_t = 1200)]
    loop_interval: u64,

    /// Start the loop enabled (requires --enable-loop)
    #[arg(long, action = clap::ArgAction::Set, default_value_t = true)]
    loop_start_enabled: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize tracing
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,claude_orchestrator=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let args = Args::parse();

    tracing::info!(
        port = args.port,
        database = %args.database.display(),
        working_dir = %args.working_dir,
        prompts_dir = %args.prompts_dir.display(),
        "Starting Claude Orchestrator"
    );

    // Create database directory if needed
    if let Some(parent) = args.database.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("Failed to create database directory: {}", parent.display()))?;
    }

    // Initialize store
    let store = MetricsStore::new(&args.database)
        .await
        .context("Failed to initialize metrics store")?;

    // Initialize process manager (clone store since BoardStore also needs it)
    let mut manager = ProcessManager::new(store.clone(), &args.working_dir)
        .await
        .context("Failed to initialize process manager")?;

    if args.max_concurrent > 0 {
        manager.set_max_concurrent(args.max_concurrent);
    }

    // Initialize prompt registry
    let prompts = PromptRegistry::new(&args.prompts_dir)
        .await
        .context("Failed to initialize prompt registry")?;

    let prompt_count = prompts.count().await;
    tracing::info!(count = prompt_count, "Prompt templates loaded");

    // Initialize agent registry from TOML config (single source of truth)
    let agents = AgentRegistry::from_file(&args.agents_config)
        .with_context(|| format!("Failed to load agent config: {}", args.agents_config.display()))?;

    tracing::info!(
        config = %args.agents_config.display(),
        agents = agents.list_agents().len(),
        capos = agents.list_capos().len(),
        soldiers = agents.list_soldiers().len(),
        "Agent configurations loaded from TOML"
    );

    // Initialize output manager
    let output = OutputManager::new(&args.working_dir)
        .await
        .context("Failed to initialize output manager")?;

    // Initialize board store (uses same database as metrics)
    let boards = if args.enable_boards {
        tracing::info!("Board integration enabled (using database)");
        Some(BoardStore::new(store.clone()))
    } else {
        tracing::info!("Board integration disabled");
        None
    };

    // Ensure boards exist for all capo domains defined in agents.toml
    // This is the single source of truth for which domains should have boards
    if let Some(ref board_store) = boards {
        ensure_boards_for_capos(&agents, board_store)
            .await
            .context("Failed to ensure boards for capo domains")?;
    }

    // Initialize worktree manager
    let worktree = if args.enable_worktrees {
        match WorktreeManager::new(&args.working_dir) {
            Ok(mgr) => {
                tracing::info!(
                    worktrees_dir = %mgr.worktrees_dir().display(),
                    base_branch = mgr.base_branch(),
                    "Worktree management enabled"
                );
                Some(Arc::new(mgr))
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "Failed to initialize worktree manager, disabling worktrees"
                );
                None
            }
        }
    } else {
        tracing::info!("Worktree management disabled");
        None
    };

    // Write secret to file if requested
    if let Some(secret_path) = &args.write_secret {
        tokio::fs::write(secret_path, manager.secret())
            .await
            .with_context(|| format!("Failed to write secret to: {}", secret_path.display()))?;
        tracing::info!(path = %secret_path.display(), "Wrote orchestrator secret to file");
    }

    // Log the secret for setup
    tracing::info!(
        secret = %manager.secret(),
        "Orchestrator secret (use for wrapper script setup)"
    );

    // Initialize objectives store (uses same database as metrics)
    let objectives = Arc::new(ObjectiveStore::new(store.clone()));
    tracing::info!("Objectives hierarchy enabled");

    // Wrap in Arc for sharing across tasks and handlers
    let manager = Arc::new(manager);
    let prompts = Arc::new(prompts);
    let agents = Arc::new(agents);
    let boards = boards.map(Arc::new);

    // Initialize loop controller
    let loop_controller = if args.enable_loop {
        let controller = Arc::new(LoopController::new(args.loop_interval));

        // Start enabled if requested
        if args.loop_start_enabled {
            controller.enable(Some("startup".to_string())).await;
        }

        tracing::info!(
            interval_secs = args.loop_interval,
            start_enabled = args.loop_start_enabled,
            "Loop controller enabled"
        );

        Some(controller)
    } else {
        tracing::info!("Loop controller disabled");
        None
    };

    // Create app state
    let state = Arc::new(AppState {
        manager: manager.clone(),
        prompts: prompts.clone(),
        agents: agents.clone(),
        output,
        boards: boards.clone(),
        objectives: Some(objectives.clone()),
        worktree: worktree.clone(),
        loop_controller: loop_controller.clone(),
    });

    // Spawn the loop task if enabled
    if let Some(ref controller) = loop_controller {
        let loop_controller = controller.clone();
        let loop_manager = manager.clone();
        let loop_prompts = prompts.clone();
        let loop_agents = agents.clone();
        let loop_boards = boards.clone();
        let loop_objectives = Some(objectives.clone());
        let loop_worktree = worktree.clone();
        let loop_results_dir = std::path::PathBuf::from(&args.working_dir).join("agents/results");

        tokio::spawn(async move {
            run_loop(
                loop_controller,
                loop_manager,
                loop_prompts,
                loop_agents,
                loop_boards,
                loop_objectives,
                loop_worktree,
                loop_results_dir,
            )
            .await;
        });

        tracing::info!("Loop background task spawned");
    }

    // Create router
    let app = create_router(state);

    // Bind and serve
    let addr = SocketAddr::from(([127, 0, 0, 1], args.port));
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("Failed to bind to {}", addr))?;

    tracing::info!(%addr, "Orchestrator listening");
    println!("Claude Orchestrator running on http://{}", addr);
    println!();
    println!("API Endpoints:");
    println!("  Health & Status:");
    println!("    GET  /health              - Quick health check");
    println!("    GET  /status              - Full system status");
    println!();
    println!("  Agent Spawning (RECOMMENDED):");
    println!("    POST /agent/spawn         - Unified spawn (handles everything)");
    println!("    GET  /agent/types         - List all agent/capo/soldier types");
    println!();
    println!("  Process Management:");
    println!("    POST /spawn               - Raw spawn (manual config)");
    println!("    GET  /processes           - List recent processes");
    println!("    GET  /processes/active    - List active processes");
    println!("    GET  /processes/:id       - Get process details");
    println!("    POST /processes/:id/kill  - Kill a process");
    println!();
    println!("  Metrics:");
    println!("    GET  /metrics             - Usage metrics");
    println!("    GET  /metrics/by-task/:t  - Metrics by task type");
    println!();
    println!("  Prompts:");
    println!("    GET  /prompts             - List prompt templates");
    println!("    GET  /prompts/:name       - Get a prompt template");
    println!("    POST /prompts/:name/render - Render with variables");
    println!("    POST /prompts/reload      - Reload from disk");
    println!();
    println!("  Sanitization:");
    println!("    POST /sanitize            - Sanitize content");
    println!("    POST /sanitize/check      - Check for suspicious patterns");
    println!();
    if args.enable_boards {
        println!("  Boards (Kanban):");
        println!("    GET  /boards              - List all boards");
        println!("    GET  /boards/:domain      - Get board with tasks");
        println!("    GET  /boards/:d/tasks     - List tasks");
        println!("    POST /boards/:d/tasks     - Create task");
        println!("    GET  /boards/:d/tasks/:id - Get task");
        println!("    PATCH /boards/:d/tasks/:id - Update task");
        println!("    POST /boards/:d/tasks/:id/transition - Change status");
        println!("    GET  /boards/:d/tasks/:id/metrics - Task metrics");
        println!("    GET  /boards/:d/tasks/:id/processes - Task spawns");
        println!("    POST /boards/:d/tasks/:id/handoff - Cross-domain handoff");
    } else {
        println!("  Boards: Disabled (use --enable-boards to enable)");
    }
    println!();
    if args.enable_worktrees {
        println!("  Worktrees (Git):");
        println!("    GET  /worktrees              - List all active worktrees");
        println!("    GET  /worktrees/:ticket      - Get worktree info");
        println!("    POST /worktrees/:ticket/check - Check if mergeable");
        println!("    POST /worktrees/:ticket/rebase - Rebase onto main");
        println!("    POST /worktrees/:ticket/pr   - Create PR for worktree");
        println!("    POST /worktrees/:ticket/approve - Approve PR");
        println!("    POST /worktrees/:ticket/merge - Merge PR and cleanup");
    } else {
        println!("  Worktrees: Disabled (use --enable-worktrees to enable)");
    }
    println!();
    if args.enable_loop {
        println!("  Loop Controller (Agent Spawning):");
        println!("    GET  /loop/status            - Get loop status");
        println!("    POST /loop/enable            - Enable the loop");
        println!("    POST /loop/disable           - Disable the loop");
        println!();
        println!("  Loop interval: {} seconds ({:.1} minutes)",
                 args.loop_interval, args.loop_interval as f64 / 60.0);
        println!("  Loop start enabled: {}", args.loop_start_enabled);
    } else {
        println!("  Loop Controller: Disabled (use --enable-loop to enable)");
    }
    println!();
    println!("  Objectives (Hierarchical Goals):");
    println!("    GET  /objectives              - List all objectives");
    println!("    POST /objectives              - Create objective (goal/milestone/sprint)");
    println!("    GET  /objectives/:id          - Get objective with children");
    println!("    PATCH /objectives/:id         - Update objective");
    println!("    DELETE /objectives/:id        - Delete objective");
    println!("    GET  /objectives/:id/chain    - Get ancestor chain");
    println!("    GET  /objectives/:id/children - List children");
    println!("    GET  /objectives/:id/tasks    - List linked tasks");
    println!();
    println!("  Task-Objective Linking:");
    println!("    POST /tasks/:domain/:id/objective   - Link task to objective");
    println!("    DELETE /tasks/:domain/:id/objective - Unlink task");
    println!("    GET  /tasks/:domain/:id/context     - Get task context chain");

    axum::serve(listener, app)
        .await
        .context("Server error")?;

    Ok(())
}

/// Ensure boards exist for all capo domains defined in agents.toml
///
/// agents.toml is the single source of truth for which domains should have boards.
/// This function creates empty boards for any capo domains that don't have a board yet.
async fn ensure_boards_for_capos(agents: &AgentRegistry, store: &BoardStore) -> Result<()> {
    let capo_domains: Vec<&str> = agents.list_capos();

    if capo_domains.is_empty() {
        tracing::warn!("No capo domains found in agents.toml");
        return Ok(());
    }

    // Get existing boards
    let existing_boards = store.list_boards().await?;
    let existing_set: std::collections::HashSet<_> = existing_boards.iter().collect();

    let mut created = 0;

    for domain in &capo_domains {
        if !existing_set.contains(&domain.to_string()) {
            // Get capo config for description
            let description = agents
                .get_capo(domain)
                .map(|c| c.description.clone())
                .unwrap_or_else(|| format!("{} domain", domain));

            // Create empty board with mandate from capo description
            let board = Board {
                domain: domain.to_string(),
                mandate: Some(description),
                status: "active".to_string(),
                cycle: 1,
                created_at: Some(chrono::Utc::now()),
                note: Some(format!("Auto-created from agents.toml capo definition")),
                standing_tasks: Vec::new(),
                tasks: Vec::new(),
                extra: std::collections::HashMap::new(),
            };

            store.save_board(domain, &board).await?;
            tracing::info!(domain = domain, "Created board for capo domain");
            created += 1;
        }
    }

    // Log any orphan boards (in DB but not in agents.toml)
    for existing in &existing_boards {
        if !capo_domains.contains(&existing.as_str()) {
            tracing::warn!(
                domain = existing.as_str(),
                "Orphan board exists in database but no capo defined in agents.toml"
            );
        }
    }

    if created > 0 {
        tracing::info!(count = created, "Created boards for new capo domains");
    } else {
        tracing::debug!("All capo domains already have boards");
    }

    Ok(())
}

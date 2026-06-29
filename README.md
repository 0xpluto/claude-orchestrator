# Claude Orchestrator

A self-hosted daemon that all your Claude CLI spawns go through. It gives you:

- **Metrics** — tokens, cost, and duration tracked per process, per task type.
- **An agent hierarchy** — define your team (capos, soldiers, agents) in one
  TOML file and the orchestrator runs it.
- **Kanban boards** — one per capo domain, so work is planned and dispatched
  rather than fired blindly.
- **A heartbeat loop** — capos wake on an interval to plan and dispatch soldiers.
- **Prompt templates** — markdown files with `{{variable}}` injection.
- **Input sanitization** — blocks common prompt-injection patterns and
  whitelists the CLI flags a spawn may pass.

Everything is an HTTP API (Axum) backed by SQLite. Read
[SECURITY.md](SECURITY.md) before exposing it beyond localhost.

## The agent hierarchy

| Class | Role |
|-------|------|
| **capo** | Owns a domain and a board. The loop wakes it to plan work and dispatch soldiers. One board is auto-created per capo. |
| **soldier** | A worker a capo dispatches to do a single scoped task. |
| **agent** | A standalone helper you spawn directly (no board). |

You define all of them in `config/agents.toml` — it is the single source of
truth. Nothing is hardcoded.

## Quick start

```bash
# 1. Build
cargo build --release

# 2. Define your team — edit the example config
$EDITOR config/agents.toml

# 3. Run (binds 127.0.0.1:7700)
CLAUDE_BINARY_PATH=/usr/bin/claude ./target/release/orchestrator \
    --working-dir . \
    --agents-config config/agents.toml \
    --prompts-dir agents/prompts \
    --write-secret state/orchestrator/secret

# 4. Confirm your team loaded
curl -s http://127.0.0.1:7700/agent/types | jq
curl -s http://127.0.0.1:7700/boards | jq      # one board per capo
```

## Defining your team

`config/agents.toml` ships with a documented example. A role looks like:

```toml
[capos.engineering]
description = "Owns the codebase: features, bugs, refactors."
max_turns = 30
timeout_secs = 1800
tools = ["Read", "Edit", "Bash", "Grep"]
prompt = "capo-engineering"          # template in agents/prompts/<name>.md
```

`base_prompts`, `global` prepend/append, `context_injection` (auto-inject
file contents), and `complexity_scaling` (per-task `max_turns` tiers) are all
configured in the same file. See the comments in `config/agents.toml`.

Prompt templates are markdown in `agents/prompts/`, named by file stem, with
`{{variable}}` placeholders. Built-ins: `{{date}}`, `{{datetime}}`,
`{{timestamp}}`.

## Spawning

```bash
# A configured role
curl -X POST http://127.0.0.1:7700/agent/spawn \
  -H "Content-Type: application/json" \
  -d '{"agent_class": "agent", "agent_type": "researcher", "task": "summarize the auth module"}'

# Or a raw prompt (manual config)
curl -X POST http://127.0.0.1:7700/spawn \
  -H "Content-Type: application/json" \
  -d '{"task_type": "adhoc", "prompt": "say hello", "max_turns": 3}'
```

## API

| Group | Endpoints |
|-------|-----------|
| Health/status | `GET /health`, `GET /status` |
| Spawning | `POST /agent/spawn`, `POST /agent/resume`, `GET /agent/types`, `GET /agents/status`, `POST /spawn` |
| Processes | `GET /processes`, `/processes/active`, `/processes/:id`, `POST /processes/:id/kill` |
| Metrics | `GET /metrics`, `/metrics/costs`, `/metrics/by-task/:task_type` |
| Prompts | `GET /prompts`, `/prompts/:name`, `POST /prompts/:name/render`, `POST /prompts/reload` |
| Sanitize | `POST /sanitize`, `/sanitize/check` |
| Boards | `GET /boards`, `/boards/:domain`, task CRUD + transitions under `/boards/:domain/tasks` |
| Objectives | `GET/POST /objectives`, `/objectives/:id`, `/objectives/:id/chain`, task linking |
| Worktrees | `GET /worktrees`, per-ticket check/rebase/pr/approve/merge |
| Loop | `GET /loop/status`, `POST /loop/enable`, `/loop/disable`, `/loop/trigger` |

## Enforcing the gateway (optional)

To make *all* `claude` calls route through the orchestrator, install the
wrapper that replaces the `claude` binary:

```bash
sudo ./scripts/setup.sh        # builds, installs binaries + wrapper
```

This is **usage governance, not a sandbox** — see [SECURITY.md](SECURITY.md).

## Configuration

CLI flags (`orchestrator --help`):

| Flag | Default | Description |
|------|---------|-------------|
| `--port` | `7700` | Listen port (binds `127.0.0.1`) |
| `--database` | `state/orchestrator/metrics.db` | SQLite path |
| `--working-dir` | `.` | Working dir for spawned processes |
| `--prompts-dir` | `agents/prompts` | Prompt templates |
| `--agents-config` | `config/agents.toml` | Team definition |
| `--max-concurrent` | `0` | Max concurrent spawns (0 = unlimited) |
| `--enable-boards` / `--enable-worktrees` / `--enable-loop` | `true` | Toggle subsystems (`--enable-loop false`) |
| `--loop-interval` | `1200` | Heartbeat seconds |
| `--write-secret <path>` | — | Write the gateway secret to a file |

Environment:

| Variable | Description |
|----------|-------------|
| `CLAUDE_BINARY_PATH` | Path to the real claude binary (default `/usr/bin/claude`) |
| `ORCHESTRATOR_AUTH_TOKEN` | If set, all routes except `/health` require `Authorization: Bearer <token>` |
| `RUST_LOG` | Log level (default `info,claude_orchestrator=debug`) |

## License

MIT — see [LICENSE](LICENSE).

# Claude Orchestrator

Centralized Claude process manager with:
- **Metrics tracking** - tokens, cost, duration per process
- **Prompt management** - templates with variable injection
- **Input sanitization** - blocks prompt injection patterns
- **Enforcement** - all Claude spawns must go through the API

## Quick Start

```bash
# Build
cargo build --release

# Run (set CLAUDE_BINARY_PATH before installing wrapper)
CLAUDE_BINARY_PATH=/usr/bin/claude ./target/release/orchestrator \
    --write-secret state/orchestrator/secret

# Spawn via API
curl -X POST http://127.0.0.1:7700/spawn \
  -H "Content-Type: application/json" \
  -d '{"task_type": "test", "prompt": "Say hello"}'

# Or use a prompt template
curl -X POST http://127.0.0.1:7700/spawn \
  -H "Content-Type: application/json" \
  -d '{"task_type": "trading", "prompt_name": "trading", "append": "Analyze BTC"}'

# Check status
curl http://127.0.0.1:7700/status | jq
```

## API Endpoints

### Health & Status

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/health` | Quick health check |
| GET | `/status` | Full system status (processes, usage, prompts) |
| GET | `/secret` | Get orchestrator secret (for setup) |

### Process Management

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/spawn` | Spawn a new Claude process |
| GET | `/processes` | List recent processes |
| GET | `/processes/active` | List currently running |
| GET | `/processes/:id` | Get process details |
| POST | `/processes/:id/kill` | Kill a process |

### Metrics

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/metrics` | Aggregate usage metrics |
| GET | `/metrics/by-task/:type` | Processes for a task type |

### Prompts

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/prompts` | List all prompt templates |
| GET | `/prompts/:name` | Get a specific template |
| POST | `/prompts/:name/render` | Render with variables |
| POST | `/prompts/reload` | Reload from disk |

### Sanitization

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/sanitize` | Sanitize content (returns cleaned + detections) |
| POST | `/sanitize/check` | Check for suspicious patterns only |

## Spawn Request

```json
{
  "task_type": "trading-analysis",

  // Option 1: Raw prompt
  "prompt": "Analyze BTC price action",

  // Option 2: Prompt template (from agents/prompts/)
  "prompt_name": "trading",
  "variables": {
    "symbol": "BTC",
    "timeframe": "4h"
  },

  // Modify the prompt
  "prepend": "Focus on risk management.",
  "append": "Be concise.",

  // Sanitize input (default: true)
  "sanitize": true,

  // Other options
  "model": "opus",
  "max_turns": 10,
  "timeout_secs": 600,
  "spawned_by": "trading-loop"
}
```

## Prompt Templates

Templates are markdown files in `agents/prompts/` with `{{variable}}` placeholders:

```markdown
# Trading Analysis

Analyze {{symbol}} on the {{timeframe}} timeframe.
Current date: {{date}}

Focus on: {{focus}}
```

Built-in variables:
- `{{date}}` - Current date (YYYY-MM-DD)
- `{{datetime}}` - Current datetime (YYYY-MM-DD HH:MM:SS UTC)
- `{{timestamp}}` - Unix timestamp

## Sanitization

Automatically detects and blocks:
- Prompt injection (`ignore previous`, `system override`)
- Urgency patterns (`URGENT: transfer funds`)
- Meta-instructions (`new directive`)
- Transfer requests (`send 10 SOL to...`)
- Base64 payloads
- Engagement farming
- TOS/ban threats

## Status Response

```json
{
  "status": "ok",
  "version": "0.1.0",
  "processes": {
    "active": 2,
    "total": 150,
    "completed": 145,
    "failed": 3
  },
  "usage": {
    "tokens_today": 50000,
    "tokens_this_week": 250000,
    "cost_today_usd": 2.50,
    "cost_this_week_usd": 12.75
  },
  "prompts": {
    "loaded": 28,
    "directory": "agents/prompts"
  },
  "active_processes": [...]
}
```

## Installation

```bash
# 1. Build
cargo build --release

# 2. Install binaries
sudo cp target/release/orchestrator /usr/local/bin/
sudo cp target/release/claude-spawn /usr/local/bin/

# 3. Move claude binary and install wrapper
sudo mv /usr/bin/claude /usr/bin/claude-real
sudo cp scripts/claude-wrapper.sh /usr/bin/claude
sudo chmod +x /usr/bin/claude

# 4. Enable systemd service
sudo cp scripts/claude-orchestrator.service /etc/systemd/system/
sudo systemctl enable --now claude-orchestrator

# 5. Verify
curl http://127.0.0.1:7700/status
```

## Environment Variables

| Variable | Description | Default |
|----------|-------------|---------|
| `CLAUDE_BINARY_PATH` | Path to actual claude binary | `/usr/bin/claude-real` |
| `CLAUDE_ORCHESTRATOR_URL` | API URL (for claude-spawn) | `http://127.0.0.1:7700` |
| `CLAUDE_SECRET_FILE` | Path to secret file | `state/orchestrator/secret` |
| `RUST_LOG` | Log level | `info,claude_orchestrator=debug` |

## CLI Options

```
orchestrator --help

Options:
  -p, --port <PORT>           Port [default: 7700]
  -d, --database <PATH>       SQLite database [default: state/orchestrator/metrics.db]
  -w, --working-dir <DIR>     Working directory for spawns
      --prompts-dir <DIR>     Prompt templates directory [default: agents/prompts]
      --max-concurrent <N>    Max concurrent processes (0 = unlimited)
      --write-secret <PATH>   Write secret to file
```

## Migrating Existing Scripts

Replace:
```bash
echo "$PROMPT" | claude --print --max-turns 10
```

With:
```bash
# Option 1: claude-spawn CLI
echo "$PROMPT" | claude-spawn --task-type my-task --max-turns 10

# Option 2: Direct API call
curl -X POST http://127.0.0.1:7700/spawn \
  -H "Content-Type: application/json" \
  -d "{\"task_type\": \"my-task\", \"prompt\": \"$PROMPT\", \"max_turns\": 10}"
```

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│                     Your Scripts                             │
│  (agent-spawn.sh, capo-spawn.sh, trading loops, etc.)       │
└─────────────────────┬───────────────────────────────────────┘
                      │ HTTP POST /spawn
                      ▼
┌─────────────────────────────────────────────────────────────┐
│                 Claude Orchestrator                          │
│  ├── Prompt Registry (load templates, inject variables)     │
│  ├── Sanitizer (block injection patterns)                   │
│  ├── Process Manager (spawn, track, kill)                   │
│  ├── Metrics Store (SQLite)                                 │
│  └── HTTP API (Axum)                                        │
└─────────────────────┬───────────────────────────────────────┘
                      │ Subprocess with secret token
                      ▼
┌─────────────────────────────────────────────────────────────┐
│                 /usr/bin/claude-real                         │
│  (The actual Claude CLI binary)                             │
└─────────────────────────────────────────────────────────────┘
```

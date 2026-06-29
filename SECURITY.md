# Security

Read this before exposing the orchestrator beyond your own machine.

## 1. Authentication is off by default

The API only requires auth when `ORCHESTRATOR_AUTH_TOKEN` is set. With no
token:

- every route except `/health` is open, and
- CORS is set to allow any origin.

This is safe **only** because the daemon binds to `127.0.0.1`. If you put it
behind a reverse proxy, change the bind address, or forward the port, set
`ORCHESTRATOR_AUTH_TOKEN` first. Without a token, anyone who can reach the
port can spawn Claude processes as the daemon's user.

## 2. The claude wrapper is governance, not a sandbox

`scripts/claude-wrapper.sh` replaces `claude` so that spawns are routed
through the orchestrator (for metrics, cost tracking, and sanitization). It
checks an env-var token written by the daemon.

It is **enforcement by convention, not a security boundary.** Anyone who can
invoke `claude-real` directly, or set `CLAUDE_ORCHESTRATOR_TOKEN`, bypasses
it. Treat it as cost/usage control, not isolation.

## 3. It runs code autonomously

The orchestrator spawns `claude --print` non-interactively with whatever
tools each role is granted in `config/agents.toml` — which can include
`Bash` and `Edit`. The heartbeat loop does this unattended on an interval.

Consequences:

- Grant the minimum tools per role in `agents.toml`.
- Run it as a dedicated, unprivileged user, ideally in a container or VM.
- The agent acts on the contents of `--working-dir`; point it only at repos
  you accept being modified.

## Input sanitization

`src/sanitize.rs` blocks common prompt-injection patterns and whitelists the
CLI flags a spawn request may pass via `extra_args`. It reduces risk from
untrusted prompt content; it is not a guarantee. Do not feed fully untrusted
input to high-privilege roles.

## Reporting

Report vulnerabilities privately via [TODO: contact / advisory link] rather
than a public issue.

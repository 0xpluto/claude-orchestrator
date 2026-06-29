#!/bin/bash
# Claude Wrapper Script
#
# This script replaces /usr/bin/claude to enforce all spawns go through
# the orchestrator. Only the orchestrator daemon can bypass this by
# setting the CLAUDE_ORCHESTRATOR_TOKEN environment variable.
#
# Installation:
#   1. sudo mv /usr/bin/claude /usr/bin/claude-real
#   2. sudo cp claude-wrapper.sh /usr/bin/claude
#   3. sudo chmod +x /usr/bin/claude
#   4. Start the orchestrator daemon
#
# The wrapper reads the expected token from a file that the orchestrator
# writes at startup.

set -e

ORCHESTRATOR_URL="${CLAUDE_ORCHESTRATOR_URL:-http://127.0.0.1:7700}"
SECRET_FILE="${CLAUDE_SECRET_FILE:-/var/lib/claude-orchestrator/secret}"
REAL_CLAUDE="${CLAUDE_BINARY_PATH:-/usr/bin/claude-real}"

# Check if this is being called by the orchestrator
if [ -n "$CLAUDE_ORCHESTRATOR_TOKEN" ]; then
    # Verify the token matches
    if [ -f "$SECRET_FILE" ]; then
        EXPECTED_TOKEN=$(cat "$SECRET_FILE" 2>/dev/null || echo "")
        if [ "$CLAUDE_ORCHESTRATOR_TOKEN" = "$EXPECTED_TOKEN" ] && [ -n "$EXPECTED_TOKEN" ]; then
            # Token matches - pass through to real claude
            exec "$REAL_CLAUDE" "$@"
        fi
    fi

    # Token doesn't match - this is a bypass attempt
    echo "ERROR: Invalid orchestrator token" >&2
    exit 1
fi

# Direct call detected - refuse and guide to orchestrator
cat >&2 <<EOF
================================================================================
DIRECT CLAUDE ACCESS BLOCKED
================================================================================

All Claude processes must go through the orchestrator for:
- Token usage tracking
- Cost monitoring
- Process management
- Rate limiting

Use the orchestrator API instead:

  # Via curl:
  curl -X POST ${ORCHESTRATOR_URL}/spawn \\
    -H "Content-Type: application/json" \\
    -d '{"task_type": "your-task", "prompt": "your prompt"}'

  # Via claude-spawn CLI:
  echo "your prompt" | claude-spawn --task-type your-task

  # Check metrics:
  curl ${ORCHESTRATOR_URL}/metrics

Orchestrator status:
EOF

# Check if orchestrator is running
if curl -s "${ORCHESTRATOR_URL}/health" > /dev/null 2>&1; then
    echo "  Running at ${ORCHESTRATOR_URL}" >&2
else
    echo "  NOT RUNNING - start with: orchestrator" >&2
fi

echo "================================================================================" >&2
exit 1

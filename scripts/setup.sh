#!/bin/bash
# Claude Orchestrator Setup Script
#
# This script:
# 1. Builds the orchestrator binaries
# 2. Moves the real claude binary
# 3. Installs the wrapper
# 4. Creates a systemd service (optional)
#
# Run with sudo for system-wide installation

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
INSTALL_DIR="/usr/local/bin"
REAL_CLAUDE="/usr/bin/claude-real"
WRAPPER_DEST="/usr/bin/claude"
# Where the orchestrator keeps runtime state (db + secret). Override with env.
STATE_DIR="${ORCHESTRATOR_HOME:-/var/lib/claude-orchestrator}"
# User that will own the state dir / run the service (the invoking user under sudo).
RUN_USER="${SUDO_USER:-$(id -un)}"

echo "Claude Orchestrator Setup"
echo "========================="
echo ""

# Check if running as root for system installation
if [ "$EUID" -ne 0 ]; then
    echo "Note: Not running as root. Will build but not install system-wide."
    echo "Run with sudo for full installation."
    SYSTEM_INSTALL=false
else
    SYSTEM_INSTALL=true
fi

# Build
echo "[1/5] Building orchestrator..."
cd "$PROJECT_DIR"
cargo build --release

echo "[2/5] Checking binaries..."
ls -la target/release/orchestrator target/release/claude-spawn

if [ "$SYSTEM_INSTALL" = true ]; then
    echo "[3/5] Installing binaries to ${INSTALL_DIR}..."
    cp target/release/orchestrator "$INSTALL_DIR/"
    cp target/release/claude-spawn "$INSTALL_DIR/"
    chmod +x "$INSTALL_DIR/orchestrator" "$INSTALL_DIR/claude-spawn"

    echo "[4/5] Setting up claude wrapper..."
    if [ -f "/usr/bin/claude" ] && [ ! -f "$REAL_CLAUDE" ]; then
        echo "  Moving /usr/bin/claude to $REAL_CLAUDE"
        mv /usr/bin/claude "$REAL_CLAUDE"
    elif [ -f "$REAL_CLAUDE" ]; then
        echo "  $REAL_CLAUDE already exists"
    else
        echo "  WARNING: /usr/bin/claude not found!"
    fi

    echo "  Installing wrapper to $WRAPPER_DEST"
    cp "$SCRIPT_DIR/claude-wrapper.sh" "$WRAPPER_DEST"
    chmod +x "$WRAPPER_DEST"

    echo "[5/5] Creating state directory..."
    mkdir -p "$STATE_DIR"
    chown -R "$RUN_USER:$RUN_USER" "$STATE_DIR"

    echo ""
    echo "Installation complete!"
    echo ""
    echo "Next steps:"
    echo "  1. Start the orchestrator:"
    echo "     orchestrator --write-secret $STATE_DIR/secret"
    echo ""
    echo "  2. Test spawning:"
    echo "     echo 'hello' | claude-spawn --task-type test"
    echo ""
    echo "  3. Check metrics:"
    echo "     curl http://127.0.0.1:7700/metrics"
else
    echo "[3/5] Skipping system installation (not root)"
    echo "[4/5] Skipping wrapper setup (not root)"
    echo "[5/5] Creating local state directory..."
    mkdir -p "$PROJECT_DIR/state/orchestrator"

    echo ""
    echo "Build complete! Binaries at:"
    echo "  $PROJECT_DIR/target/release/orchestrator"
    echo "  $PROJECT_DIR/target/release/claude-spawn"
    echo ""
    echo "To complete installation, run:"
    echo "  sudo $0"
fi

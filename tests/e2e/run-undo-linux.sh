#!/bin/bash
set -euo pipefail

# Build UNF from the working tree inside the Linux E2E image and run the
# undo-tool regression cases (mirrors thecodeworm/agent-undo-test fixture).
# Extra arguments are passed to undo_regression.py (for example: --only no_git).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

echo "=== E2E Undo Regression: Linux (Docker, from source) ==="
docker build --platform linux/amd64 -f "$SCRIPT_DIR/Dockerfile.e2e-source" -t unf-e2e-source "$SCRIPT_DIR"

docker run --rm \
    --platform linux/amd64 \
    -v "$REPO_ROOT:/src:ro" \
    -v "$SCRIPT_DIR/undo_regression.py:/home/linuxbrew/undo_regression.py:ro" \
    -e UNDO_CASES="${UNDO_CASES:-}" \
    -e UNDO_BASELINE_TIMEOUT="${UNDO_BASELINE_TIMEOUT:-30}" \
    -e UNDO_TIMEOUT="${UNDO_TIMEOUT:-60}" \
    -u linuxbrew \
    unf-e2e-source \
    bash -c 'set -euo pipefail
mkdir -p /tmp/build
tar -C /src -cf - --exclude=./target --exclude=./app/target --exclude=./.git . | tar -C /tmp/build -xf -
cd /tmp/build
cargo build --release 2>&1
sudo cp target/release/unf /usr/local/bin/unf
python3 /home/linuxbrew/undo_regression.py "$@"' -- "$@"

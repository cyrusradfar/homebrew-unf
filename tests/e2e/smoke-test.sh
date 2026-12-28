#!/usr/bin/env bash
# UNFUDGED E2E Smoke Test
# Tests the full CLI lifecycle on real Homebrew installation
# Platform-agnostic: runs on Linux (Docker) or macOS (Tart VM)

set -euo pipefail

# ============================================================================
# Helpers
# ============================================================================

pass() { echo "[PASS] $1"; }
fail() { echo "[FAIL] $1"; echo "  $2"; exit 1; }

# Poll `unf status --json` until the current project has at least N snapshots.
wait_for_snapshots() {
  local expected="$1" label="$2" count=0
  for _ in $(seq 1 60); do
    count=$(unf status --json 2>/dev/null | jq -r '.snapshots // 0' 2>/dev/null || true)
    count=${count:-0}
    if [[ "$count" =~ ^[0-9]+$ ]] && [[ "$count" -ge "$expected" ]]; then
      return 0
    fi
    sleep 0.5
  done
  fail "$label" "Timed out waiting for at least $expected snapshots (last: $count)"
}

# Poll `unf log <file> --json` until the newest entry's event matches.
wait_for_latest_event() {
  local file="$1" expected="$2" label="$3" event=""
  for _ in $(seq 1 40); do
    event=$(unf log "$file" --json 2>/dev/null | jq -r '.entries[0].event // empty' 2>/dev/null || true)
    if [[ "$event" == "$expected" ]]; then
      return 0
    fi
    sleep 0.5
  done
  fail "$label" "Timed out waiting for $file latest event '$expected' (last: '$event')"
}

FROM_SOURCE="${FROM_SOURCE:-false}"

cleanup() {
  echo ""
  echo "=== Cleanup ==="
  unf stop 2>/dev/null || true
  if [[ "$FROM_SOURCE" != "true" ]]; then
    brew uninstall "$UNF_FORMULA" 2>/dev/null || true
  fi
  rm -rf "$TEST_ROOT" || true
  rm -rf ~/.unfudged || true
  echo "Cleanup complete"
}

# ============================================================================
# Setup
# ============================================================================

echo "=== UNFUDGED E2E Smoke Test ==="
echo ""

# Detect platform and add Homebrew to PATH
if [[ "$OSTYPE" == "linux-gnu"* ]]; then
  export PATH="/home/linuxbrew/.linuxbrew/bin:$PATH"
  PLATFORM="Linux"
elif [[ "$OSTYPE" == "darwin"* ]]; then
  export PATH="/opt/homebrew/bin:$PATH"
  PLATFORM="macOS"
else
  fail "Setup" "Unsupported platform: $OSTYPE"
fi

echo "Platform: $PLATFORM"
echo "From source: $FROM_SOURCE"

# Set formula name (defaults to unf, but can be unf-staging)
UNF_FORMULA="${UNF_FORMULA:-unf}"

if [[ "$FROM_SOURCE" == "true" ]]; then
  echo "Mode: from-source (skipping Homebrew)"
  # Verify unf is already on PATH (built and installed by the Docker entrypoint)
  if ! command -v unf &> /dev/null; then
    fail "Setup" "unf binary not found on PATH"
  fi
  pass "unf binary found"
else
  echo "Homebrew: $(command -v brew || echo 'NOT FOUND')"

  # Verify brew is available
  if ! command -v brew &> /dev/null; then
    fail "Setup" "Homebrew not found in PATH"
  fi
  pass "Homebrew detected"
  echo "Formula: $UNF_FORMULA"
fi
echo ""

# Create test root
TEST_ROOT=$(mktemp -d)
echo "Test root: $TEST_ROOT"

# Set trap for cleanup
trap cleanup EXIT

cd "$TEST_ROOT" || fail "Setup" "Cannot cd to test root"
pass "Test root created"

echo ""

# ============================================================================
# Test 1: Install
# ============================================================================

echo "=== Test 1: Install ==="
if [[ "$FROM_SOURCE" == "true" ]]; then
  # Binary was already built and installed by the Docker entrypoint
  if ! command -v unf &> /dev/null; then
    fail "Install" "unf binary not found (from-source build failed?)"
  fi
else
  brew install "cyrusradfar/unf/$UNF_FORMULA" || fail "Install" "brew install failed"

  if ! command -v unf &> /dev/null; then
    fail "Install" "unf command not found after install"
  fi
fi

VERSION=$(unf --version) || fail "Install" "unf --version failed"
echo "Installed: $VERSION"
pass "Install"
echo ""

# ============================================================================
# Test 2: Watch project A
# ============================================================================

echo "=== Test 2: Watch project A ==="
mkdir -p "$TEST_ROOT/project-a"
cd "$TEST_ROOT/project-a" || fail "Watch A" "Cannot cd to project-a"

# Pre-existing files present before the first watch: the baseline scan must
# capture them without any edit so later deletes can be restored.
echo "pre-existing content" > pre-existing.txt
printf '#!/bin/sh\necho pre-existing\n' > pre-existing.sh
chmod +x pre-existing.sh
ln -s pre-existing.txt pre-existing-link.md
ln -s missing-target pre-existing-broken.md

unf watch || fail "Watch A" "unf watch failed"
wait_for_snapshots 4 "Watch A"

STATUS=$(unf status) || fail "Watch A" "unf status failed"
if ! echo "$STATUS" | grep -q "Watching"; then
  fail "Watch A" "Status does not show Watching:\n$STATUS"
fi

pass "Watch project A"
echo ""

# ============================================================================
# Test 2b: Baseline scan restores pre-existing files (project A)
# ============================================================================

echo "=== Test 2b: Baseline scan restores pre-existing files (project A) ==="
cd "$TEST_ROOT/project-a" || fail "Baseline A" "Cannot cd to project-a"

PREEXISTING_LOG=$(unf log pre-existing.txt --json) || fail "Baseline A" "unf log failed"
PREEXISTING_HASH=$(echo "$PREEXISTING_LOG" | jq -r '.entries[0].hash')
PREEXISTING_ID=$(echo "$PREEXISTING_LOG" | jq -r '.entries[0].id')
PREEXISTING_BYTES=$(wc -c < pre-existing.txt | tr -d ' ')
LOG_BYTES=$(echo "$PREEXISTING_LOG" | jq -r '.entries[0].bytes')
if [[ "$LOG_BYTES" != "$PREEXISTING_BYTES" ]]; then
  fail "Baseline A" "log bytes should be original size $PREEXISTING_BYTES, got $LOG_BYTES"
fi

BASELINE_AT=$(unf log --json | jq -r '[.entries[].timestamp] | max')
if [[ -z "$BASELINE_AT" || "$BASELINE_AT" == "null" ]]; then
  fail "Baseline A" "could not resolve baseline snapshot timestamp"
fi

# New objects must live under objects/zst; the legacy raw path must be absent.
PREFIX=${PREEXISTING_HASH:0:2}
SUFFIX=${PREEXISTING_HASH:2}
ZST_MATCH=$(find "$HOME/.unfudged" -path "*/objects/zst/$PREFIX/$SUFFIX" -type f 2>/dev/null || true)
LEGACY_MATCH=$(find "$HOME/.unfudged" -path "*/objects/$PREFIX/$SUFFIX" -type f 2>/dev/null || true)
if [[ -z "$ZST_MATCH" ]]; then
  fail "Baseline A" "baseline object not found under objects/zst/$PREFIX/$SUFFIX"
fi
if [[ -n "$LEGACY_MATCH" ]]; then
  fail "Baseline A" "new baseline object unexpectedly written to legacy raw path"
fi

CAT_BASELINE=$(unf cat pre-existing.txt --at "$BASELINE_AT") || fail "Baseline A" "unf cat failed"
if [[ "$CAT_BASELINE" != "pre-existing content" ]]; then
  fail "Baseline A" "cat returned wrong baseline content: $CAT_BASELINE"
fi
DIFF_BASELINE=$(unf diff --snapshot "$PREEXISTING_ID") || fail "Baseline A" "unf diff failed"
if ! echo "$DIFF_BASELINE" | grep -q "pre-existing content"; then
  fail "Baseline A" "diff did not read compressed baseline content:\n$DIFF_BASELINE"
fi

# Delete without edits, then restore to the baseline snapshot time.
rm pre-existing.txt pre-existing.sh pre-existing-link.md pre-existing-broken.md
for f in pre-existing.txt pre-existing.sh pre-existing-link.md pre-existing-broken.md; do
  wait_for_latest_event "$f" "deleted" "Baseline delete $f"
done
echo "keep me" > post-baseline.txt

unf restore --at "$BASELINE_AT" -y || fail "Baseline A" "unf restore failed"

RESTORED_CONTENT=$(cat pre-existing.txt) || fail "Baseline A" "pre-existing.txt was not restored"
if [[ "$RESTORED_CONTENT" != "pre-existing content" ]]; then
  fail "Baseline A" "pre-existing.txt wrong content: $RESTORED_CONTENT"
fi
if [[ ! -x pre-existing.sh ]]; then
  fail "Baseline A" "pre-existing.sh lost its executable mode"
fi
if [[ "$(cat pre-existing.sh)" != *"echo pre-existing"* ]]; then
  fail "Baseline A" "pre-existing.sh wrong content: $(cat pre-existing.sh)"
fi
if [[ ! -L pre-existing-link.md || "$(readlink pre-existing-link.md)" != "pre-existing.txt" ]]; then
  fail "Baseline A" "pre-existing symlink was not restored with its target"
fi
if [[ ! -L pre-existing-broken.md || "$(readlink pre-existing-broken.md)" != "missing-target" ]]; then
  fail "Baseline A" "broken symlink was not restored with its target"
fi
if [[ ! -f post-baseline.txt ]]; then
  fail "Baseline A" "restore removed unrelated post-baseline file"
fi

pass "Baseline scan restores pre-existing files"
echo ""

# ============================================================================
# Test 3: Watch project B
# ============================================================================

echo "=== Test 3: Watch project B ==="
mkdir -p "$TEST_ROOT/project-b"
cd "$TEST_ROOT/project-b" || fail "Watch B" "Cannot cd to project-b"

unf watch || fail "Watch B" "unf watch failed"
sleep 2

STATUS=$(unf status) || fail "Watch B" "unf status failed"
if ! echo "$STATUS" | grep -q "Watching"; then
  fail "Watch B" "Status does not show Watching:\n$STATUS"
fi

pass "Watch project B"
echo ""

# ============================================================================
# Test 4: Write files to project A
# ============================================================================

echo "=== Test 4: Write files to project A ==="
cd "$TEST_ROOT/project-a" || fail "Write A" "Cannot cd to project-a"

echo "version one" > file1.txt
echo "hello world" > file2.txt
mkdir -p src
echo "fn main() {}" > src/main.rs
printf '#!/bin/sh\necho run\n' > run.sh
chmod +x run.sh
ln -s file1.txt link.md

echo "Waiting for debounce + processing..."
sleep 5

pass "Write files to project A"
echo ""

# ============================================================================
# Test 5: Write files to project B
# ============================================================================

echo "=== Test 5: Write files to project B ==="
cd "$TEST_ROOT/project-b" || fail "Write B" "Cannot cd to project-b"

echo '{"key": "value"}' > config.json
echo "some notes" > notes.txt

echo "Waiting for debounce + processing..."
sleep 5

pass "Write files to project B"
echo ""

# ============================================================================
# Test 6: Modify and delete in project A
# ============================================================================

echo "=== Test 6: Modify and delete in project A ==="
cd "$TEST_ROOT/project-a" || fail "Modify A" "Cannot cd to project-a"

echo "version two" > file1.txt
rm file2.txt run.sh link.md

echo "Waiting for debounce + processing..."
sleep 5

pass "Modify and delete in project A"
echo ""

# ============================================================================
# Test 7: Modify in project B
# ============================================================================

echo "=== Test 7: Modify in project B ==="
cd "$TEST_ROOT/project-b" || fail "Modify B" "Cannot cd to project-b"

echo '{"key": "updated"}' > config.json

echo "Waiting for debounce + processing..."
sleep 5

pass "Modify in project B"
echo ""

# ============================================================================
# Test 8: Log (project A)
# ============================================================================

echo "=== Test 8: Log (project A) ==="
cd "$TEST_ROOT/project-a" || fail "Log A" "Cannot cd to project-a"

LOG_OUTPUT=$(unf log file1.txt --json) || fail "Log A" "unf log failed"

# Parse JSON to verify at least 2 entries with id fields
if command -v jq &> /dev/null; then
  ENTRY_COUNT=$(echo "$LOG_OUTPUT" | jq '.entries | length') || fail "Log A" "Failed to parse JSON with jq"
  if [[ "$ENTRY_COUNT" -lt 2 ]]; then
    fail "Log A" "Expected at least 2 entries, got $ENTRY_COUNT"
  fi

  # Verify each entry has an id > 0
  IDS=$(echo "$LOG_OUTPUT" | jq '.entries[].id') || fail "Log A" "Failed to extract IDs"
  for id in $IDS; do
    if [[ "$id" -le 0 ]]; then
      fail "Log A" "Found invalid id: $id"
    fi
  done
else
  # Fallback: grep for "id": pattern
  ID_COUNT=$(echo "$LOG_OUTPUT" | grep -c '"id":' || true)
  if [[ "$ID_COUNT" -lt 2 ]]; then
    fail "Log A" "Expected at least 2 id fields, got $ID_COUNT"
  fi
fi

pass "Log (project A)"
echo ""

# ============================================================================
# Test 9: Log (project B)
# ============================================================================

echo "=== Test 9: Log (project B) ==="
cd "$TEST_ROOT/project-b" || fail "Log B" "Cannot cd to project-b"

LOG_OUTPUT=$(unf log --json) || fail "Log B" "unf log failed"

# Verify non-empty output
if [[ -z "$LOG_OUTPUT" ]]; then
  fail "Log B" "Empty log output"
fi

# Verify has entries
if command -v jq &> /dev/null; then
  ENTRY_COUNT=$(echo "$LOG_OUTPUT" | jq '.entries | length') || fail "Log B" "Failed to parse JSON"
  if [[ "$ENTRY_COUNT" -eq 0 ]]; then
    fail "Log B" "No entries found"
  fi
else
  if ! echo "$LOG_OUTPUT" | grep -q '"id":'; then
    fail "Log B" "No entries found (no id fields)"
  fi
fi

pass "Log (project B)"
echo ""

# ============================================================================
# Test 10: Diff (project A)
# ============================================================================

echo "=== Test 10: Diff (project A) ==="
cd "$TEST_ROOT/project-a" || fail "Diff A" "Cannot cd to project-a"

DIFF_OUTPUT=$(unf diff --at 15s) || fail "Diff A" "unf diff failed"

if ! echo "$DIFF_OUTPUT" | grep -q "file1.txt"; then
  fail "Diff A" "Diff output does not mention file1.txt:\n$DIFF_OUTPUT"
fi

pass "Diff (project A)"
echo ""

# ============================================================================
# Test 11: Cat (project A)
# ============================================================================

echo "=== Test 11: Cat (project A) ==="
cd "$TEST_ROOT/project-a" || fail "Cat A" "Cannot cd to project-a"

CAT_OUTPUT=$(unf cat file1.txt --at 15s) || fail "Cat A" "unf cat failed"

if ! echo "$CAT_OUTPUT" | grep -q "version one"; then
  fail "Cat A" "Expected 'version one', got:\n$CAT_OUTPUT"
fi

pass "Cat (project A)"
echo ""

# ============================================================================
# Test 12: Restore (project A)
# ============================================================================

echo "=== Test 12: Restore (project A) ==="
cd "$TEST_ROOT/project-a" || fail "Restore A" "Cannot cd to project-a"

unf restore --at 15s -y || fail "Restore A" "unf restore failed"

# Verify file1.txt was restored to "version one"
CURRENT_CONTENT=$(cat file1.txt)
if [[ "$CURRENT_CONTENT" != "version one" ]]; then
  fail "Restore A" "Expected 'version one', got: $CURRENT_CONTENT"
fi

# Verify file2.txt was restored
if [[ ! -f file2.txt ]]; then
  fail "Restore A" "file2.txt was not restored"
fi

FILE2_CONTENT=$(cat file2.txt)
if [[ "$FILE2_CONTENT" != "hello world" ]]; then
  fail "Restore A" "file2.txt has wrong content: $FILE2_CONTENT"
fi

# Verify executable mode was restored
if [[ ! -x run.sh ]]; then
  fail "Restore A" "run.sh did not keep its executable bit"
fi

# Verify symlink was restored as a symlink
if [[ ! -L link.md ]]; then
  fail "Restore A" "link.md was not restored as a symlink"
fi
if [[ "$(readlink link.md)" != "file1.txt" ]]; then
  fail "Restore A" "link.md has wrong target: $(readlink link.md)"
fi

pass "Restore (project A)"
echo ""

# ============================================================================
# Test 13: List projects
# ============================================================================

echo "=== Test 13: List projects ==="

LIST_OUTPUT=$(unf list --json) || fail "List" "unf list failed"

# Verify both project paths are in the output
if ! echo "$LIST_OUTPUT" | grep -q "project-a"; then
  fail "List" "project-a not found in list output"
fi

if ! echo "$LIST_OUTPUT" | grep -q "project-b"; then
  fail "List" "project-b not found in list output"
fi

# If jq available, verify JSON structure
if command -v jq &> /dev/null; then
  PROJECT_COUNT=$(echo "$LIST_OUTPUT" | jq '.projects | length') || fail "List" "Failed to parse JSON"
  if [[ "$PROJECT_COUNT" -lt 2 ]]; then
    fail "List" "Expected at least 2 projects, got $PROJECT_COUNT"
  fi
fi

pass "List projects"
echo ""

# ============================================================================
# Test 14: Config (v0.18)
# ============================================================================

echo "=== Test 14: Config ==="

CONFIG_OUTPUT=$(unf config) || fail "Config" "unf config failed"

# Should show storage directory and project count
if ! echo "$CONFIG_OUTPUT" | grep -q "Storage directory"; then
  fail "Config" "Missing 'Storage directory' in output:\n$CONFIG_OUTPUT"
fi

# JSON mode
CONFIG_JSON=$(unf config --json) || fail "Config" "unf config --json failed"
if command -v jq &> /dev/null; then
  IS_DEFAULT=$(echo "$CONFIG_JSON" | jq '.is_default') || fail "Config" "Failed to parse config JSON"
  if [[ "$IS_DEFAULT" != "true" ]]; then
    fail "Config" "Expected is_default=true, got $IS_DEFAULT"
  fi
  PROJECT_COUNT=$(echo "$CONFIG_JSON" | jq '.project_count') || fail "Config" "Failed to parse project_count"
  if [[ "$PROJECT_COUNT" -lt 1 ]]; then
    fail "Config" "Expected at least 1 project, got $PROJECT_COUNT"
  fi
else
  if ! echo "$CONFIG_JSON" | grep -q '"is_default":true'; then
    fail "Config" "Expected is_default:true in JSON"
  fi
fi

pass "Config"
echo ""

# ============================================================================
# Test 15: Unwatch / Re-watch (v0.18)
# ============================================================================

echo "=== Test 15: Unwatch / Re-watch ==="
cd "$TEST_ROOT/project-a" || fail "Unwatch" "Cannot cd to project-a"

unf unwatch || fail "Unwatch" "unf unwatch failed"
sleep 1

STATUS=$(unf status) || true
if ! echo "$STATUS" | grep -qi "not being watched\|not currently active"; then
  fail "Unwatch" "Status should show not watched after unwatch:\n$STATUS"
fi

unf watch || fail "Re-watch" "unf watch (re-watch) failed"
sleep 2

STATUS=$(unf status) || fail "Re-watch" "unf status failed after re-watch"
if ! echo "$STATUS" | grep -q "Watching"; then
  fail "Re-watch" "Status should show Watching after re-watch:\n$STATUS"
fi

pass "Unwatch / Re-watch"
echo ""

# ============================================================================
# Test 16: Restart daemon (v0.18)
# ============================================================================

echo "=== Test 16: Restart daemon ==="

# Capture daemon PID before restart
PID_BEFORE=""
if [[ -f ~/.unfudged/daemon.pid ]]; then
  PID_BEFORE=$(cat ~/.unfudged/daemon.pid 2>/dev/null || true)
fi

unf restart || fail "Restart" "unf restart failed"
sleep 2

STATUS=$(unf status) || fail "Restart" "unf status failed after restart"
if ! echo "$STATUS" | grep -q "Watching"; then
  fail "Restart" "Status should show Watching after restart:\n$STATUS"
fi

# Verify daemon PID changed (proves a real restart happened)
PID_AFTER=""
if [[ -f ~/.unfudged/daemon.pid ]]; then
  PID_AFTER=$(cat ~/.unfudged/daemon.pid 2>/dev/null || true)
fi

if [[ -n "$PID_BEFORE" && -n "$PID_AFTER" && "$PID_BEFORE" == "$PID_AFTER" ]]; then
  fail "Restart" "Daemon PID did not change: before=$PID_BEFORE after=$PID_AFTER"
fi
echo "Daemon PID: $PID_BEFORE -> $PID_AFTER"

# Verify daemon process is actually running
if ! pgrep -f "unf __daemon" > /dev/null; then
  fail "Restart" "No daemon process found after restart"
fi

pass "Restart daemon"
echo ""

# ============================================================================
# Test 17: Move storage (v0.18)
# ============================================================================

echo "=== Test 17: Move storage ==="

MOVE_DEST=$(mktemp -d)/unf-moved
unf config --move-storage "$MOVE_DEST" || fail "Move storage" "unf config --move-storage failed"

# Verify config now points to new location
CONFIG_JSON=$(unf config --json) || fail "Move storage" "unf config --json failed after move"
if command -v jq &> /dev/null; then
  STORAGE_DIR=$(echo "$CONFIG_JSON" | jq -r '.storage_dir') || fail "Move storage" "Failed to parse storage_dir"
  if [[ "$STORAGE_DIR" != "$MOVE_DEST" ]]; then
    fail "Move storage" "Expected storage_dir=$MOVE_DEST, got $STORAGE_DIR"
  fi
  IS_DEFAULT=$(echo "$CONFIG_JSON" | jq '.is_default') || fail "Move storage" "Failed to parse is_default"
  if [[ "$IS_DEFAULT" != "false" ]]; then
    fail "Move storage" "Expected is_default=false after move"
  fi
else
  if ! echo "$CONFIG_JSON" | grep -q "\"is_default\":false"; then
    fail "Move storage" "Expected is_default:false after move"
  fi
fi

# Verify data is still accessible (log should still work)
cd "$TEST_ROOT/project-a" || fail "Move storage" "Cannot cd to project-a"
LOG_AFTER_MOVE=$(unf log --json) || fail "Move storage" "unf log failed after move"
if command -v jq &> /dev/null; then
  ENTRY_COUNT=$(echo "$LOG_AFTER_MOVE" | jq '.entries | length') || fail "Move storage" "Failed to parse log JSON"
  if [[ "$ENTRY_COUNT" -lt 1 ]]; then
    fail "Move storage" "Expected entries after move, got $ENTRY_COUNT"
  fi
fi

# Move back to default for clean uninstall
unf config --move-storage ~/.unfudged || fail "Move storage" "Move back to default failed"

pass "Move storage"
echo ""

# ============================================================================
# Test 18: Sentinel zombie detection
# ============================================================================

echo "=== Test 18: Sentinel zombie detection ==="

# Ensure sentinel and daemon are running
# (migration test may have stopped/restarted them)
cd "$TEST_ROOT/project-a" || fail "Zombie" "Cannot cd to project-a"
if ! pgrep -f "unf __sentinel" > /dev/null 2>&1; then
  echo "Sentinel not running, starting via watch..."
  unf watch 2>/dev/null || true
  sleep 3
fi

# Record current daemon PID
DAEMON_PID=$(cat ~/.unfudged/daemon.pid 2>/dev/null)
if [[ -z "$DAEMON_PID" ]]; then
  fail "Zombie" "No daemon PID file found"
fi

# Verify daemon is alive
if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
  fail "Zombie" "Daemon PID $DAEMON_PID is not alive"
fi

# Verify sentinel is alive
SENTINEL_PID=$(cat ~/.unfudged/sentinel.pid 2>/dev/null)
echo "Daemon PID: $DAEMON_PID, Sentinel PID: $SENTINEL_PID"
if [[ -z "$SENTINEL_PID" ]] || ! kill -0 "$SENTINEL_PID" 2>/dev/null; then
  fail "Zombie" "Sentinel not running (PID: $SENTINEL_PID)"
fi

# Kill daemon with SIGKILL to simulate crash (creates zombie)
kill -9 "$DAEMON_PID"
sleep 1

# Wait for sentinel to detect crash and respawn (sentinel ticks every 15s)
RESPAWNED=false
for i in $(seq 1 25); do
  sleep 1
  NEW_PID=$(cat ~/.unfudged/daemon.pid 2>/dev/null)
  if [[ "$NEW_PID" != "$DAEMON_PID" && -n "$NEW_PID" ]]; then
    if kill -0 "$NEW_PID" 2>/dev/null; then
      echo "Sentinel respawned daemon: $DAEMON_PID -> $NEW_PID (after ${i}s)"
      RESPAWNED=true
      break
    fi
  fi
done

if [[ "$RESPAWNED" != "true" ]]; then
  # Debug: show what's running
  echo "Debug: sentinel alive=$(kill -0 $SENTINEL_PID 2>/dev/null && echo yes || echo no)"
  echo "Debug: daemon.pid=$(cat ~/.unfudged/daemon.pid 2>/dev/null)"
  echo "Debug: processes=$(ps aux | grep 'unf __' | grep -v grep || echo none)"
  echo "Debug: audit=$(tail -5 ~/.unfudged/audit.log 2>/dev/null)"
  fail "Zombie" "Sentinel did not respawn daemon within 25s"
fi

# Verify new daemon is recording (give it time to set up watchers)
cd "$TEST_ROOT/project-a" || fail "Zombie" "Cannot cd to project-a"
sleep 5
echo "after zombie respawn" > zombie-test.txt
sleep 8
LOG_OUTPUT=$(unf log zombie-test.txt --json 2>&1) || fail "Zombie" "unf log failed after respawn: $LOG_OUTPUT"
if command -v jq &> /dev/null; then
  ENTRY_COUNT=$(echo "$LOG_OUTPUT" | jq '.entries | length') || fail "Zombie" "Failed to parse JSON"
  if [[ "$ENTRY_COUNT" -lt 1 ]]; then
    fail "Zombie" "No entries after zombie respawn"
  fi
fi

# Verify audit log recorded the crash
if ! grep -q "DAEMON_CRASH" ~/.unfudged/audit.log 2>/dev/null; then
  fail "Zombie" "No DAEMON_CRASH event in audit log"
fi

pass "Sentinel zombie detection"
echo ""

# ============================================================================
# Test 19: Sentinel single-instance (flock)
# ============================================================================

echo "=== Test 19: Sentinel single-instance (flock) ==="

# Count sentinel processes — should be exactly 1
# macOS pgrep has no -c flag: `pgrep -fc` exits 2 with a usage error, the
# stderr is swallowed, and the `|| echo 0` made this report 0 sentinels on
# every macOS run regardless of reality. Count lines instead — portable.
SENTINEL_COUNT=$(pgrep -f "unf __sentinel" 2>/dev/null | wc -l | tr -d " ")
SENTINEL_COUNT=${SENTINEL_COUNT:-0}
if [[ "$SENTINEL_COUNT" -ne 1 ]]; then
  fail "Flock" "Expected 1 sentinel, found $SENTINEL_COUNT"
fi

pass "Sentinel single-instance (flock)"
echo ""

# ============================================================================
# Test 20: Stop does not cause infinite restart
# ============================================================================

echo "=== Test 20: Stop does not cause infinite restart ==="

unf stop || fail "Stop loop" "unf stop failed"
sleep 2

# Verify daemon is dead
if pgrep -f "unf __daemon" > /dev/null 2>&1; then
  fail "Stop loop" "Daemon still running after stop"
fi

# Make a file edit while stopped
echo "edit while stopped" > "$TEST_ROOT/project-a/stopped-edit.txt"

# Wait 20s — sentinel should NOT restart the daemon
sleep 20

if pgrep -f "unf __daemon" > /dev/null 2>&1; then
  fail "Stop loop" "Daemon restarted after intentional stop + file edit"
fi

# Restart for remaining tests
unf watch 2>/dev/null || true
sleep 3

pass "Stop does not cause infinite restart"
echo ""

# ============================================================================
# Test 21: Auto-restart status matches the service manager
# ============================================================================

echo "=== Test 21: Auto-restart status accuracy ==="

# project-a is watched at this point, so `unf watch` has written the
# auto-start entry. The claim under test: `unf status` must not report
# auto-restart as on when the OS service manager disagrees.
#
# Before v0.21.1 the Linux check was a bare .exists() on the unit file, so a
# `systemctl --user enable` that failed — no user D-Bus session, which is the
# normal state inside a container — still left the file behind and `unf status`
# reported "enabled" with nothing enabled.
AUTO_RESTART=$(unf status --json | jq -r '.auto_restart')

if [[ "$PLATFORM" == "Linux" ]]; then
  UNIT_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/unfudged-sentinel.service"

  if [[ ! -f "$UNIT_FILE" ]]; then
    fail "Auto-restart status accuracy" "unf watch did not write $UNIT_FILE"
  fi

  # Exit status, not stdout. Nonzero covers disabled/static/masked and the
  # no-user-D-Bus-session case.
  if systemctl --user is-enabled unfudged-sentinel.service > /dev/null 2>&1; then
    EXPECTED="true"
  else
    EXPECTED="false"
  fi

  echo "  unit file: present"
  echo "  systemctl --user is-enabled: $EXPECTED"
  echo "  unf status auto_restart:     $AUTO_RESTART"

  if [[ "$AUTO_RESTART" != "$EXPECTED" ]]; then
    fail "Auto-restart status accuracy" \
      "unit file exists and systemctl reports enabled=$EXPECTED, but unf status reports auto_restart=$AUTO_RESTART"
  fi
else
  PLIST="$HOME/Library/LaunchAgents/com.unfudged.sentinel.plist"

  if [[ -f "$PLIST" ]]; then EXPECTED="true"; else EXPECTED="false"; fi

  echo "  plist present:           $EXPECTED"
  echo "  unf status auto_restart: $AUTO_RESTART"

  if [[ "$AUTO_RESTART" != "$EXPECTED" ]]; then
    fail "Auto-restart status accuracy" \
      "plist present=$EXPECTED but unf status reports auto_restart=$AUTO_RESTART"
  fi
fi

pass "Auto-restart status accuracy"
echo ""

# ============================================================================
# Test 22: Stop daemon
# ============================================================================

echo "=== Test 22: Stop daemon ==="

unf stop || fail "Stop" "unf stop failed"
sleep 1

# Verify no daemon process running
if pgrep -f "unf __daemon" > /dev/null; then
  fail "Stop" "Daemon still running after stop"
fi

pass "Stop daemon"
echo ""

# ============================================================================
# Test 23: Uninstall
# ============================================================================

echo "=== Test 23: Uninstall ==="

if [[ "$FROM_SOURCE" == "true" ]]; then
  rm -f /usr/local/bin/unf 2>/dev/null || sudo rm -f /usr/local/bin/unf || fail "Uninstall" "Failed to remove binary"
else
  brew uninstall "$UNF_FORMULA" || fail "Uninstall" "brew uninstall failed"
fi

# Clear shell's command cache and verify binary is gone
hash -r 2>/dev/null || true
if command -v unf &> /dev/null; then
  fail "Uninstall" "unf command still available after uninstall"
fi

pass "Uninstall"
echo ""

# ============================================================================
# Summary
# ============================================================================

echo "==================================="
echo "ALL TESTS PASSED"
echo "==================================="

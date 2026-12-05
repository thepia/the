#!/usr/bin/env bash
# SPIKE (WORK-0070 / SPEC-0009 CAP3/VERB6): prove, in reality, that a daemon connecting to thepiad can
# expose a `the <command>` and implement it with an actor. Three real processes on an ISOLATED socket:
#
#   the chat "ping"  ──►  thepiad (hub)  ──►  the-chatd (provider) ──► ChatActor ──► "pong"
#
# It builds the dev-only artifacts (all behind cargo features; nothing release ships), starts the hub
# and the demo provider, runs `the chat` a few times (human + JSON), then stops both gracefully
# (SIGTERM, never a hard kill). Run via `just spike-demo`.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/sccache-env.sh

# An isolated socket so the demo never collides with a real resident daemon.
RUNDIR="$(mktemp -d "${TMPDIR:-/tmp}/the-chat-spike.XXXXXX")"
export THEPIA_DAEMON_SOCKET="$RUNDIR/thepiad.sock"
BIN="target/debug"
CHATD_PID=""
THEPIAD_PID=""

cleanup() {
  # Graceful stop (daemon-lifecycle rule: SIGTERM, never -9). Both daemons drain on SIGTERM.
  [ -n "$CHATD_PID" ] && kill -TERM "$CHATD_PID" 2>/dev/null || true
  [ -n "$THEPIAD_PID" ] && kill -TERM "$THEPIAD_PID" 2>/dev/null || true
  wait 2>/dev/null || true
  rm -rf "$RUNDIR"
}
trap cleanup EXIT

echo ">> building the spike artifacts (dev-only features)"
cargo build --quiet -p thepiad --features spike --bin thepiad
cargo build --quiet -p the-chat --features daemon --bin the-chatd
# Build ALL bins of the `thepia` package with the feature: `the` re-execs into its sibling `thepia`
# binary (ensure_process_name), so a stale non-spike `thepia` beside it would shadow the `chat` command.
cargo build --quiet -p thepia --features spike

wait_for_socket() {
  for _ in $(seq 1 100); do
    [ -S "$THEPIA_DAEMON_SOCKET" ] && return 0
    sleep 0.05
  done
  echo "!! thepiad did not start listening" >&2
  exit 1
}

# `the chat` reporting no-provider until the-chatd finishes registering; retry briefly.
wait_for_provider() {
  for _ in $(seq 1 100); do
    if "$BIN/the" chat ping 2>/dev/null | grep -q .; then return 0; fi
    sleep 0.05
  done
  echo "!! chat provider never registered" >&2
  exit 1
}

echo ">> starting thepiad (hub) on $THEPIA_DAEMON_SOCKET"
"$BIN/thepiad" --socket "$THEPIA_DAEMON_SOCKET" &
THEPIAD_PID=$!
wait_for_socket

echo ">> before the provider connects: a bare \`the chat\` is honest about why it can't answer"
"$BIN/the" chat "hello" || true
echo

echo ">> starting the-chatd (provider); it registers the \`chat\` command with thepiad"
"$BIN/the-chatd" --socket "$THEPIA_DAEMON_SOCKET" &
CHATD_PID=$!
wait_for_provider

echo
echo ">> now the hub routes \`the chat\` to the provider's actor:"
for msg in "ping" "hello" "how are you"; do
  printf '   $ the chat %q\n   ' "$msg"
  "$BIN/the" chat "$msg"
done

echo
echo ">> machine form (stdout is just the result):"
printf '   $ the chat --format json ping\n   '
"$BIN/the" chat --format json ping

echo
echo ">> done; stopping both daemons gracefully"

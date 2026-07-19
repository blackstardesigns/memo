#!/bin/sh
# Hermetic test of install.sh's LLM-backend / model-download flow.
#
# Guarantees it never performs a real download or install:
#   * install.sh is *sourced* in library mode (MEMO_INSTALL_LIB=1), which loads
#     its functions but runs none of the installer driver.
#   * Every external tool the flow touches (ollama, python3, curl, pip, brew,
#     sudo, apt-get, cargo, ldconfig) is replaced by a local mock that only logs
#     its arguments — the mocks have no network access and download nothing.
#   * All writes are confined to a throwaway sandbox that is deleted on exit.
#   * Any background job the installer launches is tracked and killed during
#     cleanup, so nothing outlives the test.
#
# Run:  sh tests/install_flow_test.sh
set -u

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
INSTALL_SH="$SCRIPT_DIR/../install.sh"
[ -f "$INSTALL_SH" ] || { echo "cannot find install.sh at $INSTALL_SH" >&2; exit 1; }

SANDBOX="$(mktemp -d "${TMPDIR:-/tmp}/memo-install-test.XXXXXX")"
BG_PIDS=""
REAL_PATH="$PATH"

# ── cleanup: kill background jobs, remove the sandbox ─────────────────────────
cleanup() {
  for _p in $BG_PIDS; do kill "$_p" 2>/dev/null || true; done
  # Belt-and-suspenders: reap any mock still running out of the sandbox.
  [ -n "$SANDBOX" ] && pkill -f "$SANDBOX" 2>/dev/null || true
  [ -n "$SANDBOX" ] && rm -rf "$SANDBOX"
}
trap 'cleanup' EXIT INT TERM

track_bg() { [ -n "${1:-}" ] && BG_PIDS="$BG_PIDS $1"; }

# ── tiny assert framework ────────────────────────────────────────────────────
PASS=0; FAIL=0
_ok()  { PASS=$((PASS + 1)); printf '  \033[32mok  \033[0m %s\n' "$1"; }
_bad() { FAIL=$((FAIL + 1)); printf '  \033[31mFAIL\033[0m %s\n' "$1"; }
assert_eq()   { if [ "$2" = "$3" ]; then _ok "$1"; else _bad "$1 (want '$3', got '$2')"; fi; }
assert_ne()   { if [ "$2" != "$3" ]; then _ok "$1"; else _bad "$1 (both '$2')"; fi; }
assert_file() { if [ -f "$2" ]; then _ok "$1"; else _bad "$1 (missing $2)"; fi; }
assert_grep() { if grep -q "$2" "$3" 2>/dev/null; then _ok "$1"; else _bad "$1 (no /$2/ in $3)"; fi; }
assert_nogrep() { if grep -q "$2" "$3" 2>/dev/null; then _bad "$1 (found /$2/ in $3)"; else _ok "$1"; fi; }

# ── build the mock bin dir ───────────────────────────────────────────────────
MOCKBIN="$SANDBOX/bin"
mkdir -p "$MOCKBIN"

# ollama: logs calls; `pull` writes a marker then sleeps (so we can observe it
# running and then kill it); never touches the network.
cat > "$MOCKBIN/ollama" <<EOF
#!/bin/sh
echo "ollama \$*" >> "\$MOCK_CALLS"
case "\$1" in
  pull)  echo "pull:\$2" >> "\$MOCK_CALLS"; sleep "\${MOCK_PULL_SLEEP:-3}"; exit 0 ;;
  serve) echo "serve" >> "\$MOCK_CALLS"; sleep "\${MOCK_SERVE_SLEEP:-30}" ;;
  *)     exit 0 ;;
esac
EOF

# python3: answers the two -c probes the installer makes without running real
# Python (so huggingface_hub can never actually download anything).
cat > "$MOCKBIN/python3" <<EOF
#!/bin/sh
echo "python3 \$*" >> "\$MOCK_CALLS"
case "\$*" in
  *"import mlx_lm"*)      exit "\${MOCK_MLX_IMPORT_RC:-0}" ;;
  *"snapshot_download"*)  echo "snapshot:\$3" >> "\$MOCK_CALLS"; sleep "\${MOCK_PULL_SLEEP:-3}"; exit 0 ;;
  *)                      exit 0 ;;
esac
EOF

# curl: pretend the ollama server is already up (exit 0 for the version probe)
# so the pull path never starts a real `ollama serve`. Downloads nothing.
cat > "$MOCKBIN/curl" <<EOF
#!/bin/sh
echo "curl \$*" >> "\$MOCK_CALLS"
exit 0
EOF

# Harmless loggers for anything else the flow might reach.
for _t in pip pip3 uv brew sudo apt-get ldconfig cargo pkg-config; do
  cat > "$MOCKBIN/$_t" <<EOF
#!/bin/sh
echo "$_t \$*" >> "\$MOCK_CALLS"
exit 0
EOF
done
chmod +x "$MOCKBIN"/*

# ── per-case harness ─────────────────────────────────────────────────────────
# load_case NAME: fresh HOME/config, fresh call log, mocks on PATH, install.sh
# sourced in library mode, then noisy/interactive helpers overridden so we can
# drive specific branches deterministically.
CASE_HOME=""
load_case() {
  CASE_HOME="$SANDBOX/case_$1"
  mkdir -p "$CASE_HOME/.config"
  MOCK_CALLS="$CASE_HOME/calls.log"; : > "$MOCK_CALLS"
  export HOME="$CASE_HOME" XDG_CONFIG_HOME="$CASE_HOME/.config"
  export PATH="$MOCKBIN:$REAL_PATH"
  export MEMO_INSTALL_LIB=1 MOCK_CALLS MOCK_PULL_SLEEP=3

  # shellcheck disable=SC1090
  . "$INSTALL_SH"
  set +eu   # sourcing enables set -eu; relax so asserts can't abort the run

  # Neutralize output + exit-on-die for tests.
  ok()   { :; }
  info() { :; }
  warn() { :; }
  die()  { echo "die: $*" >> "$MOCK_CALLS"; return 1; }
  spin() { shift; "$@"; }   # run the command directly, no spinner
}

# ── tests ────────────────────────────────────────────────────────────────────
printf '\nInstall-flow tests (hermetic, no downloads)\n\n'

# 1. Library mode loads definitions but runs no driver code.
printf 'definitions / library mode\n'
load_case defs
assert_eq   "constants: mlx default model"    "$MLX_DEFAULT_MODEL"    "mlx-community/Qwen2.5-0.5B-Instruct-4bit"
assert_eq   "constants: ollama default model" "$OLLAMA_DEFAULT_MODEL" "qwen2.5:0.5b"
assert_eq   "download state starts clean"     "$_MODEL_DL_STARTED"    "0"
assert_ne   "functions defined (setup_ollama)" "$(command -v setup_ollama || echo '')" ""
assert_ne   "functions defined (bg helper)"    "$(command -v _download_ollama_model_bg || echo '')" ""
# calls.log must be empty — sourcing in library mode must run no driver code and
# invoke no external tool.
assert_eq   "sourcing invoked no external tools" "$(wc -c < "$MOCK_CALLS" | tr -d ' ')" "0"

# 2. ask() defaults correctly when non-interactive (fd1 not a tty).
printf '\nask() default handling\n'
load_case ask
ask "proceed?" N >/dev/null 2>&1; assert_eq "ask default N -> no"  "$?" "1"
ask "proceed?" Y >/dev/null 2>&1; assert_eq "ask default Y -> yes" "$?" "0"

# 3. Ollama: user declines the download -> nothing starts.
printf '\nollama: decline download\n'
load_case ollama_no
is_interactive() { return 0; }   # pretend a tty
ask() { return 1; }              # user answers "no"
setup_ollama
assert_eq      "download not started"        "$_MODEL_DL_STARTED" "0"
assert_nogrep  "ollama pull never called"    "pull:"              "$MOCK_CALLS"
assert_file    "ollama config written"       "$XDG_CONFIG_HOME/memo/config.toml"
assert_grep    "config selects ollama"       "provider = \"ollama\"" "$XDG_CONFIG_HOME/memo/config.toml"

# 4. Ollama: non-interactive run never prompts or downloads.
printf '\nollama: non-interactive\n'
load_case ollama_ci
is_interactive() { return 1; }   # no tty (CI / piped)
ask() { echo "ask-should-not-run" >> "$MOCK_CALLS"; return 0; }
setup_ollama
assert_eq      "download not started (CI)"   "$_MODEL_DL_STARTED" "0"
assert_nogrep  "ask() never invoked (CI)"    "ask-should-not-run" "$MOCK_CALLS"
assert_nogrep  "no pull in CI"               "pull:"              "$MOCK_CALLS"

# 5. Ollama: user accepts -> background pull starts, is confined + killed.
printf '\nollama: accept download (background, mocked)\n'
load_case ollama_yes
is_interactive() { return 0; }
ask() { return 0; }              # user answers "yes"
setup_ollama
track_bg "$_MODEL_DL_PID"
assert_eq   "download marked started"        "$_MODEL_DL_STARTED" "1"
assert_ne   "download pid captured"          "$_MODEL_DL_PID"     ""
# log path must live inside the sandbox — never the real ~/.config
case "$_MODEL_DL_LOG" in
  "$SANDBOX"/*) _ok "download target confined to sandbox" ;;
  *)            _bad "download target escaped sandbox: $_MODEL_DL_LOG" ;;
esac
# wait briefly for the mock pull to register, then confirm + stop it.
_i=0; while [ "$_i" -lt 30 ]; do grep -q '^pull:' "$MOCK_CALLS" 2>/dev/null && break; sleep 0.1; _i=$((_i + 1)); done
assert_grep "background job invoked 'ollama pull'" "pull:qwen2.5:0.5b" "$MOCK_CALLS"
if kill -0 "$_MODEL_DL_PID" 2>/dev/null; then _ok "job was running; stopping it now"; else _ok "job already finished"; fi
kill "$_MODEL_DL_PID" 2>/dev/null || true
pkill -f "$SANDBOX" 2>/dev/null || true

# 6. MLX gated to macOS: on Linux it must not download.
printf '\nmlx: platform gating\n'
load_case mlx_linux
OS="Linux"
is_interactive() { return 0; }
ask() { return 0; }
setup_mlx
assert_eq "mlx download not started on Linux" "$_MODEL_DL_STARTED" "0"

# 7. MLX on macOS: accept -> background snapshot download starts, confined + killed.
printf '\nmlx: accept download on macOS (background, mocked)\n'
load_case mlx_yes
OS="Darwin"
is_interactive() { return 0; }
ask() { return 0; }
setup_mlx
track_bg "$_MODEL_DL_PID"
assert_eq "mlx download marked started" "$_MODEL_DL_STARTED" "1"
case "$_MODEL_DL_LOG" in
  "$SANDBOX"/*) _ok "mlx download confined to sandbox" ;;
  *)            _bad "mlx download escaped sandbox: $_MODEL_DL_LOG" ;;
esac
_i=0; while [ "$_i" -lt 30 ]; do grep -q '^snapshot:' "$MOCK_CALLS" 2>/dev/null && break; sleep 0.1; _i=$((_i + 1)); done
assert_grep "background job invoked snapshot_download" "snapshot:" "$MOCK_CALLS"
kill "$_MODEL_DL_PID" 2>/dev/null || true
pkill -f "$SANDBOX" 2>/dev/null || true

# ── summary ──────────────────────────────────────────────────────────────────
printf '\n────────────────────────────\n'
printf 'passed: %s   failed: %s\n\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]

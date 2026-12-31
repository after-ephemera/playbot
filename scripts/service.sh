#!/usr/bin/env bash
# Manage the playbot background daemon as a macOS launchd user agent.
#
#   scripts/service.sh install [--port N]   install (or reinstall) and start
#   scripts/service.sh uninstall            stop and remove
#   scripts/service.sh deploy               build + install this checkout, restart, verify live
#   scripts/service.sh verify               check the live service serves this checkout's UI
#   scripts/service.sh restart              restart without rebuilding
#   scripts/service.sh status               show launchd state
#   scripts/service.sh logs                 tail the log
#
# Overrides (env): PB_BIN (binary, default: `pb` on PATH or ~/.cargo/bin/pb),
# PB_CONFIG (default ~/.pb/config.toml), PB_LABEL (default com.playbot.daemon),
# PB_LOG (default ~/.pb/logs/daemon.log).
set -euo pipefail

repo_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
template="$repo_dir/contrib/launchd/com.playbot.daemon.plist"
label="${PB_LABEL:-com.playbot.daemon}"
plist="$HOME/Library/LaunchAgents/$label.plist"
config="${PB_CONFIG:-$HOME/.pb/config.toml}"
log="${PB_LOG:-$HOME/.pb/logs/daemon.log}"
domain="gui/$(id -u)"
port=7878

die() { echo "error: $*" >&2; exit 1; }

resolve_bin() {
  local bin="${PB_BIN:-}"
  [[ -z "$bin" ]] && bin="$(command -v pb || true)"
  [[ -z "$bin" && -x "$HOME/.cargo/bin/pb" ]] && bin="$HOME/.cargo/bin/pb"
  [[ -x "$bin" ]] || die "pb binary not found; run 'cargo install --path .' or set PB_BIN"
  # launchd needs an absolute path.
  echo "$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")"
}

is_loaded() { launchctl print "$domain/$label" >/dev/null 2>&1; }

stop() {
  if is_loaded; then
    launchctl bootout "$domain/$label" 2>/dev/null || true
    # bootout returns before the process is gone; wait so the port frees up.
    for _ in $(seq 1 50); do is_loaded || break; sleep 0.1; done
  fi
}

install() {
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --port) port="$2"; shift 2 ;;
      *) die "unknown option: $1" ;;
    esac
  done
  [[ "$port" =~ ^[0-9]+$ ]] || die "invalid port: $port"
  [[ -f "$config" ]] || die "config not found at $config (copy config.toml.example there)"

  local bin; bin="$(resolve_bin)"
  mkdir -p "$(dirname "$plist")" "$(dirname "$log")"

  stop
  sed -e "s|__LABEL__|$label|g" \
      -e "s|__PB_BIN__|$bin|g" \
      -e "s|__PORT__|$port|g" \
      -e "s|__CONFIG__|$config|g" \
      -e "s|__LOG__|$log|g" \
      "$template" > "$plist"
  plutil -lint "$plist" >/dev/null || die "generated plist is invalid: $plist"

  launchctl bootstrap "$domain" "$plist"
  echo "✅ Installed $label"
  echo "   binary: $bin"
  echo "   web UI: http://127.0.0.1:$port"
  echo "   log:    $log"
  echo
  echo "If macOS asks whether pb may control Spotify, click OK. Without it, the daemon can't see what's playing."
}

uninstall() {
  stop
  rm -f "$plist"
  echo "🗑  Uninstalled $label"
}

restart() {
  is_loaded || die "$label is not installed; run: $0 install"
  launchctl kickstart -k "$domain/$label"
  echo "🔄 Restarted ${label}"
}

status() {
  if is_loaded; then
    launchctl print "$domain/$label" | grep -E '^\s*(state|pid|last exit code|program) =' || true
  else
    echo "$label is not loaded"
  fi
}

# Values from the installed plist, so deploy/verify match what launchd runs.
plist_arg_after() { # print the ProgramArguments entry following "$1"
  /usr/bin/plutil -extract ProgramArguments json -o - "$plist" 2>/dev/null \
    | /usr/bin/python3 -c 'import json,sys; a=json.load(sys.stdin); k=sys.argv[1]; print(a[a.index(k)+1] if k in a else "")' "$1"
}
plist_bin() { /usr/bin/plutil -extract ProgramArguments.0 raw -o - "$plist" 2>/dev/null; }

verify() {
  is_loaded || die "$label is not running; run: $0 install"
  local live_port; live_port="$(plist_arg_after --port)"; live_port="${live_port:-$port}"
  local url="http://127.0.0.1:$live_port"
  # Wait for the server to come up (after a restart it takes a moment).
  for _ in $(seq 1 50); do curl -fsS -o /dev/null "$url/" 2>/dev/null && break; sleep 0.2; done
  local tmp; tmp="$(mktemp)"; trap 'rm -f "$tmp"' RETURN
  curl -fsS "$url/" -o "$tmp" || die "web UI not responding at $url"
  if ! cmp -s "$tmp" "$repo_dir/web/index.html"; then
    die "live UI at $url does NOT match web/index.html in this checkout; run: $0 deploy"
  fi
  curl -fsS "$url/api/now" | grep -q '"state"' || die "API not responding at $url/api/now"
  local bin; bin="$(plist_bin)"
  if [[ -x "$bin" && "$repo_dir/target/release/pb" -nt "$bin" ]]; then
    echo "note: target/release/pb is newer than the installed $bin; run: $0 deploy" >&2
  fi
  echo "✅ Live service matches this checkout ($url, pid $(launchctl print "$domain/$label" | awk '/^\tpid =/ {print $3}'))"
}

deploy() {
  is_loaded || die "$label is not installed; run: $0 install"
  local bin; bin="$(plist_bin)"
  [[ "$bin" == "$HOME/.cargo/bin/pb" ]] \
    || die "service runs $bin, not ~/.cargo/bin/pb; deploy only manages the cargo-installed binary (reinstall with: $0 install)"
  local rev; rev="$(git -C "$repo_dir" rev-parse --short HEAD 2>/dev/null || echo unknown)"
  [[ -n "$(git -C "$repo_dir" status --porcelain 2>/dev/null)" ]] && rev="$rev+uncommitted"
  echo "🔨 Building and installing ${rev}…"
  cargo install --path "$repo_dir" --locked --quiet
  launchctl kickstart -k "$domain/$label"
  echo "🔄 Restarted ${label}"
  verify
}

case "${1:-}" in
  install) shift; install "$@" ;;
  uninstall) uninstall ;;
  deploy) deploy ;;
  verify) verify ;;
  restart) restart ;;
  status) status ;;
  logs) touch "$log"; tail -n 50 -f "$log" ;;
  *) sed -n '2,14p' "$0" | sed 's/^# \{0,1\}//'; exit 1 ;;
esac

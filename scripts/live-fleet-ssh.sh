#!/usr/bin/env bash
# Runs the ignored live fleet test against an unprivileged sshd on localhost.
#
# Everything lives in a temporary directory that is removed on exit: host
# and client keys, an sshd configuration on a high port, an authorized_keys
# line whose forced command is this checkout's `errand node stdio`, and the
# node configuration that relay reads. The node daemon itself runs inside
# the test.
set -euo pipefail

port="${ERRAND_LIVE_SSH_PORT:-2299}"
root="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
chmod 700 "$work"
sshd_pid=""
cleanup() {
    if [ -n "$sshd_pid" ]; then
        kill "$sshd_pid" 2>/dev/null || true
    fi
    rm -rf "$work"
}
trap cleanup EXIT

cargo build --quiet --manifest-path "$root/Cargo.toml"
binary="$root/target/debug/errand"

mkdir -m 700 "$work/head-state" "$work/node-state" "$work/projects"
ssh-keygen -q -t ed25519 -N '' -f "$work/host_ed25519"
ssh-keygen -q -t ed25519 -N '' -f "$work/head-state/id_ed25519"

cat >"$work/node.json" <<EOF
{
  "role": "node",
  "agent": {
    "provider": "acme",
    "model": "muse-lite",
    "providers": {
      "acme": {
        "baseUrl": "https://api.acme.example/v1",
        "credential": "unused-by-the-relay",
        "models": [{ "id": "muse-lite" }]
      }
    }
  },
  "projectRoot": "$work/projects",
  "stateDir": "$work/node-state"
}
EOF
chmod 600 "$work/node.json"

printf 'restrict,command="ERRAND_CONFIG=%s %s node stdio" %s\n' \
    "$work/node.json" "$binary" "$(cat "$work/head-state/id_ed25519.pub")" \
    >"$work/authorized_keys"
chmod 600 "$work/authorized_keys"

cat >"$work/sshd_config" <<EOF
Port $port
ListenAddress 127.0.0.1
HostKey $work/host_ed25519
AuthorizedKeysFile $work/authorized_keys
PidFile $work/sshd.pid
UsePAM no
StrictModes no
PasswordAuthentication no
KbdInteractiveAuthentication no
EOF

"$(command -v sshd)" -D -e -f "$work/sshd_config" 2>"$work/sshd.log" &
sshd_pid=$!
for _ in $(seq 1 50); do
    if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
        break
    fi
    sleep 0.1
done

printf '[127.0.0.1]:%s %s\n' "$port" "$(cut -d' ' -f1,2 "$work/host_ed25519.pub")" \
    >"$work/head-state/known_hosts"

ERRAND_NODE_SSH_TARGET="ssh://$(id -un)@127.0.0.1:$port" \
ERRAND_NODE_SSH_KEY="$work/head-state/id_ed25519" \
ERRAND_NODE_SSH_STATE="$work/head-state" \
ERRAND_LIVE_NODE_STATE="$work/node-state" \
    cargo test --quiet --manifest-path "$root/Cargo.toml" \
    fleet::head::tests::live -- --ignored --nocapture || {
    echo "sshd log:" >&2
    cat "$work/sshd.log" >&2
    exit 1
}

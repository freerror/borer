#!/bin/sh
# Isolated TUI demo: disposable config, simulated SSH, no network connections.
set -eu
cd "$(dirname "$0")/.."
demo=$(mktemp -d)
trap 'rm -rf "$demo"' EXIT
export BORE_CONFIG="$demo/tunnels.toml" BORE_SSH="$demo/mock-ssh"
cat > "$BORE_SSH" <<'STUB'
#!/bin/sh
echo 'debug1: Local forwarding listening on demo port' >&2
exec sleep 3600
STUB
chmod 700 "$BORE_SSH"
id=0
for name in 'Demo web' 'Demo database' 'Demo cache'; do
    id=$((id + 1))
    cat >> "$BORE_CONFIG" <<TUNNEL
[[tunnel]]
id = $id
name = "$name"
kind = "local"
listen_addr = "127.0.0.1"
listen_port = 0
dest_host = "localhost"
dest_port = $((8000 + id))
ssh_user = "demo"
ssh_host = "demo.invalid"
ssh_port = 22
auto_start = $([ "$id" = 1 ] && echo true || echo false)
TUNNEL
done
cargo run --quiet

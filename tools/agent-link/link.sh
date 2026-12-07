#!/bin/sh
# The agent link (README.md beside this script), run on the host: built in
# this repository's devcontainer image the first time and whenever its
# source is newer than the binary, then run here with the committed
# certificates. Arguments go to the binary:
#
#   link.sh keygen NAME     this machine's key; commit peers/NAME.pem
#   link.sh serve           the daemon (systemd-run, README → Running it)
#   link.sh send TEXT…      to every peer on the LAN; stdin when no TEXT
#   link.sh peers           who advertises the link
#   link.sh watch           each message as it arrives, a JSON line apiece
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
bin="$root/target/agent-link/release/taste-agent-link"

stale=
if [ ! -x "$bin" ]; then
	stale=1
elif [ -n "$(find "$here/src" "$here/Cargo.toml" "$here/Cargo.lock" -newer "$bin" 2>/dev/null | head -n1)" ]; then
	stale=1
fi
if [ -n "$stale" ]; then
	echo "building the agent link…" >&2
	podman run --rm --userns=keep-id:uid=1000,gid=1000 \
		--memory=4g --memory-swap=4g -e CARGO_BUILD_JOBS=4 \
		-v "$root:/workspaces/taste-ide:z" -v taste-ide-cargo:/home/dev/.cargo \
		-w /workspaces/taste-ide taste-ide-devcontainer \
		cargo build --release --locked --quiet \
		--manifest-path tools/agent-link/Cargo.toml --target-dir target/agent-link >&2
fi
AGENT_LINK_PEERS="$here/peers" exec "$bin" "$@"

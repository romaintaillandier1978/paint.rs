#!/bin/bash
# Refresh the locally installed plugin and its matching Codex cache atomically per file.
set -euo pipefail
cd "$(dirname "$0")/.."
plugin="$HOME/.agents/plugins/paintrs-mcp"
version=$(/usr/bin/plutil -extract version raw -o - "$plugin/.codex-plugin/plugin.json")
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || exit 1
cache="$HOME/.codex/plugins/cache/rtaillandier-local/paintrs-mcp/$version"
if [[ "${1:-}" != --built ]]; then
    cargo build --locked --release -p paintrs -p paintrs-mcp
fi
src=target/release/paintrs-mcp
[[ -x "$src" && -x target/release/paintrs ]]
for dir in "$plugin" "$cache"; do
    dest="$dir/bin/paintrs-mcp"
    if [[ ! -f "$dest" ]]; then
        printf 'No installed copy at %s\n' "$dest" >&2
        continue
    fi
    if ! cmp -s "$src" "$dest"; then
        tmp=$(mktemp "$dest.XXXXXX")
        trap 'rm -f "$tmp"' EXIT
        install -m 755 "$src" "$tmp"
        cmp "$src" "$tmp"
        mv -f "$tmp" "$dest"
        trap - EXIT
    fi
    printf 'Verified %s\n' "$dest"
done
printf 'Restart Paint.rs using %s/target/release/paintrs and reload the MCP client.\n' "$PWD"

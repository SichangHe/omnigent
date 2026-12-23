#!/bin/sh
# Build our wheel for this machine's platform into dist/.
# The web UI is unchanged, so it comes from the upstream wheel of our base version.
set -eu
cd "$(dirname "$0")/.."
base=$(sed -n 's/^VERSION = "\(.*\)"/\1/p' omnigent/version.py)
scripts/build_rust_mcp.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
uvx pip download -q --no-deps --only-binary :all: -d "$tmp" "omnigent==$base"
python3 -m zipfile -e "$tmp"/omnigent-*.whl "$tmp/wheel"
rm -rf omnigent/server/static/web-ui
cp -R "$tmp/wheel/omnigent/server/static/web-ui" omnigent/server/static/
platform=$(uv run --no-project python -c 'import sysconfig; print(sysconfig.get_platform().replace("-", "_").replace(".", "_"))')
OMNIGENT_SKIP_WEB_UI=true uv build -q --wheel -C=--build-option=--plat-name="$platform" .
ls dist/omnigent-*"$platform".whl

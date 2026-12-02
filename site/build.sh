#!/usr/bin/env bash
# Builds the website into one directory. Usage: site/build.sh [out_dir]  (default: _site)
#
# The docs are built from a staging copy that holds only the pages SUMMARY.md
# lists, so nothing else under docs/ (docs/superpowers/ above all) is published.
set -euo pipefail

MDBOOK_VERSION=0.5.4
LYCHEE_VERSION=0.24.2

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
out="$(realpath -m "${1:-$repo/_site}")"

require() {
	local tool="$1" version="$2"
	if ! command -v "$tool" >/dev/null; then
		echo "error: $tool not found; install $tool $version (cargo install $tool --version $version --locked)" >&2
		exit 1
	fi
	if ! "$tool" --version | grep -qF "$version"; then
		echo "error: $tool $version required, found: $("$tool" --version)" >&2
		exit 1
	fi
}
require mdbook "$MDBOOK_VERSION"
require lychee "$LYCHEE_VERSION"

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

rm -rf "$out"
mkdir -p "$out"

# Docs book.
cp "$repo/site/book.toml" "$stage/"
cp -r "$repo/site/theme" "$stage/"
mkdir "$stage/docs"
cp "$repo/docs/SUMMARY.md" "$repo/docs/demo.gif" "$stage/docs/"
while read -r md; do
	if [[ ! -f "$repo/docs/$md" ]]; then
		echo "error: docs/SUMMARY.md lists $md, which does not exist" >&2
		exit 1
	fi
	cp "$repo/docs/$md" "$stage/docs/"
done < <(grep -oE '\([^)]+\.md\)' "$repo/docs/SUMMARY.md" | tr -d '()')
mdbook build "$stage" -d "$out/docs"

# Fonts, shared by the book and the landing page.
cp -r "$repo/site/fonts" "$out/"

# Landing page.
if [[ -f "$repo/site/index.html" ]]; then
	cp "$repo/site/index.html" "$repo/site/style.css" "$out/"
	cp "$repo/docs/demo.gif" "$out/"
	if [[ -f "$repo/site/og.png" ]]; then
		cp "$repo/site/og.png" "$out/"
	fi
fi

# Every internal link and anchor must resolve. The site's own absolute URL
# (Open Graph, canonical, mdBook's 404 base) and external sites are skipped.
lychee --offline --include-fragments --no-progress \
	--exclude 't3hk0d3\.github\.io' --exclude '^/le-clerk/' \
	--exclude-path "$out/docs/404.html" \
	"$out"

echo "built $out"

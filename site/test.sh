#!/usr/bin/env bash
# Assertions on a built site. Usage: site/test.sh [out_dir]  (default: _site)
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
out="$(realpath -m "${1:-$repo/_site}")"
failures=0

fail() {
	echo "FAIL: $*" >&2
	failures=$((failures + 1))
}

expect_file() {
	[[ -f "$out/$1" ]] || fail "missing $1"
}

# --- Output shape -----------------------------------------------------------

expect_file docs/index.html
while read -r md; do
	expect_file "docs/${md%.md}.html"
done < <(grep -o '([a-z-]*\.md)' "$repo/docs/SUMMARY.md" | tr -d '()')

leaks="$(find "$out" \( -path '*superpowers*' -o -name canvas.json -o -name '*.dc.html' \) -print)"
[[ -z "$leaks" ]] || fail "unpublishable files in output: $leaks"

# --- Docs -------------------------------------------------------------------

# Every anchor link in docs/*.md must resolve under GitHub's heading slug rule,
# so it works on GitHub as well as in the book.
if ! python3 - "$repo/docs" <<'PY'
import pathlib, re, sys

docs = pathlib.Path(sys.argv[1])

def slugs(path):
    seen, out, fenced = {}, set(), False
    for line in path.read_text().splitlines():
        if line.startswith("```"):
            fenced = not fenced
            continue
        m = None if fenced else re.match(r"#{1,6}\s+(.*)", line)
        if not m:
            continue
        text = m.group(1).replace("`", "").strip().lower()
        base = re.sub(r"[^\w\- ]", "", text).replace(" ", "-")
        n = seen.get(base, 0)
        seen[base] = n + 1
        out.add(base if n == 0 else f"{base}-{n}")
    return out

bad = 0
for src in sorted(docs.glob("*.md")):
    for target, anchor in re.findall(r"\]\(([a-z-]*\.md)?#([^)]+)\)", src.read_text()):
        path = docs / target if target else src
        if not path.exists() or anchor not in slugs(path):
            print(f"FAIL: {src.name}: anchor {target}#{anchor} not found under GitHub slugs", file=sys.stderr)
            bad += 1
sys.exit(1 if bad else 0)
PY
then
	failures=$((failures + 1))
fi

if grep -nE '\]\(\.\./' "$repo"/docs/*.md >&2; then
	fail "docs link outside docs/ with a relative path (use an absolute GitHub URL)"
fi

# --- Result -----------------------------------------------------------------

if ((failures > 0)); then
	echo "$failures check(s) failed" >&2
	exit 1
fi
echo "all checks passed"

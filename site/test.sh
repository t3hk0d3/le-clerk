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
done < <(grep -oE '\([^)]+\.md\)' "$repo/docs/SUMMARY.md" | tr -d '()')

if [[ -f "$out/docs/cli.html" ]]; then
	grep -qF 'github.com/t3hk0d3/le-clerk/edit/main/docs/cli.md"' "$out/docs/cli.html" ||
		fail "docs/cli.html edit link does not point at docs/cli.md"
fi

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

# --- Landing page -------------------------------------------------------------

for f in index.html style.css demo.gif fonts/OFL.txt og.png; do
	expect_file "$f"
done

if [[ -f "$out/og.png" ]] && ! file "$out/og.png" | grep -q '1200 x 630'; then
	fail "og.png is not 1200x630: $(file -b "$out/og.png")"
fi

if [[ -f "$out/index.html" ]] && ! python3 - "$out/index.html" <<'PY'
import html.parser, sys

class Head(html.parser.HTMLParser):
    def __init__(self):
        super().__init__()
        self.meta, self.links, self.title, self.in_title = {}, {}, "", False
    def handle_starttag(self, tag, attrs):
        a = dict(attrs)
        if tag == "meta":
            key = a.get("property") or a.get("name")
            if key:
                self.meta[key] = a.get("content", "")
        elif tag == "link" and a.get("rel"):
            self.links[a["rel"]] = a.get("href", "")
        self.in_title = tag == "title"
    def handle_endtag(self, tag):
        self.in_title = False
    def handle_data(self, data):
        if self.in_title:
            self.title += data

h = Head()
h.feed(open(sys.argv[1], encoding="utf-8").read())
site = "https://t3hk0d3.github.io/le-clerk/"
want = {
    "og:image": site + "og.png",
    "og:url": site,
    "twitter:card": "summary_large_image",
}
bad = [f"meta {k} is {h.meta.get(k)!r}, expected {v!r}" for k, v in want.items() if h.meta.get(k) != v]
bad += [f"meta {k} missing or empty" for k in ("og:title", "og:description", "description") if not h.meta.get(k)]
if h.links.get("canonical") != site:
    bad.append(f"canonical is {h.links.get('canonical')!r}")
if h.title != "Le Clerk: shared hardware for coding agents":
    bad.append(f"title is {h.title!r}")
for b in bad:
    print(f"FAIL: index.html head: {b}", file=sys.stderr)
sys.exit(1 if bad else 0)
PY
then
	failures=$((failures + 1))
fi

if [[ -f "$out/index.html" ]] && ! python3 - "$out/index.html" <<'PY'
import html.parser, re, sys

page = open(sys.argv[1], encoding="utf-8").read()
bad = []

for text in ["Your agents, served in turn.", "A front desk for shared hardware",
             ">Install<", "Star on GitHub", "TICKET No. 07",
             "thread-bench, your turn.", "GRANTED", "Take a number",
             "Linux or macOS 14 or later, Rust 1.91 or later, a C compiler and git; Claude Code 2.1.214 or later for the plugin"]:
    if text not in page:
        bad.append(f"missing text: {text}")
for text in ["two minutes", "plaît", "bureau", "accordé"]:
    if text in page.lower():
        bad.append(f"forbidden text: {text}")

class Page(html.parser.HTMLParser):
    def __init__(self):
        super().__init__()
        self.urls, self.imgs, self.install, self.in_install = [], [], [], False
    def handle_starttag(self, tag, attrs):
        a = dict(attrs)
        for key in ("href", "src"):
            if key in a:
                self.urls.append((tag, a.get("rel"), a[key]))
        if tag == "img":
            self.imgs.append(a.get("alt") or "")
        if a.get("id") == "install-commands":
            self.in_install = True
    def handle_endtag(self, tag):
        if tag == "pre":
            self.in_install = False
    def handle_data(self, data):
        if self.in_install:
            self.install.append(data)

p = Page()
p.feed(page)
for tag, rel, url in p.urls:
    if url.startswith("/"):
        bad.append(f"root-relative URL (breaks under /le-clerk/): {url}")
    elif re.match(r"https?:", url):
        if rel == "canonical" and url == "https://t3hk0d3.github.io/le-clerk/":
            continue
        if url.startswith("https://github.com/t3hk0d3/le-clerk"):
            continue
        bad.append(f"third-party or absolute URL: {url}")
if any(not alt.strip() for alt in p.imgs):
    bad.append("an <img> has no alt text")

commands = [l.strip() for l in "".join(p.install).splitlines() if l.strip()]
expected = ["git clone https://github.com/t3hk0d3/le-clerk.git", "cd le-clerk",
            "cargo build --release", "install -m 755 target/release/clerk ~/.local/bin/clerk",
            "claude plugin marketplace add t3hk0d3/le-clerk",
            "claude plugin install leclerk@leclerk --scope user"]
if commands != expected:
    bad.append(f"install commands are {commands}, expected {expected}")

for b in bad:
    print(f"FAIL: index.html: {b}", file=sys.stderr)
sys.exit(1 if bad else 0)
PY
then
	failures=$((failures + 1))
fi

# --- Result -----------------------------------------------------------------

if ((failures > 0)); then
	echo "$failures check(s) failed" >&2
	exit 1
fi
echo "all checks passed"

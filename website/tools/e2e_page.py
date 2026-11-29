"""Writes the "Tested end to end" docs page from the end-to-end suite's results file,
and checks that every docs page links each of its features to that page.

Usage:
  e2e_page.py write <features.toml> <results.json or -> <out.md>
  e2e_page.py check <features.toml> <content dir>

Input: the feature map (one [[feature]] per matrix id, with title and the pages that
describe it) and the results JSON written by the suite. "-" or a missing file means no
run is recorded, and the page says so instead of claiming any pass.
Output: write: the page on disk. check: "e2e links ok" and exit 0, or one line per
problem and exit 1.
"""
import html
import json
import pathlib
import re
import sys
import tomllib

REPO = "https://github.com/ChaoticQubit/troupekit"
RUN_URL = re.compile(r"\Ahttps://github\.com/ChaoticQubit/troupekit/actions/runs/\d{1,20}(/attempts/\d{1,4})?\Z")
TAG = re.compile(r"\Av\d{1,4}\.\d{1,4}\.\d{1,4}(-[0-9A-Za-z.]{1,32})?\Z")
COMMIT = re.compile(r"\A[0-9a-f]{40}\Z")
PATH = re.compile(r"\A[A-Za-z0-9_][A-Za-z0-9_./-]{0,255}\Z")
NAME = re.compile(r"\A[A-Za-z0-9_:. -]{1,120}\Z")
ID = re.compile(r"\A[a-z0-9]+(-[a-z0-9]+)*\Z")
STATUS = {"passed", "failed", "skipped"}
MODES = {"online", "offline"}
MAX_TESTS = 2000
LINK = re.compile(r"\]\((?:\.\./)*tested\.md#([a-z0-9-]+)\)")


def slug(title):
    """Returns the heading id mdBook gives a title: lower case, spaces to hyphens,
    other punctuation dropped."""
    s = "".join(c for c in title.lower() if c.isalnum() or c in " -_")
    return s.replace(" ", "-")


def features(path):
    """Reads the feature map. Input: its path. Output: a list of dicts with id, title
    and pages, in map order. Fails on a malformed or duplicate entry."""
    rows = tomllib.loads(pathlib.Path(path).read_text())["feature"]
    assert rows, "feature map is empty"
    ids = [r["id"] for r in rows]
    assert len(ids) == len(set(ids)), "a feature id is listed twice"
    for r in rows:
        assert set(r) == {"id", "title", "pages"}, f"feature keys {sorted(r)}"
        assert ID.match(r["id"]), f"feature id {r['id']!r}"
        assert slug(r["title"]) == r["id"], f"{r['id']}: title {r['title']!r} must have the id as its heading id"
        assert all(PATH.match(p) and ".." not in p for p in r["pages"]), f"{r['id']}: page path"
    return rows


def results(path, known):
    """Reads and validates the results file. Input: its path (or "-") and the set of
    known feature ids. Output: None when no run is recorded, else a dict with tag,
    commit, run_url and tests. Any field outside its allowed form fails the build."""
    if path == "-" or not pathlib.Path(path).is_file():
        return None
    data = json.loads(pathlib.Path(path).read_text())
    assert data.get("schema") == 1, "results schema must be 1"
    assert TAG.match(data["tag"]), f"tag {data['tag']!r}"
    assert COMMIT.match(data["commit"]), "commit must be a full sha"
    assert RUN_URL.match(data["run_url"]), f"run_url {data['run_url']!r}"
    tests = data["tests"]
    assert 0 < len(tests) <= MAX_TESTS, f"{len(tests)} tests"
    for t in tests:
        assert t["feature"] in known, f"test {t.get('name')!r}: unknown feature {t['feature']!r}"
        assert NAME.match(t["name"]), f"test name {t['name']!r}"
        assert t["mode"] in MODES, f"{t['name']}: mode {t['mode']!r}"
        assert t["status"] in STATUS, f"{t['name']}: status {t['status']!r}"
        assert PATH.match(t["path"]) and ".." not in t["path"], f"{t['name']}: path {t['path']!r}"
        assert isinstance(t["line"], int) and 0 < t["line"] < 1_000_000, f"{t['name']}: line"
        assert RUN_URL.match(t.get("run_url", data["run_url"])), f"{t['name']}: run_url"
        assert len(t.get("reason", "")) <= 300, f"{t['name']}: reason too long"
    return data


def cell(text):
    """Escapes free text for one Markdown table cell."""
    return html.escape(text, quote=True).replace("|", "&#124;").replace("\n", " ")


def result_cell(t):
    """Renders one test's result: only a recorded pass shows a check mark."""
    if t["status"] == "passed":
        return '<span class="yes">✓</span> passed'
    reason = f": {cell(t['reason'])}" if t.get("reason") else ""
    return f'<span class="no">✗</span> {t["status"]}{reason}'


def page(rows, data):
    """Builds the page text. Input: the feature map and the results (or None).
    Output: the Markdown page with front matter."""
    out = [
        "---",
        "title: Tested end to end",
        "description: Every feature with the end-to-end test that runs it against real systems, and the CI run that passed it.",
        "---",
        "",
        "# Tested end to end",
        "",
        "Each feature below has a test that builds an agent or workflow only through the public API and runs it against real systems, with nothing mocked. "
        "This page is generated in CI from the suite's own results file, so it lists only what a run recorded.",
        "",
    ]
    if data is None:
        out += ["No end-to-end run is recorded for this build yet, so no feature shows a result.", ""]
    else:
        out += [f"Results for `{data['tag']}` at commit `{data['commit'][:12]}`, from [this CI run]({data['run_url']}).", ""]
    for r in rows:
        out += [f"## {r['title']}", ""]
        tests = [] if data is None else [t for t in data["tests"] if t["feature"] == r["id"]]
        if not tests:
            out += ["No test result recorded.", ""]
            continue
        out += ["| Test | Mode | Result | Source | Run |", "|---|---|---|---|---|"]
        for t in tests:
            src = f"{REPO}/blob/{data['tag']}/{t['path']}#L{t['line']}"
            run = t.get("run_url", data["run_url"])
            out.append(f"| `{t['name']}` | {t['mode']} | {result_cell(t)} | [{t['path']}]({src}) | [run]({run}) |")
        out.append("")
    return "\n".join(out)


def check(rows, content):
    """Checks the See it tested links. Input: feature map and content dir.
    Output: a list of problems; empty when every page links each of its features
    and every link names a known feature."""
    root = pathlib.Path(content)
    known = {r["id"] for r in rows}
    bad = []
    for r in rows:
        for p in r["pages"]:
            f = root / p
            if not f.is_file():
                bad.append(f"{p}: page in the feature map does not exist")
                continue
            depth = p.count("/")
            want = f"]({'../' * depth}tested.md#{r['id']})"
            if want not in f.read_text():
                bad.append(f"{p}: no See it tested link to {r['id']}")
    for f in sorted(root.rglob("*.md")):
        for fid in LINK.findall(f.read_text()):
            if fid not in known:
                bad.append(f"{f.relative_to(root)}: link to unknown feature {fid}")
    return bad


def main():
    """Runs write or check as described in the module docstring."""
    assert len(sys.argv) == 5 and sys.argv[1] == "write" or len(sys.argv) == 4 and sys.argv[1] == "check", __doc__
    rows = features(sys.argv[2])
    if sys.argv[1] == "check":
        bad = check(rows, sys.argv[3])
        for b in bad:
            print("FAIL:", b)
        if bad:
            sys.exit(1)
        print("e2e links ok")
        return
    data = results(sys.argv[3], {r["id"] for r in rows})
    text = page(rows, data)
    assert text.count("\n## ") == len(rows), "one section per feature"
    pathlib.Path(sys.argv[4]).write_text(text)
    print(f"wrote {sys.argv[4]}: {len(rows)} features, {'no run' if data is None else len(data['tests'])} tests")


if __name__ == "__main__":
    main()

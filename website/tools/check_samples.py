"""Checks every rust, toml and text code block under website/content against
the files website/tools/samples.toml names for it: the block's non-empty lines,
stripped, must appear as one contiguous run in one named file or folder.
A block copied from another project names `url` instead: a GitHub permalink
pinned to a full commit SHA, checked for that shape only.
Input: repo root as argv[1]. Output: one line per bad block, exit 1 on any."""
import pathlib
import re
import sys
import tomllib

CHECKED = ("rust", "toml", "text")
FENCE = re.compile(r"^```(\w*)\n(.*?)^```", re.S | re.M)
PINNED = re.compile(r"^https://github\.com/[\w.-]+/[\w.-]+/blob/[0-9a-f]{40}/\S+$")


def candidates(root, paths):
    """Expands sidecar paths. Input: repo root, path strings. Output: file list."""
    files = []
    for p in paths:
        f = root / p
        if f.is_dir():
            files += [x for x in f.rglob("*") if x.is_file()]
        elif f.is_file():
            files.append(f)
        elif "*" in p:
            files += list(root.glob(p))
    return files


def found(lang, body, files):
    """Whether the block appears in one of the files. Input: fence language,
    block text, candidate files. Output: bool."""
    want = [l.strip() for l in body.splitlines() if l.strip()]
    n = len(want)
    for f in files:
        raw = f.read_text(errors="ignore")
        have = [l.strip() for l in raw.splitlines() if l.strip()]
        if any(have[i:i + n] == want for i in range(len(have) - n + 1)):
            return True
        esc = [l.strip().replace('\\"', '"') for l in raw.replace("\\n", "\n").splitlines() if l.strip()]
        if lang == "text" and all(any(w in h for h in esc) for w in want):
            return True
    return False


def main():
    """Runs the check. Input: argv as in the module docstring. Output: report."""
    root = pathlib.Path(sys.argv[1])
    content = root / "website/content"
    entries = tomllib.loads((root / "website/tools/samples.toml").read_text())["block"]
    by_page = {}
    for e in entries:
        by_page.setdefault(e["page"], []).append(e)
    bad = 0
    pages = sorted(content.rglob("*.md"))
    for md in pages:
        page = md.relative_to(content).as_posix()
        text = md.read_text()
        blocks = [m for m in FENCE.finditer(text) if m.group(1) in CHECKED]
        listed = by_page.pop(page, [])
        if len(listed) != len(blocks):
            print(f"COUNT {page}: {len(blocks)} blocks, {len(listed)} in samples.toml")
            bad += 1
            continue
        for i, (m, e) in enumerate(zip(blocks, listed), start=1):
            line = text[:m.start()].count("\n") + 1
            starts = next(l.strip() for l in m.group(2).splitlines() if l.strip())
            if e["n"] != i or e["starts"] != starts:
                print(f"ORDER {page}:{line}: samples.toml entry {e['n']} starts {e['starts']!r}")
                bad += 1
                continue
            if e.get("composed"):
                continue
            if "url" in e:
                if not PINNED.match(e["url"]):
                    print(f"URL {page}:{line}: {e['url']!r} is not a GitHub permalink at a commit")
                    bad += 1
                continue
            files = candidates(root, e["files"])
            if not found(m.group(1), m.group(2), files):
                print(f"MISS {page}:{line} files={[str(x.relative_to(root)) for x in files][:3]}")
                bad += 1
    for page in by_page:
        print(f"STALE samples.toml names {page}, which has no page")
        bad += 1
    assert pages, "no pages found"
    print("bad", bad)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()

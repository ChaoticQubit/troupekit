"""Checks that every troupekit dependency line in README.md and website/content
names the workspace's major.minor (for example "0.3"), so a patch release never
leaves a stale pin in the docs. Input: repo root as argv[1]. Output: one line per
stale pin, exit 1 on any."""
import pathlib
import re
import sys
import tomllib

PIN = re.compile(r'^\s*troupekit\s*=\s*(?:\{[^}]*?version\s*=\s*)?"([^"]+)"', re.M)


def wanted(root):
    """The version docs must name. Input: repo root. Output: "MAJOR.MINOR"."""
    meta = tomllib.loads((root / "Cargo.toml").read_text())
    version = meta["workspace"]["package"]["version"]
    parts = version.split(".")
    assert len(parts) == 3 and all(p.isdigit() for p in parts), f"version {version!r}"
    return ".".join(parts[:2])


def stale(root, want):
    """Finds pins that differ. Input: repo root, wanted version. Output: list of
    "file:line: found" strings."""
    files = [root / "README.md", *sorted((root / "website" / "content").rglob("*.md"))]
    assert files[0].is_file(), "README.md missing"
    bad = []
    for f in files:
        text = f.read_text()
        for m in PIN.finditer(text):
            if m.group(1) != want:
                line = text.count("\n", 0, m.start()) + 1
                bad.append(f"{f.relative_to(root)}:{line}: \"{m.group(1)}\", want \"{want}\"")
    return bad


def main():
    """Runs the check. Input: argv. Output: exit status."""
    root = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".")
    want = wanted(root)
    bad = stale(root, want)
    for b in bad:
        print(b)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()

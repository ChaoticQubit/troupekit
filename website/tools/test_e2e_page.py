"""Checks e2e_page.py: no recorded run claims no pass, a recorded pass shows a check
mark with links to the source at the tag and to the run, and bad input fails.
Input: none; uses website/tools/e2e_features.toml and temporary files.
Output: "e2e page tests ok" and exit 0, or an AssertionError."""
import json
import pathlib
import sys
import tempfile

sys.path.insert(0, str(pathlib.Path(__file__).parent))
import e2e_page

FEATURES = pathlib.Path(__file__).parent / "e2e_features.toml"
RUN = "https://github.com/ChaoticQubit/troupekit/actions/runs/123"
GOOD = {
    "schema": 1,
    "tag": "v0.4.0",
    "commit": "a" * 40,
    "run_url": RUN,
    "tests": [
        {"feature": "memory", "name": "memory_online", "mode": "online", "status": "passed",
         "path": "crates/troupekit/tests/e2e/memory.rs", "line": 12},
        {"feature": "tools", "name": "tools_offline", "mode": "offline", "status": "skipped",
         "path": "crates/troupekit/tests/e2e/tools.rs", "line": 3, "reason": "no <model> | file"},
    ],
}


def rejects(data, known):
    """Returns True when results() refuses the data."""
    with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as f:
        json.dump(data, f)
    try:
        e2e_page.results(f.name, known)
    except (AssertionError, KeyError):
        return True
    return False


def main():
    """Runs every case."""
    rows = e2e_page.features(FEATURES)
    known = {r["id"] for r in rows}

    empty = e2e_page.page(rows, e2e_page.results("-", known))
    assert "✓" not in empty and "No end-to-end run is recorded" in empty
    assert empty.count("\n## ") == len(rows)

    with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as f:
        json.dump(GOOD, f)
    text = e2e_page.page(rows, e2e_page.results(f.name, known))
    assert text.count("✓") == 1
    assert "https://github.com/ChaoticQubit/troupekit/blob/v0.4.0/crates/troupekit/tests/e2e/memory.rs#L12" in text
    assert f"[run]({RUN})" in text
    assert "&lt;model&gt; &#124; file" in text and "<model>" not in text

    for key, value in [("run_url", "https://evil.example/actions/runs/1"), ("tag", "main"), ("commit", "abc")]:
        assert rejects({**GOOD, key: value}, known), key
    for key, value in [("feature", "nope"), ("status", "green"), ("path", "../etc/passwd"), ("name", "x<script>")]:
        bad = {**GOOD, "tests": [{**GOOD["tests"][0], key: value}]}
        assert rejects(bad, known), key

    assert e2e_page.slug("Pause and resume") == "pause-and-resume"
    print("e2e page tests ok")


if __name__ == "__main__":
    main()

"""Checks that docs.yml deploys the site only after a successful release.
Input: argv[1] the repository root (default "."). Output: one line per failed
rule and exit 1, or "docs workflow ok" and exit 0."""
import pathlib
import re
import sys


def block(text, key, indent):
    """Returns the lines under `key:` at the given indent, up to the next key at that indent."""
    lines = text.splitlines()
    start = next((i for i, l in enumerate(lines) if l == " " * indent + key + ":"), None)
    if start is None:
        return ""
    out = []
    for l in lines[start + 1:]:
        if l.strip() and len(l) - len(l.lstrip()) <= indent:
            break
        out.append(l)
    return "\n".join(out)


def rules(text):
    """Yields (ok, message) for each rule the workflow must keep."""
    on = block(text, "on", 0)
    keys = re.findall(r"^  ([a-z_]+):", on, re.M)
    yield "push" not in keys, "no push trigger: a push to main runs before the tag and the publish"
    yield keys.count("pull_request") == 1, "pull_request trigger kept for build and checks"
    yield keys.count("workflow_dispatch") == 1, "workflow_dispatch trigger kept"
    run = block(on, "workflow_run", 2)
    yield re.search(r"^    workflows: \[release\]$", run, re.M) is not None, "workflow_run on the release workflow"
    yield re.search(r"^    types: \[completed\]$", run, re.M) is not None, "workflow_run on completed runs"
    deploy = block(block(text, "jobs", 0), "deploy", 2)
    cond = re.search(r"^    if: (.+)$", deploy, re.M)
    cond = cond.group(1) if cond else ""
    yield "github.ref == 'refs/heads/main'" in cond, "deploy only from main"
    yield "github.event.workflow_run.conclusion == 'success'" in cond, "deploy only after a successful release"
    yield "pull_request" not in cond, "deploy names the events it accepts; pull_request is not one"
    yield re.search(r"github.event_name == 'workflow_run'", cond) is not None, "deploy accepts workflow_run"
    yield re.search(r"github.event_name == 'workflow_dispatch'", cond) is not None, "deploy accepts workflow_dispatch"
    build = block(block(text, "jobs", 0), "build", 2)
    yield "ref: ${{ github.event_name == 'workflow_run' && 'main' || '' }}" in build, "build checks out main on workflow_run, not the tag"
    yield "github.event.workflow_run.conclusion == 'success'" in build, "build skips a failed release"
    seo = build.find("run: python3 website/tools/seo_pages.py .\n")
    seo_check = build.find("run: python3 website/tools/seo_pages.py . --check")
    links = build.find("uses: lycheeverse/lychee-action@")
    upload = build.find("uses: actions/upload-pages-artifact@")
    yield -1 < links < seo < seo_check < upload, "sitemap and canonical step, then its check, after the link check and before the upload"
    steps = block(build, "steps", 4)
    yield "python3 website/tools/pdf_front.py ." in steps, "the PDF gets its cover and contents page"
    yield "--generate-pdf-document-outline" in steps, "the PDF gets bookmarks"
    yield "python3 website/tools/check_pdf.py ." in steps, "the built PDF is checked"
    order = [steps.find(k) for k in ("pdf_front.py", "--print-to-pdf", "check_pdf.py")]
    yield -1 not in order and order == sorted(order), "cover, then PDF, then the PDF check"
    conc = block(text, "concurrency", 0)
    yield "cancel-in-progress: ${{ github.event_name == 'pull_request' }}" in conc, "only pull_request runs cancel each other"


def main():
    """Runs every rule against .github/workflows/docs.yml."""
    root = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".")
    text = (root / ".github/workflows/docs.yml").read_text()
    bad = [m for ok, m in rules(text) if not ok]
    for m in bad:
        print("FAIL:", m)
    assert all(isinstance(m, str) for m in bad)
    if bad:
        sys.exit(1)
    print("docs workflow ok")


if __name__ == "__main__":
    main()

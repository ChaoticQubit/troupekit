"""Adds a cover page and a linked table of contents to the mdBook print page.

Input: argv[1] the repository root (default "."). Reads website/build/html/print.html,
the version from Cargo.toml and the long logo from assets/brand/logo-light.svg.
Output: print.html rewritten in place with both pages shown only in print, the logo
copied beside it, and "front matter added for N chapters" on stdout.
"""
import html
import pathlib
import re
import shutil
import sys
import tomllib

BREAK = '<div style="break-before: page; page-break-before: always;"></div>'
FRONT_START = '<div id="troupekit-front">'
FRONT_END = '<div id="troupekit-front-end"></div>'
H1 = re.compile(r'\A\s*<h1 id="(?P<id>[^"]+)"[^>]*>(?P<inner>.*?)</h1>', re.S)
TAG = re.compile(r"<[^>]+>")
NAME = "Troupekit"
TAGLINE = "A Rust framework for LLM agents that run inside your own program."
LOGO = "troupekit-logo.svg"
STYLE = """<style>
@media screen {
    #troupekit-front { display: none; }
}
@page :first { margin: 0; }
@media print {
    #troupekit-front { color: #231A2C; }
    .troupekit-cover {
        box-sizing: border-box;
        height: 10.9in;
        display: flex;
        flex-direction: column;
        justify-content: center;
        gap: 0.35in;
        break-after: page;
        page-break-after: always;
        border-top: 0.5in solid #7A2848;
        border-bottom: 0.12in solid #F2A33A;
        padding: 0 1in;
        background: #FBF8F4;
        print-color-adjust: exact;
        -webkit-print-color-adjust: exact;
    }
    .troupekit-cover img { width: 4.2in; height: auto; }
    .troupekit-cover-name { font-family: "Bricolage Grotesque", sans-serif; font-size: 40pt; font-weight: 700; margin: 0; color: #231A2C; }
    .troupekit-cover-tagline { font-family: "Instrument Sans", sans-serif; font-size: 18pt; margin: 0; color: #231A2C; }
    .troupekit-cover-version { font-family: "JetBrains Mono", monospace; font-size: 13pt; margin: 0; color: #7A2848; }
    .troupekit-toc { break-after: page; page-break-after: always; font-size: 10.5pt; line-height: 1.4; }
    .troupekit-toc h1 { margin-top: 0; }
    .troupekit-toc-parts { columns: 2; column-gap: 0.4in; }
    .troupekit-toc-part { font-family: "Bricolage Grotesque", sans-serif; font-weight: 700; color: #7A2848; margin: 0.8em 0 0.2em; break-after: avoid; }
    .troupekit-toc ol { list-style: none; margin: 0; padding: 0; }
    .troupekit-toc li { margin: 0.15em 0; break-inside: avoid; }
    .troupekit-toc a { color: #231A2C; text-decoration: none; }
}
</style>"""


def main_html(page):
    """Finds the book content. Input: print.html text.
    Output: (start, end) offsets of the text inside the single <main> element."""
    assert page.count("<main>") == 1 and page.count("</main>") == 1, "print.html has one <main>"
    start = page.index("<main>") + len("<main>")
    end = page.index("</main>")
    assert start < end
    return start, end


def chapters(page):
    """Lists the chapters of the print page in book order, skipping any front
    matter this tool added. Input: print.html text. Output: a list of
    (id, title) pairs, one per chapter, from each chapter's first h1."""
    start, end = main_html(page)
    body = page[start:end]
    if FRONT_START in body:
        cut = body.index(FRONT_END) + len(FRONT_END)
        body = body[cut:]
    out = []
    for chunk in body.split(BREAK):
        m = H1.match(chunk)
        assert m, f"chapter does not open with an h1: {chunk.strip()[:80]!r}"
        title = " ".join(html.unescape(TAG.sub("", m.group("inner"))).split())
        assert title, f"chapter {m.group('id')} has an empty h1"
        out.append((m.group("id"), title))
    ids = [i for i, _ in out]
    assert len(ids) == len(set(ids)), "two chapters share an id"
    return out


def front(version, parts):
    """Builds the cover and the table of contents. Input: the version string and
    a list of (part name, [(id, title)]). Output: the HTML to put first in <main>."""
    toc = []
    for name, rows in parts:
        items = "".join(f'<li><a href="#{html.escape(i)}">{html.escape(t)}</a></li>' for i, t in rows)
        toc.append(f'<p class="troupekit-toc-part">{html.escape(name)}</p><ol>{items}</ol>')
    return (
        FRONT_START + STYLE
        + '<section class="troupekit-cover">'
        + f'<img src="{LOGO}" alt="troupekit">'
        + f'<p class="troupekit-cover-name">{NAME}</p>'
        + f'<p class="troupekit-cover-tagline">{html.escape(TAGLINE)}</p>'
        + f'<p class="troupekit-cover-version">Version {html.escape(version)}</p>'
        + "</section>"
        + '<nav class="troupekit-toc" aria-label="Contents"><h1 id="troupekit-contents">Contents</h1>'
        + '<div class="troupekit-toc-parts">' + "".join(toc) + "</div></nav>"
        + "</div>" + FRONT_END
    )


def parts_of(rows, found):
    """Groups chapters under the outline's sections. Input: outline rows
    [(section, file)] and the print page chapters [(id, title)] in the same
    order. Output: [(section, [(id, title)])] in book order."""
    assert len(rows) == len(found), f"{len(rows)} outline pages but {len(found)} print chapters"
    parts = []
    for (section, _), chapter in zip(rows, found):
        if not parts or parts[-1][0] != section:
            parts.append((section, []))
        parts[-1][1].append(chapter)
    assert sum(len(c) for _, c in parts) == len(found)
    return parts


def version_of(root):
    """Reads the workspace version. Input: the repository root. Output: e.g. "0.3.1"."""
    meta = tomllib.loads((root / "Cargo.toml").read_text())
    version = meta["workspace"]["package"]["version"]
    assert re.fullmatch(r"\d+\.\d+\.\d+", version), f"version {version!r}"
    return version


def main():
    """Rewrites print.html. Input: argv as in the module docstring. Output: files on disk."""
    sys.path.insert(0, str(pathlib.Path(__file__).parent))
    import convert

    root = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".")
    out = root / "website/build/html"
    path = out / "print.html"
    page = path.read_text()
    assert FRONT_START not in page, "print.html already has front matter"
    found = chapters(page)
    parts = parts_of(convert.outline(root / "website/content/_outline.md"), found)
    start, _ = main_html(page)
    page = page[:start] + front(version_of(root), parts) + page[start:]
    path.write_text(page)
    shutil.copyfile(root / "assets/brand/logo-light.svg", out / LOGO)
    assert chapters(page) == found, "front matter changed the chapter list"
    print(f"front matter added for {len(found)} chapters")


if __name__ == "__main__":
    main()

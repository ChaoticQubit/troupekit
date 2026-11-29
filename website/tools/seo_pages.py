"""Adds search-engine files to the built docs site.

Input: argv[1] the repository root, optional argv[2] "--check".
Write mode: every page from website/build/src gets a canonical link and an
og:url in its head, and the site gets sitemap.xml and robots.txt.
Check mode: exits 1 unless every built HTML page is in sitemap.xml with a
canonical link to its own URL.
"""
import pathlib
import re
import sys
from xml.sax.saxutils import escape

BASE = "https://chaoticqubit.github.io/troupekit/"
NOT_PAGES = {"print.html", "404.html", "toc.html"}
LOC = re.compile(r"<loc>([^<]+)</loc>")


def url_of(rel):
    """Maps an output path to its public URL. Input: a path such as
    "concepts/tools.html". Output: the absolute URL; index.html is the base."""
    assert rel.endswith(".html") and not rel.startswith("/"), rel
    return BASE if rel == "index.html" else BASE + rel


def source_pages(root):
    """Lists the pages mdBook built from the converted source. Input: repo
    root. Output: sorted output paths, one per source .md except SUMMARY.md."""
    src = root / "website/build/src"
    pages = sorted(
        p.relative_to(src).with_suffix(".html").as_posix()
        for p in src.rglob("*.md")
        if p.name != "SUMMARY.md"
    )
    assert pages, f"no source pages under {src}"
    return pages


def built_pages(html):
    """Lists the HTML pages a reader can land on. Input: the build folder.
    Output: sorted output paths without print, 404 and toc pages."""
    return sorted(
        p.relative_to(html).as_posix()
        for p in html.rglob("*.html")
        if p.relative_to(html).as_posix() not in NOT_PAGES
    )


def tag(url):
    """Builds the head tags for one page. Input: its URL. Output: HTML text."""
    u = escape(url, {'"': "&quot;"})
    return f'<link rel="canonical" href="{u}">\n<meta property="og:url" content="{u}">\n'


def add_head(path, url):
    """Inserts the canonical link and og:url into one page. Input: the file
    and its URL. Output: the file rewritten in place."""
    text = path.read_text()
    assert text.count("</head>") == 1, f"{path}: expected one </head>"
    assert 'rel="canonical"' not in text, f"{path}: already has a canonical link"
    path.write_text(text.replace("</head>", tag(url) + "</head>", 1))


def sitemap(urls):
    """Builds sitemap.xml. Input: the page URLs. Output: the XML text."""
    rows = "".join(f"  <url><loc>{escape(u)}</loc></url>\n" for u in urls)
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n'
        f"{rows}</urlset>\n"
    )


def write(root):
    """Write mode. Input: repo root. Output: pages, sitemap.xml and
    robots.txt in website/build/html, and a count on stdout."""
    html = root / "website/build/html"
    pages = source_pages(root)
    for rel in pages:
        page = html / rel
        assert page.is_file(), f"source page {rel} was not built"
        add_head(page, url_of(rel))
    urls = [url_of(rel) for rel in pages]
    assert len(urls) == len(set(urls)), "two pages share a URL"
    (html / "sitemap.xml").write_text(sitemap(urls))
    (html / "robots.txt").write_text(f"User-agent: *\nAllow: /\n\nSitemap: {BASE}sitemap.xml\n")
    print(f"sitemap.xml lists {len(urls)} pages")


def check(root):
    """Check mode. Input: repo root. Output: one line per problem and exit 1,
    or a count and exit 0."""
    html = root / "website/build/html"
    smap = html / "sitemap.xml"
    if not smap.is_file():
        print("FAIL: sitemap.xml is missing")
        sys.exit(1)
    listed = set(LOC.findall(smap.read_text()))
    bad = []
    pages = built_pages(html)
    for rel in pages:
        url = url_of(rel)
        if escape(url) not in listed:
            bad.append(f"FAIL: {rel} is not in sitemap.xml")
        if tag(url) not in (html / rel).read_text():
            bad.append(f"FAIL: {rel} has no canonical link to {url}")
    robots = html / "robots.txt"
    if not robots.is_file() or f"Sitemap: {BASE}sitemap.xml" not in robots.read_text():
        bad.append("FAIL: robots.txt is missing or has no Sitemap line")
    for line in bad:
        print(line)
    if bad or not pages:
        sys.exit(1)
    print(f"sitemap.xml covers all {len(pages)} built pages")


def main():
    """Runs write or check mode as in the module docstring."""
    assert len(sys.argv) in (2, 3), "usage: seo_pages.py <root> [--check]"
    root = pathlib.Path(sys.argv[1])
    if len(sys.argv) == 3:
        assert sys.argv[2] == "--check", sys.argv[2]
        check(root)
    else:
        write(root)


if __name__ == "__main__":
    main()

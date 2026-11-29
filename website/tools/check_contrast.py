"""Checks WCAG AA contrast (4.5:1) for every text colour of both site themes.
Input: argv[1] the repository root (default "."). Reads website/assets/rust-dark.css.
Output: one table row per pair, then "contrast ok" and exit 0, or exit 1 on any low pair."""
import pathlib
import re
import sys

MIN = 4.5
TEXT_ON = {
    "--fg": ["--bg", "--table-alternate-bg", "--table-header-bg", "--quote-bg", "--search-mark-bg"],
    "--sidebar-fg": ["--sidebar-bg"],
    "--sidebar-active": ["--sidebar-bg"],
    "--sidebar-non-existant": ["--sidebar-bg"],
    "--links": ["--bg", "--table-alternate-bg", "--table-header-bg", "--quote-bg", "--sidebar-bg"],
    "--heading-color": ["--bg"],
    "--logo-troupe": ["--bg"],
    "--logo-kit": ["--bg"],
    "--inline-code-color": ["--bg", "--table-alternate-bg", "--table-header-bg", "--quote-bg"],
    "--searchbar-fg": ["--searchbar-bg"],
    "--searchresults-header-fg": ["--bg"],
    "--matrix-yes-color": ["--bg", "--table-alternate-bg"],
    "--matrix-no-color": ["--bg", "--table-alternate-bg"],
    "--blockquote-note-color": ["--bg"],
    "--blockquote-tip-color": ["--bg"],
    "--blockquote-important-color": ["--bg"],
    "--blockquote-warning-color": ["--bg"],
    "--blockquote-caution-color": ["--bg"],
}


def lum(hex6):
    """Returns the relative luminance of a #rrggbb colour."""
    c = [int(hex6[i:i + 2], 16) / 255 for i in (1, 3, 5)]
    c = [x / 12.92 if x <= 0.03928 else ((x + 0.055) / 1.055) ** 2.4 for x in c]
    return 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]


def ratio(a, b):
    """Returns the WCAG contrast ratio of two #rrggbb colours."""
    x, y = sorted((lum(a), lum(b)), reverse=True)
    return (x + 0.05) / (y + 0.05)


def block_vars(css, selector):
    """Returns the custom properties of the first top-level `selector {` block."""
    m = re.search(r"(?m)^" + re.escape(selector) + r" \{(.*?)^\}", css, re.S)
    assert m, selector
    return dict(re.findall(r"(--[\w-]+):\s*(#[0-9A-Fa-f]{6})\s*;", m.group(1)))


def code_pairs(css, theme):
    """Yields (name, colour, ground) for each highlight colour of one theme."""
    bg = re.search(r"\." + theme + r" \.hljs \{\s*background: (#[0-9A-Fa-f]{6});\s*color: (#[0-9A-Fa-f]{6});", css)
    assert bg, theme
    yield "code text", bg.group(2), bg.group(1)
    for sel, colour in re.findall(r"((?:\s*\." + theme + r" \.hljs-[\w-]+,?)+)\s*\{\s*color: (#[0-9A-Fa-f]{6});", css):
        yield "code " + sel.split()[-1].strip(",").removeprefix(".hljs-"), colour, bg.group(1)


def main():
    """Checks both themes and prints every pair."""
    root = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".")
    css = (root / "website/assets/rust-dark.css").read_text()
    low, rows = 0, 0
    for name, theme in (("dark", "rust-dark"), ("light", "rust")):
        v = block_vars(css, "." + theme)
        pairs = [(fg, v[fg], g + " " + v[g], v[g]) for fg, grounds in TEXT_ON.items() for g in grounds]
        pairs += [(n, c, "code " + g, g) for n, c, g in code_pairs(css, theme)]
        for label, fg, where, ground in pairs:
            r = ratio(fg, ground)
            rows += 1
            low += r < MIN
            print(f"| {name} | {label} | {fg} | {where} | {r:.2f} |" + (" LOW" if r < MIN else ""))
    assert rows > 40, rows
    if low:
        print("low", low)
        sys.exit(1)
    print("contrast ok", rows)


if __name__ == "__main__":
    main()

"""Checks the built book PDF: cover, linked contents page and bookmarks.

Input: argv[1] the repository root (default "."). Reads website/build/html/print.html
for the expected chapters and website/build/html/troupekit.pdf.
Output: one line per failed rule and exit 1, or "pdf ok" with the counts and exit 0.
Reads the PDF with the standard library only: objects, object streams, Flate
streams, the outline tree, link annotations and ToUnicode maps for page text.
"""
import pathlib
import re
import sys
import unicodedata
import zlib

sys.path.insert(0, str(pathlib.Path(__file__).parent))
import pdf_front

OBJ = re.compile(rb"(\d+)\s+(\d+)\s+obj\b(.*?)\bendobj", re.S)
REF = re.compile(rb"(\d+)\s+\d+\s+R")


def squash(text):
    """Removes all whitespace and folds ligatures, so text compares the same
    however the PDF spaced or shaped it."""
    return "".join(unicodedata.normalize("NFKC", text).split())


def stream_of(body):
    """Splits an object body. Input: bytes between obj and endobj.
    Output: (dictionary bytes, decoded stream bytes or None)."""
    m = re.search(rb"stream\r?\n", body)
    if m is None or b"endstream" not in body[m.end():]:
        return body, None
    head = body[:m.start()]
    data = body[m.end():body.rindex(b"endstream")]
    if b"/FlateDecode" in head:
        data = zlib.decompressobj().decompress(data)
    return head, data


class Pdf:
    """A parsed PDF: every object by number, as (dictionary bytes, stream bytes or None)."""

    def __init__(self, raw):
        assert raw.startswith(b"%PDF-"), "not a PDF"
        self.objs = {}
        for m in OBJ.finditer(raw):
            self.objs[int(m.group(1))] = stream_of(m.group(3))
        for head, data in list(self.objs.values()):
            if data is not None and b"/ObjStm" in head:
                self._unpack(head, data)
        assert self.objs, "no objects"

    def _unpack(self, head, data):
        """Adds the objects packed in one object stream."""
        n = int(re.search(rb"/N\s+(\d+)", head).group(1))
        first = int(re.search(rb"/First\s+(\d+)", head).group(1))
        nums = [int(x) for x in data[:first].split()]
        assert len(nums) == 2 * n, "object stream index"
        for k in range(n):
            start = first + nums[2 * k + 1]
            end = first + nums[2 * k + 3] if k + 1 < n else len(data)
            self.objs.setdefault(nums[2 * k], (data[start:end], None))

    def get(self, num):
        """Returns the dictionary bytes of object num."""
        assert num in self.objs, f"missing object {num}"
        return self.objs[num][0]

    def key(self, body, name):
        """Returns the value bytes after /name in a dictionary, following one reference."""
        m = re.search(rb"/" + name + rb"(?![A-Za-z])\s*(\d+\s+\d+\s+R|<<|\[.*?\]|\([^)]*\)|<[0-9A-Fa-f]*>|/[^\s/<>\[\]()]+|[-\d.]+)", body, re.S)
        if m is None:
            return None
        value = m.group(1)
        if value == b"<<":
            depth, k = 0, m.start(1)
            while True:
                if body.startswith(b"<<", k):
                    depth, k = depth + 1, k + 2
                elif body.startswith(b">>", k):
                    depth, k = depth - 1, k + 2
                    if depth == 0:
                        break
                else:
                    k += 1
                assert k <= len(body), f"unbalanced dictionary after /{name.decode()}"
            return body[m.start(1):k]
        ref = re.fullmatch(rb"(\d+)\s+\d+\s+R", value)
        return self.get(int(ref.group(1))) if ref else value

    def catalog(self):
        """Returns the dictionary bytes of the document catalog."""
        cats = [h for h, _ in self.objs.values() if re.search(rb"/Type\s*/Catalog\b", h)]
        assert len(cats) == 1, f"{len(cats)} catalogs"
        return cats[0]

    def pages(self):
        """Returns the page object numbers in reading order."""
        root = REF.search(re.search(rb"/Pages\s+\d+\s+\d+\s+R", self.catalog()).group(0))
        out = []

        def walk(num):
            body = self.get(num)
            if re.search(rb"/Type\s*/Page\b", body):
                out.append(num)
                return
            kids = re.search(rb"/Kids\s*\[(.*?)\]", body, re.S).group(1)
            for k in REF.finditer(kids):
                walk(int(k.group(1)))

        walk(int(root.group(1)))
        return out

    def outline(self):
        """Returns every bookmark title, depth first, in document order."""
        first = self.key(self.catalog(), b"Outlines")
        if first is None:
            return []
        titles = []

        def walk(ref):
            while ref is not None:
                num = int(ref.group(1))
                body = self.get(num)
                titles.append(pdf_string(re.search(rb"/Title\s*(\(.*?(?<!\\)\)|<[0-9A-Fa-f\s]*>)", body, re.S).group(1)))
                child = re.search(rb"/First\s+(\d+)\s+\d+\s+R", body)
                if child:
                    walk(child)
                ref = re.search(rb"/Next\s+(\d+)\s+\d+\s+R", body)

        walk(re.search(rb"/First\s+(\d+)\s+\d+\s+R", first))
        return titles

    def links(self, page):
        """Returns (internal, external) link annotation counts on one page."""
        annots = self.key(self.get(page), b"Annots")
        if annots is None:
            return 0, 0
        internal = external = 0
        for ref in REF.finditer(annots):
            body = self.get(int(ref.group(1)))
            if not re.search(rb"/Subtype\s*/Link", body):
                continue
            if re.search(rb"/URI\b", body):
                external += 1
            elif re.search(rb"/Dest\b|/GoTo\b", body):
                internal += 1
        return internal, external

    def text(self, page):
        """Returns the text on one page, decoded through each font's ToUnicode map."""
        body = self.get(page)
        res = self.key(body, b"Resources")
        fonts = self.key(res, b"Font") if res else None
        maps = {}
        for m in re.finditer(rb"/([^\s/<>\[\]]+)\s+(\d+)\s+\d+\s+R", fonts or b""):
            font = self.get(int(m.group(2)))
            tu = re.search(rb"/ToUnicode\s+(\d+)\s+\d+\s+R", font)
            two = b"/Type0" in font
            maps[m.group(1)] = (cmap(self.objs[int(tu.group(1))][1]) if tu else {}, two)
        content = self.key(body, b"Contents")
        nums = [int(r.group(1)) for r in REF.finditer(re.search(rb"/Contents\s*(\[.*?\]|\d+\s+\d+\s+R)", body, re.S).group(1))]
        data = b"\n".join(self.objs[n][1] or b"" for n in nums)
        assert content is not None
        return show(data, maps)


def pdf_string(token):
    """Decodes a PDF string token, literal or hex, UTF-16BE when it has a BOM."""
    if token.startswith(b"<"):
        raw = bytes.fromhex(token[1:-1].decode().replace(" ", "").replace("\n", ""))
    else:
        raw = re.sub(rb"\\([nrtbf()\\]|[0-7]{1,3})", lambda m: unescape(m.group(1)), token[1:-1])
    if raw.startswith(b"\xfe\xff"):
        return raw[2:].decode("utf-16-be")
    return raw.decode("latin-1")


def unescape(esc):
    """Maps one backslash escape of a literal string to its byte."""
    table = {b"n": b"\n", b"r": b"\r", b"t": b"\t", b"b": b"\b", b"f": b"\f"}
    if esc in table:
        return table[esc]
    if esc[:1].isdigit():
        return bytes([int(esc, 8) & 0xFF])
    return esc


def cmap(data):
    """Parses a ToUnicode CMap. Input: its decoded stream. Output: {code: text}."""
    out = {}
    text = data or b""
    for block in re.findall(rb"beginbfchar(.*?)endbfchar", text, re.S):
        for src, dst in re.findall(rb"<([0-9A-Fa-f]+)>\s*<([0-9A-Fa-f]+)>", block):
            out[int(src, 16)] = bytes.fromhex(dst.decode()).decode("utf-16-be", "replace")
    for block in re.findall(rb"beginbfrange(.*?)endbfrange", text, re.S):
        for lo, hi, dst in re.findall(rb"<([0-9A-Fa-f]+)>\s*<([0-9A-Fa-f]+)>\s*(<[0-9A-Fa-f]+>|\[[^\]]*\])", block):
            lo, hi = int(lo, 16), int(hi, 16)
            if dst.startswith(b"["):
                for k, d in enumerate(re.findall(rb"<([0-9A-Fa-f]+)>", dst)):
                    out[lo + k] = bytes.fromhex(d.decode()).decode("utf-16-be", "replace")
                continue
            base = bytes.fromhex(dst[1:-1].decode()).decode("utf-16-be", "replace")
            for k in range(hi - lo + 1):
                out[lo + k] = base[:-1] + chr(ord(base[-1]) + k)
    return out


def show(data, maps):
    """Decodes the shown strings of a content stream. Input: content bytes and
    {font name: (cmap, two-byte codes)}. Output: the page text, one line per text object."""
    out = []
    current = ({}, False)
    for m in re.finditer(rb"/([^\s/<>\[\]()]+)\s+[-\d.]+\s+Tf|(<[0-9A-Fa-f\s]*>|\((?:\\.|[^\\)])*\))|\bET\b", data, re.S):
        if m.group(1) is not None:
            current = maps.get(m.group(1), ({}, False))
            continue
        if m.group(2) is None:
            out.append("\n")
            continue
        token = m.group(2)
        if token.startswith(b"<"):
            raw = bytes.fromhex(re.sub(rb"\s", b"", token[1:-1]).decode())
        else:
            raw = re.sub(rb"\\([nrtbf()\\]|[0-7]{1,3})", lambda e: unescape(e.group(1)), token[1:-1])
        table, two = current
        step = 2 if two else 1
        for k in range(0, len(raw) - step + 1, step):
            code = int.from_bytes(raw[k:k + step], "big")
            out.append(table.get(code, chr(code) if not two else ""))
    return "".join(out)


def rules(pdf, found, version):
    """Yields (ok, message) for each rule the PDF must keep."""
    pages = pdf.pages()
    yield len(pages) > len(found), f"PDF has {len(pages)} pages for {len(found)} chapters"
    if len(pages) < 3:
        return
    cover = squash(pdf.text(pages[0]))
    yield squash(pdf_front.NAME) in cover, "page 1 shows the name"
    yield squash(pdf_front.TAGLINE) in cover, "page 1 shows the tagline"
    yield squash(f"Version {version}") in cover, f"page 1 shows Version {version}"
    toc = squash(pdf.text(pages[1]))
    yield toc.startswith("Contents"), "page 2 is the contents page"
    missing = [t for _, t in found if squash(t) not in toc]
    yield not missing, f"page 2 lists every chapter; missing {missing}"
    internal, external = pdf.links(pages[1])
    yield internal == len(found), f"page 2 has {internal} chapter links for {len(found)} chapters"
    yield external == 0, f"page 2 has {external} external links"
    marks = [squash(t) for t in pdf.outline()]
    yield len(marks) > len(found), f"outline has {len(marks)} bookmarks"
    absent = [t for _, t in found if squash(t) not in marks]
    yield not absent, f"every chapter is a bookmark; missing {absent}"
    yield "Contents" in marks, "the contents page is a bookmark"


def main():
    """Runs every rule against the built PDF."""
    root = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".")
    out = root / "website/build/html"
    found = pdf_front.chapters((out / "print.html").read_text())
    pdf = Pdf((out / "troupekit.pdf").read_bytes())
    bad = [m for ok, m in rules(pdf, found, pdf_front.version_of(root)) if not ok]
    for m in bad:
        print("FAIL:", m)
    if bad:
        sys.exit(1)
    print(f"pdf ok: {len(pdf.pages())} pages, {len(found)} chapters linked, {len(pdf.outline())} bookmarks")


if __name__ == "__main__":
    main()

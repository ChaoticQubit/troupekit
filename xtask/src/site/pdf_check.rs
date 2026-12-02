//! `cargo xtask pdf-check [root]`: checks the built book PDF for its cover,
//! linked contents pages and bookmarks. Reads website/build/html/print.html for
//! the expected chapters and website/build/html/troupekit.pdf. Prints one line
//! per failed rule and exits 1, or "pdf ok" with the counts. Parses objects,
//! object streams, Flate streams, the outline tree, link annotations and
//! ToUnicode maps itself.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;

use icu_normalizer::ComposingNormalizerBorrowed;
use regex::bytes::Regex;

use super::compat::{is_space, read, repr_list};
use super::pdf_front::{self, Chapter};

const MAX_DEPTH: usize = 64;
const MAX_BOOKMARKS: usize = 100_000;
const MAX_RANGE: u64 = 0x1_0000;

/// The most pages the contents may take. More fails the check, so a book
/// that keeps growing shows before its contents crowd the front of the PDF.
const MAX_CONTENTS_PAGES: usize = 4;

/// Counts the contents pages: the first page after the cover and each page
/// after it up to the first that opens with `first`, the first chapter's
/// title, reading at most `MAX_CONTENTS_PAGES` pages past the first. Input:
/// the squashed text of the pages after the cover. Output: the count.
fn contents_len(texts: &[String], first: &str) -> usize {
    let more = texts
        .iter()
        .skip(1)
        .take(MAX_CONTENTS_PAGES)
        .take_while(|t| !t.starts_with(first))
        .count();
    assert!(more <= MAX_CONTENTS_PAGES);
    1 + more
}

/// Compiles a byte pattern. Input: the pattern. Output: the regex.
fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

static OBJ: LazyLock<Regex> = LazyLock::new(|| re(r"(?s-u)(\d+)\s+(\d+)\s+obj\b(.*?)\bendobj"));
static REF: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)(\d+)\s+\d+\s+R"));
static REF_FULL: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)\A(\d+)\s+\d+\s+R\z"));
static STREAM: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)stream\r?\n"));
static OBJSTM_N: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)/N\s+(\d+)"));
static OBJSTM_FIRST: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)/First\s+(\d+)"));
static VALUE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?s-u)\A\s*(\d+\s+\d+\s+R|<<|\[.*?\]|\([^)]*\)|<[0-9A-Fa-f]*>|/[^\s/<>\[\]()]+|[-\d.]+)")
});
static CATALOG: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)/Type\s*/Catalog\b"));
static PAGES: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)/Pages\s+\d+\s+\d+\s+R"));
static PAGE: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)/Type\s*/Page\b"));
static KIDS: LazyLock<Regex> = LazyLock::new(|| re(r"(?s-u)/Kids\s*\[(.*?)\]"));
static FIRST: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)/First\s+(\d+)\s+\d+\s+R"));
static NEXT: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)/Next\s+(\d+)\s+\d+\s+R"));
static HEX_TITLE: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)\A<[0-9A-Fa-f\s]*>"));
static LINK: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)/Subtype\s*/Link"));
static URI: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)/URI\b"));
static GOTO: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)/Dest\b|/GoTo\b"));
static FONT_REF: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)/([^\s/<>\[\]]+)\s+(\d+)\s+\d+\s+R"));
static TO_UNICODE: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)/ToUnicode\s+(\d+)\s+\d+\s+R"));
static CONTENTS: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?s-u)/Contents\s*(\[.*?\]|\d+\s+\d+\s+R)"));
static ESCAPE: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)\\([nrtbf()\\]|[0-7]{1,3})"));
static BFCHAR: LazyLock<Regex> = LazyLock::new(|| re(r"(?s-u)beginbfchar(.*?)endbfchar"));
static BFRANGE: LazyLock<Regex> = LazyLock::new(|| re(r"(?s-u)beginbfrange(.*?)endbfrange"));
static PAIR: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)<([0-9A-Fa-f]+)>\s*<([0-9A-Fa-f]+)>"));
static RANGE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?-u)<([0-9A-Fa-f]+)>\s*<([0-9A-Fa-f]+)>\s*(<[0-9A-Fa-f]+>|\[[^\]]*\])"));
static HEX: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)<([0-9A-Fa-f]+)>"));
static SHOW: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?s-u)/([^\s/<>\[\]()]+)\s+[-\d.]+\s+Tf|(<[0-9A-Fa-f\s]*>|\((?:\\.|[^\\)])*\))|\bET\b")
});

/// Removes all whitespace and folds ligatures with NFKC, so text compares the
/// same however the PDF spaced or shaped it. Input: text. Output: the squashed text.
fn squash(text: &str) -> String {
    ComposingNormalizerBorrowed::new_nfkc()
        .normalize(text)
        .chars()
        .filter(|&c| !is_space(c))
        .collect()
}

/// Reads an ASCII decimal from a regex group. Input: the bytes. Output: the number.
fn num(bytes: &[u8]) -> Result<u64, String> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("bad number {}", String::from_utf8_lossy(bytes)))
}

/// Decodes hex digits, skipping ASCII whitespace as Python's `bytes.fromhex`
/// does. Input: the digits. Output: the bytes, or an error on odd or bad digits.
fn from_hex(digits: &[u8]) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = digits
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if !clean.len().is_multiple_of(2) {
        return Err(format!(
            "odd hex string {}",
            String::from_utf8_lossy(digits)
        ));
    }
    clean
        .chunks(2)
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
                .ok_or_else(|| format!("bad hex {}", String::from_utf8_lossy(pair)))
        })
        .collect()
}

/// Decodes UTF-16BE, replacing bad units and a trailing odd byte with U+FFFD.
/// Input: the bytes. Output: the text.
fn utf16_lossy(raw: &[u8]) -> String {
    let units = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&p| u16::from_be_bytes(p));
    let mut out: String = char::decode_utf16(units)
        .map(|c| c.unwrap_or('\u{fffd}'))
        .collect();
    if raw.len() % 2 == 1 {
        out.push('\u{fffd}');
    }
    out
}

/// Maps one backslash escape of a literal string to its byte. Input: the
/// escape without its backslash. Output: the bytes it stands for.
fn unescape(esc: &[u8]) -> Vec<u8> {
    match esc {
        b"n" => vec![b'\n'],
        b"r" => vec![b'\r'],
        b"t" => vec![b'\t'],
        b"b" => vec![8],
        b"f" => vec![12],
        [d, ..] if d.is_ascii_digit() => {
            let value = esc
                .iter()
                .fold(0u32, |acc, &b| acc * 8 + u32::from(b - b'0'));
            vec![(value & 0xFF) as u8]
        }
        other => other.to_vec(),
    }
}

/// Replaces every backslash escape in a literal string body. Input: the
/// bytes between the parentheses. Output: the raw string bytes.
fn unescape_all(body: &[u8]) -> Vec<u8> {
    ESCAPE
        .replace_all(body, |c: &regex::bytes::Captures| unescape(&c[1]))
        .into_owned()
}

/// Decodes a PDF string token, literal or hex, UTF-16BE when it has a BOM.
/// Input: the token with its delimiters. Output: the text.
fn pdf_string(token: &[u8]) -> Result<String, String> {
    if token.len() < 2 {
        return Err(format!(
            "bad string token {}",
            String::from_utf8_lossy(token)
        ));
    }
    let inner = &token[1..token.len() - 1];
    let raw = if token[0] == b'<' {
        from_hex(inner)?
    } else {
        unescape_all(inner)
    };
    if let Some(rest) = raw.strip_prefix(b"\xfe\xff") {
        if rest.len() % 2 == 1 {
            return Err("odd UTF-16 string".into());
        }
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&p| u16::from_be_bytes(p))
            .collect();
        return String::from_utf16(&units).map_err(|e| e.to_string());
    }
    Ok(raw.iter().map(|&b| char::from(b)).collect())
}

/// Parses a ToUnicode CMap. Input: its decoded stream. Output: code to text.
fn cmap(data: &[u8]) -> Result<HashMap<u64, String>, String> {
    let mut out = HashMap::new();
    let code = |hex: &[u8]| -> Result<u64, String> {
        std::str::from_utf8(hex)
            .ok()
            .and_then(|h| u64::from_str_radix(h, 16).ok())
            .ok_or_else(|| format!("bad code {}", String::from_utf8_lossy(hex)))
    };
    for block in BFCHAR.captures_iter(data) {
        for m in PAIR.captures_iter(&block[1]) {
            out.insert(code(&m[1])?, utf16_lossy(&from_hex(&m[2])?));
        }
    }
    for block in BFRANGE.captures_iter(data) {
        for m in RANGE.captures_iter(&block[1]) {
            let (lo, hi, dst) = (code(&m[1])?, code(&m[2])?, &m[3]);
            if dst.starts_with(b"[") {
                for (k, d) in HEX.captures_iter(dst).enumerate() {
                    let at = lo.checked_add(k as u64).ok_or("bfrange code overflow")?;
                    out.insert(at, utf16_lossy(&from_hex(&d[1])?));
                }
                continue;
            }
            if hi >= lo && hi - lo >= MAX_RANGE {
                return Err(format!("bfrange {lo:x}..{hi:x} is too wide"));
            }
            let base: Vec<char> = utf16_lossy(&from_hex(&dst[1..dst.len() - 1])?)
                .chars()
                .collect();
            assert!(
                !base.is_empty(),
                "a bfrange target has at least one hex byte"
            );
            let (head, last) = base.split_at(base.len() - 1);
            let head: String = head.iter().collect();
            let count = if hi >= lo { hi - lo + 1 } else { 0 };
            for k in 0..count {
                let shifted = char::from_u32(last[0] as u32 + k as u32).unwrap_or('\u{fffd}');
                out.insert(lo + k, format!("{head}{shifted}"));
            }
        }
    }
    Ok(out)
}

/// Decodes the shown strings of a content stream. Input: the content bytes
/// and font name to (CMap, two-byte codes). Output: the page text, one line
/// per text object.
fn show(
    data: &[u8],
    maps: &HashMap<Vec<u8>, (HashMap<u64, String>, bool)>,
) -> Result<String, String> {
    let empty = (HashMap::new(), false);
    let mut current = &empty;
    let mut out = String::new();
    for m in SHOW.captures_iter(data) {
        if let Some(font) = m.get(1) {
            current = maps.get(font.as_bytes()).unwrap_or(&empty);
            continue;
        }
        let Some(token) = m.get(2).map(|t| t.as_bytes()) else {
            out.push('\n');
            continue;
        };
        let raw = if token[0] == b'<' {
            from_hex(&token[1..token.len() - 1])?
        } else {
            unescape_all(&token[1..token.len() - 1])
        };
        let (table, two) = current;
        let step = if *two { 2 } else { 1 };
        for chunk in raw.chunks_exact(step) {
            let code = chunk.iter().fold(0u64, |acc, &b| acc << 8 | u64::from(b));
            match table.get(&code) {
                Some(text) => out.push_str(text),
                None if !two => out.push(char::from(chunk[0])),
                None => {}
            }
        }
    }
    Ok(out)
}

/// One object: its dictionary bytes and its decoded stream, if any.
type Object = (Vec<u8>, Option<Vec<u8>>);

/// Splits an object body. Input: the bytes between obj and endobj. Output:
/// the dictionary bytes and the decoded stream bytes, if it has a stream.
fn stream_of(body: &[u8]) -> Object {
    let Some(m) = STREAM.find(body) else {
        return (body.to_vec(), None);
    };
    let tail = &body[m.end()..];
    let Some(end) = tail.windows(9).rposition(|w| w == b"endstream") else {
        return (body.to_vec(), None);
    };
    let head = body[..m.start()].to_vec();
    let mut data = tail[..end].to_vec();
    if head.windows(12).any(|w| w == b"/FlateDecode") {
        let mut inflated = Vec::new();
        let _partial_ok =
            flate2::read::ZlibDecoder::new(data.as_slice()).read_to_end(&mut inflated);
        data = inflated;
    }
    (head, Some(data))
}

/// A parsed PDF: every object by number.
struct Pdf {
    objs: HashMap<u64, Object>,
}

impl Pdf {
    /// Parses a PDF. Input: the file bytes. Output: every object, including
    /// those packed in object streams, or an error when it is not a PDF.
    fn new(raw: &[u8]) -> Result<Pdf, String> {
        if !raw.starts_with(b"%PDF-") {
            return Err("not a PDF".into());
        }
        let mut objs = HashMap::new();
        for m in OBJ.captures_iter(raw) {
            objs.insert(num(&m[1])?, stream_of(&m[3]));
        }
        let mut packed: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut keys: Vec<&u64> = objs.keys().collect();
        keys.sort();
        for k in keys {
            if let (head, Some(data)) = &objs[k]
                && head.windows(7).any(|w| w == b"/ObjStm")
            {
                packed.extend(Self::unpack(head, data)?);
            }
        }
        for (n, body) in packed {
            objs.entry(n).or_insert((body, None));
        }
        if objs.is_empty() {
            return Err("no objects".into());
        }
        Ok(Pdf { objs })
    }

    /// Lists the objects packed in one object stream. Input: its dictionary
    /// and decoded data. Output: (number, dictionary bytes) pairs.
    fn unpack(head: &[u8], data: &[u8]) -> Result<Vec<(u64, Vec<u8>)>, String> {
        let field = |r: &Regex| -> Result<usize, String> {
            let m = r
                .captures(head)
                .ok_or("object stream without /N or /First")?;
            Ok(num(&m[1])? as usize)
        };
        let (n, first) = (field(&OBJSTM_N)?, field(&OBJSTM_FIRST)?);
        let index = data.get(..first).ok_or("object stream index")?;
        let nums: Vec<usize> = index
            .split(|b| b.is_ascii_whitespace())
            .filter(|w| !w.is_empty())
            .map(|w| num(w).map(|v| v as usize))
            .collect::<Result<_, _>>()?;
        if nums.len() != 2 * n {
            return Err("object stream index".into());
        }
        let mut out = Vec::with_capacity(n);
        for k in 0..n {
            let start = (first + nums[2 * k + 1]).min(data.len());
            let end = if k + 1 < n {
                (first + nums[2 * k + 3]).min(data.len())
            } else {
                data.len()
            };
            out.push((nums[2 * k] as u64, data[start..end.max(start)].to_vec()));
        }
        Ok(out)
    }

    /// The dictionary bytes of object `num`. Input: the number. Output: the bytes.
    fn get(&self, num: u64) -> Result<&[u8], String> {
        self.objs
            .get(&num)
            .map(|(head, _)| head.as_slice())
            .ok_or_else(|| format!("missing object {num}"))
    }

    /// The stream bytes of object `num`. Input: the number. Output: the
    /// stream, None when the object has none.
    fn stream(&self, num: u64) -> Result<Option<&[u8]>, String> {
        self.objs
            .get(&num)
            .map(|(_, data)| data.as_deref())
            .ok_or_else(|| format!("KeyError: {num}"))
    }

    /// The value after `/name` in a dictionary, following one reference.
    /// Input: the dictionary bytes and the key. Output: the value bytes, or
    /// None when the key is absent.
    fn key(&self, body: &[u8], name: &str) -> Result<Option<Vec<u8>>, String> {
        let needle = format!("/{name}");
        let mut from = 0;
        while let Some(at) = find(&body[from..], needle.as_bytes()).map(|i| i + from) {
            from = at + 1;
            let after = at + needle.len();
            if body.get(after).is_some_and(|b| b.is_ascii_alphabetic()) {
                continue;
            }
            let Some(m) = VALUE.captures(&body[after..]) else {
                continue;
            };
            let value = m.get(1).map_or(0..0, |v| v.range());
            let (start, value) = (
                after + value.start,
                &body[after + value.start..after + value.end],
            );
            if value == b"<<" {
                let (mut depth, mut k) = (0usize, start);
                loop {
                    if body[k..].starts_with(b"<<") {
                        depth += 1;
                        k += 2;
                    } else if body[k..].starts_with(b">>") {
                        depth -= 1;
                        k += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        k += 1;
                    }
                    if k > body.len() {
                        return Err(format!("unbalanced dictionary after /{name}"));
                    }
                }
                return Ok(Some(body[start..k].to_vec()));
            }
            if let Some(r) = REF_FULL.captures(value) {
                return Ok(Some(self.get(num(&r[1])?)?.to_vec()));
            }
            return Ok(Some(value.to_vec()));
        }
        Ok(None)
    }

    /// The dictionary bytes of the document catalog. Output: the bytes, or an
    /// error unless exactly one catalog exists.
    fn catalog(&self) -> Result<&[u8], String> {
        let cats: Vec<&[u8]> = self
            .objs
            .values()
            .map(|(h, _)| h.as_slice())
            .filter(|h| CATALOG.is_match(h))
            .collect();
        match cats.as_slice() {
            [one] => Ok(one),
            _ => Err(format!("{} catalogs", cats.len())),
        }
    }

    /// The page object numbers in reading order.
    fn pages(&self) -> Result<Vec<u64>, String> {
        let root = PAGES.find(self.catalog()?).ok_or("catalog has no /Pages")?;
        let root = REF
            .captures(root.as_bytes())
            .ok_or("catalog has no /Pages")?;
        let mut out = Vec::new();
        self.walk_pages(num(&root[1])?, 0, &mut out)?;
        Ok(out)
    }

    /// Collects the pages under one node of the page tree. Input: the node,
    /// its depth and the list to extend. Output: the list in reading order.
    fn walk_pages(&self, node: u64, depth: usize, out: &mut Vec<u64>) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(format!("page tree deeper than {MAX_DEPTH}"));
        }
        let body = self.get(node)?;
        if PAGE.is_match(body) {
            out.push(node);
            return Ok(());
        }
        let kids = KIDS
            .captures(body)
            .ok_or_else(|| format!("page node {node} has no /Kids"))?;
        for k in REF.captures_iter(&kids[1]) {
            self.walk_pages(num(&k[1])?, depth + 1, out)?;
        }
        Ok(())
    }

    /// Every bookmark title, depth first, in document order.
    fn outline(&self) -> Result<Vec<String>, String> {
        let Some(first) = self.key(self.catalog()?, "Outlines")? else {
            return Ok(Vec::new());
        };
        let mut titles = Vec::new();
        let start = FIRST.captures(&first).map(|m| num(&m[1])).transpose()?;
        self.walk_outline(start, 0, &mut titles)?;
        Ok(titles)
    }

    /// Collects the titles of one bookmark level and its children. Input: the
    /// first bookmark, the depth and the list to extend. Output: the list.
    fn walk_outline(
        &self,
        mut item: Option<u64>,
        depth: usize,
        titles: &mut Vec<String>,
    ) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(format!("outline deeper than {MAX_DEPTH}"));
        }
        while let Some(n) = item {
            if titles.len() >= MAX_BOOKMARKS {
                return Err(format!("more than {MAX_BOOKMARKS} bookmarks"));
            }
            let body = self.get(n)?;
            let token = title_token(body).ok_or_else(|| format!("bookmark {n} has no /Title"))?;
            titles.push(pdf_string(token)?);
            if let Some(child) = FIRST.captures(body) {
                self.walk_outline(Some(num(&child[1])?), depth + 1, titles)?;
            }
            item = NEXT.captures(body).map(|m| num(&m[1])).transpose()?;
        }
        Ok(())
    }

    /// Counts link annotations on one page. Input: the page number. Output:
    /// (internal, external) link counts.
    fn links(&self, page: u64) -> Result<(usize, usize), String> {
        let Some(annots) = self.key(self.get(page)?, "Annots")? else {
            return Ok((0, 0));
        };
        let (mut internal, mut external) = (0, 0);
        for r in REF.captures_iter(&annots) {
            let body = self.get(num(&r[1])?)?;
            if !LINK.is_match(body) {
                continue;
            }
            if URI.is_match(body) {
                external += 1;
            } else if GOTO.is_match(body) {
                internal += 1;
            }
        }
        Ok((internal, external))
    }

    /// The text on one page, decoded through each font's ToUnicode map.
    /// Input: the page number. Output: the text.
    fn text(&self, page: u64) -> Result<String, String> {
        let body = self.get(page)?;
        let fonts = match self.key(body, "Resources")? {
            Some(res) => self.key(&res, "Font")?,
            None => None,
        };
        let mut maps = HashMap::new();
        for m in FONT_REF.captures_iter(fonts.as_deref().unwrap_or_default()) {
            let font = self.get(num(&m[2])?)?;
            let table = match TO_UNICODE.captures(font) {
                Some(tu) => cmap(self.stream(num(&tu[1])?)?.unwrap_or_default())?,
                None => HashMap::new(),
            };
            let two = font.windows(6).any(|w| w == b"/Type0");
            maps.insert(m[1].to_vec(), (table, two));
        }
        if self.key(body, "Contents")?.is_none() {
            return Err(format!("page {page} has no /Contents"));
        }
        let list = CONTENTS
            .captures(body)
            .ok_or_else(|| format!("page {page} has no /Contents"))?;
        let mut parts = Vec::new();
        for r in REF.captures_iter(&list[1]) {
            parts.push(self.stream(num(&r[1])?)?.unwrap_or_default().to_vec());
        }
        show(&parts.join(&b'\n'), &maps)
    }
}

/// Finds a byte string. Input: haystack and needle. Output: the first offset.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The `/Title` string token of a bookmark: a literal up to the first `)` not
/// after a backslash, or a hex string. Input: the bookmark dictionary.
/// Output: the token with its delimiters.
fn title_token(body: &[u8]) -> Option<&[u8]> {
    let mut from = 0;
    while let Some(at) = find(&body[from..], b"/Title").map(|i| i + from) {
        from = at + 1;
        let mut k = at + b"/Title".len();
        while body
            .get(k)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == 0x0b)
        {
            k += 1;
        }
        match body.get(k) {
            Some(b'(') => {
                let close = (k + 1..body.len()).find(|&j| body[j] == b')' && body[j - 1] != b'\\');
                if let Some(j) = close {
                    return Some(&body[k..=j]);
                }
            }
            Some(b'<') => {
                if let Some(m) = HEX_TITLE.find(&body[k..]) {
                    return Some(&body[k..k + m.end()]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Checks every rule the PDF must keep. Input: the PDF, the print chapters
/// and the version. Output: (ok, message) per rule.
fn rules(pdf: &Pdf, found: &[Chapter], version: &str) -> Result<Vec<(bool, String)>, String> {
    let pages = pdf.pages()?;
    let mut out = vec![(
        pages.len() > found.len(),
        format!("PDF has {} pages for {} chapters", pages.len(), found.len()),
    )];
    if pages.len() < 3 {
        return Ok(out);
    }
    let cover = squash(&pdf.text(pages[0])?);
    out.push((
        cover.contains(&squash(pdf_front::NAME)),
        "page 1 shows the name".into(),
    ));
    out.push((
        cover.contains(&squash(pdf_front::TAGLINE)),
        "page 1 shows the tagline".into(),
    ));
    out.push((
        cover.contains(&squash(&format!("Version {version}"))),
        format!("page 1 shows Version {version}"),
    ));
    let texts = pages
        .iter()
        .skip(1)
        .take(MAX_CONTENTS_PAGES + 1)
        .map(|p| pdf.text(*p).map(|t| squash(&t)))
        .collect::<Result<Vec<String>, String>>()?;
    let first = found.first().map_or(String::new(), |(_, t)| squash(t));
    let n = contents_len(&texts, &first);
    out.push((
        n <= MAX_CONTENTS_PAGES,
        format!("the contents take more than MAX_CONTENTS_PAGES = {MAX_CONTENTS_PAGES} pages"),
    ));
    let toc = texts[..n].concat();
    out.push((
        toc.starts_with("Contents"),
        "page 2 is the contents page".into(),
    ));
    let missing: Vec<&str> = found
        .iter()
        .map(|(_, t)| t.as_str())
        .filter(|t| !toc.contains(&squash(t)))
        .collect();
    out.push((
        missing.is_empty(),
        format!(
            "the contents pages list every chapter; missing {}",
            repr_list(&missing)
        ),
    ));
    let (mut internal, mut external) = (0, 0);
    for page in &pages[1..1 + n] {
        let (i, e) = pdf.links(*page)?;
        internal += i;
        external += e;
    }
    out.push((
        internal == found.len(),
        format!(
            "the contents pages have {internal} chapter links for {} chapters",
            found.len()
        ),
    ));
    out.push((
        external == 0,
        format!("the contents pages have {external} external links"),
    ));
    let marks: Vec<String> = pdf.outline()?.iter().map(|t| squash(t)).collect();
    out.push((
        marks.len() > found.len(),
        format!("outline has {} bookmarks", marks.len()),
    ));
    let absent: Vec<&str> = found
        .iter()
        .map(|(_, t)| t.as_str())
        .filter(|t| !marks.contains(&squash(t)))
        .collect();
    out.push((
        absent.is_empty(),
        format!(
            "every chapter is a bookmark; missing {}",
            repr_list(&absent)
        ),
    ));
    out.push((
        marks.iter().any(|m| m == "Contents"),
        "the contents page is a bookmark".into(),
    ));
    Ok(out)
}

/// Runs every rule against the built PDF. Input: the repo root (default ".").
/// Output: "FAIL:" lines and exit 1, or the counts and exit 0.
pub fn main(args: &[String]) -> Result<u8, String> {
    let root = Path::new(args.first().map_or(".", String::as_str));
    let out = root.join("website/build/html");
    let found = pdf_front::chapters(&read(&out.join("print.html"))?)?;
    let file = out.join("troupekit.pdf");
    let pdf = Pdf::new(&std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?)?;
    let bad: Vec<String> = rules(&pdf, &found, &pdf_front::version_of(root)?)?
        .into_iter()
        .filter(|(ok, _)| !ok)
        .map(|(_, m)| m)
        .collect();
    for m in &bad {
        println!("FAIL: {m}");
    }
    if !bad.is_empty() {
        return Ok(1);
    }
    println!(
        "pdf ok: {} pages, {} chapters linked, {} bookmarks",
        pdf.pages()?.len(),
        found.len(),
        pdf.outline()?.len()
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn sample() -> Vec<u8> {
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(b"BT /F1 12 Tf <00410042> Tj ET BT (x) Tj ET")
            .unwrap();
        let flate = z.finish().unwrap();
        let mut pdf = b"%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R /Outlines 8 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >> endobj\n\
4 0 obj << /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents [7 0 R] /Annots [11 0 R 12 0 R 13 0 R] >> endobj\n\
5 0 obj << /Type /Font /Subtype /Type0 /ToUnicode 10 0 R >> endobj\n\
6 0 obj << /Filter /FlateDecode >> stream\n"
            .to_vec();
        pdf.extend(flate);
        pdf.extend_from_slice(
            b"\nendstream endobj\n\
7 0 obj << >> stream\nBT /F1 12 Tf <0043> Tj ET\nendstream endobj\n\
8 0 obj << /Type /Outlines /First 9 0 R >> endobj\n\
9 0 obj << /Title (Cover \\(1\\)) /First 14 0 R /Next 15 0 R >> endobj\n\
14 0 obj << /Title <FEFF0043006F006E00740065006E00740073> >> endobj\n\
15 0 obj << /Title (Last) >> endobj\n\
10 0 obj << >> stream\n1 beginbfchar\n<0041> <0041>\nendbfchar\n1 beginbfrange\n<0042> <0043> <0062>\nendbfrange\nendstream endobj\n\
11 0 obj << /Subtype /Link /A << /S /GoTo /D (a) >> >> endobj\n\
12 0 obj << /Subtype /Link /A << /S /URI /URI (https://x) >> >> endobj\n\
13 0 obj << /Subtype /Widget >> endobj\n\
16 0 obj << /Type /ObjStm /N 1 /First 5 >> stream\n17 0 << /Type /Font >>\nendstream endobj\n",
        );
        pdf
    }

    #[test]
    fn parses_pages_outline_links_and_text_like_python() {
        let pdf = Pdf::new(&sample()).unwrap();
        let pages = pdf.pages().unwrap();
        assert_eq!(pages, vec![3, 4]);
        assert_eq!(
            pdf.outline().unwrap(),
            vec!["Cover (1)", "Contents", "Last"]
        );
        assert_eq!(pdf.links(3).unwrap(), (0, 0));
        assert_eq!(pdf.links(4).unwrap(), (1, 1));
        assert_eq!(pdf.text(3).unwrap(), "Ab\n\n");
        assert_eq!(pdf.text(4).unwrap(), "c\n");
        assert_eq!(pdf.get(17).unwrap(), b"<< /Type /Font >>\n");
        assert_eq!(
            pdf.key(pdf.get(3).unwrap(), "Resources").unwrap().unwrap(),
            b"<< /Font << /F1 5 0 R >> >>"
        );
        assert_eq!(pdf.key(pdf.get(3).unwrap(), "Res").unwrap(), None);
        let found = vec![("a".to_string(), "Ab".to_string())];
        assert_eq!(
            rules(&pdf, &found, "0.3.1").unwrap(),
            vec![(true, "PDF has 2 pages for 1 chapters".to_string())]
        );
        assert_eq!(Pdf::new(b"hello").err().unwrap(), "not a PDF");
    }

    #[test]
    fn strings_and_cmaps_match_python() {
        assert_eq!(squash("\u{fb01} x\u{a0}y\u{3000}z\u{1c}"), "fixyz");
        assert_eq!(pdf_string(b"(a\\101\\nb\\(\\))").unwrap(), "aA\nb()");
        assert_eq!(pdf_string(b"<FEFF00E9>").unwrap(), "\u{e9}");
        assert_eq!(pdf_string(b"<E9 41>").unwrap(), "\u{e9}A");
        let map = cmap(b"1 beginbfchar\n<0041> <0041>\nendbfchar\n1 beginbfrange\n<0042> <0043> <0062>\n<0050> <0051> [<0078> <D800>]\nendbfrange\n").unwrap();
        let mut rows: Vec<(u64, String)> = map.into_iter().collect();
        rows.sort();
        let want: Vec<(u64, String)> =
            [(65, "A"), (66, "b"), (67, "c"), (80, "x"), (81, "\u{fffd}")]
                .iter()
                .map(|(k, v)| (*k, v.to_string()))
                .collect();
        assert_eq!(rows, want);
        assert!(cmap(b"beginbfrange\n<0000> <FFFFFF> <0041>\nendbfrange").is_err());
    }

    #[test]
    fn contents_run_until_the_first_chapter_page_within_the_bound() {
        let page = |t: &str| t.to_string();
        let first = "Introduction";
        let two = [
            page("Contents Start Introduction"),
            page("Contributing"),
            page("Introduction Hello"),
        ];
        assert_eq!(contents_len(&two, first), 2);
        assert_eq!(contents_len(&two[..1], first), 1);
        assert_eq!(
            contents_len(&[page("Contents"), page("Introduction")], first),
            1
        );
        let long: Vec<String> = std::iter::once(page("Contents"))
            .chain(std::iter::repeat_n(page("more"), MAX_CONTENTS_PAGES + 3))
            .collect();
        assert_eq!(contents_len(&long, first), MAX_CONTENTS_PAGES + 1);
        assert_eq!(contents_len(&long, ""), 1);
    }

    #[test]
    fn title_token_skips_escaped_parens() {
        assert_eq!(title_token(b"/Title (a\\) b) /X"), Some(&b"(a\\) b)"[..]));
        assert_eq!(title_token(b"/Title <FE FF>"), Some(&b"<FE FF>"[..]));
        assert_eq!(title_token(b"/Titles"), None);
    }
}

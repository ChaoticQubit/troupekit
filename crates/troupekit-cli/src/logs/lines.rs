use std::io::{self, Read};

/// A name or an error in a record: 16 KiB of characters that each escape to
/// 6 bytes, the writer's `...[cut N bytes]` mark and the quotes.
const TEXT_BYTES_MAX: usize = 6 * (16 << 10) + 37;
/// One field: its 64 byte key, escaped, its value, a colon and a comma.
const FIELD_BYTES_MAX: usize = 6 * 64 + 2 + TEXT_BYTES_MAX + 2;
/// The longest line the log writes: its 32 fields, one name or error and
/// less than 512 bytes of everything else.
pub(super) const LINE_BYTES_MAX: usize = 32 * FIELD_BYTES_MAX + TEXT_BYTES_MAX + 512;
/// More than the values of any record; a line with more is not parsed, since
/// each value costs memory.
const VALUES_MAX: usize = 256;
const CHUNK_BYTES: usize = 64 << 10;
const TRACE_KEY: &str = "\"trace\":\"";
pub(super) const NO_TRACE: &str = "0000000000000000";

/// Splits a byte stream into lines, holding at most `LINE_BYTES_MAX` of an
/// unfinished one.
#[derive(Default)]
pub(super) struct Lines {
    pending: Vec<u8>,
    too_long: bool,
}

impl Lines {
    /// Reads `source` to its end and calls `line` for every finished line,
    /// with `None` for one over the limit.
    pub(super) fn read(
        &mut self,
        mut source: impl Read,
        mut line: impl FnMut(Option<&[u8]>) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut chunk = vec![0; CHUNK_BYTES];
        loop {
            let count = match source.read(&mut chunk) {
                Ok(0) => return Ok(()),
                Ok(count) => count,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            for piece in chunk[..count].split_inclusive(|&b| b == b'\n') {
                let done = piece.ends_with(b"\n");
                let body = &piece[..piece.len() - usize::from(done)];
                if self.too_long || self.pending.len() + body.len() > LINE_BYTES_MAX {
                    self.too_long = true;
                    self.pending.clear();
                } else {
                    self.pending.extend_from_slice(body);
                }
                if done {
                    line((!self.too_long).then_some(self.pending.as_slice()))?;
                    self.pending.clear();
                    self.too_long = false;
                }
                assert!(self.pending.len() <= LINE_BYTES_MAX);
            }
        }
    }
}

pub(super) fn trace_of(line: &str) -> Option<&str> {
    let (_, rest) = line.split_once(TRACE_KEY)?;
    let id = rest.get(..16)?;
    id.bytes().all(|b| b.is_ascii_hexdigit()).then_some(id)
}

/// Tells whether a line separates more than `VALUES_MAX` values, counting
/// the commas outside strings.
pub(super) fn too_many_values(line: &str) -> bool {
    let (mut inside, mut escaped, mut commas) = (false, false, 0usize);
    for byte in line.bytes() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if inside => escaped = true,
            b'"' => inside = !inside,
            b',' if !inside => commas += 1,
            _ => {}
        }
        if commas > VALUES_MAX {
            return true;
        }
    }
    false
}

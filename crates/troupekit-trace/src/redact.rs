use crate::value::{Value, cut_to};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// How many secrets a trace can learn from tracers entered inside it.
pub(crate) const LEARNED_MAX: usize = 64;
pub(crate) const FIELD_BYTES_MAX: usize = 16 * 1024;
pub(crate) const FIELDS_MAX: usize = 32;
pub(crate) const NAME_BYTES_MAX: usize = 64;
const REDACTED: &str = "[redacted]";
const DENIED_NAMES: [&str; 7] = [
    "authorization",
    "api_key",
    "apikey",
    "token",
    "secret",
    "password",
    "cookie",
];

/// A field value after redaction, ready for the JSON writer.
/// `Withheld` is user content written only as its byte count.
pub(crate) enum Clean {
    Str(String),
    Int(i64),
    UInt(u64),
    Float(f64),
    Bool(bool),
    Withheld(u64),
}

/// What redaction needs from the scope: secrets and the content flag.
pub(crate) struct Policy<'a> {
    pub(crate) secrets: &'a [String],
    pub(crate) content: bool,
}

/// The secrets a trace learned from tracers entered inside its outermost one.
/// A counter claims each slot, so it has one writer, and readers only `get`
/// it: nothing here waits, also in a forked child.
pub(crate) struct Learned {
    slots: Box<[OnceLock<String>]>,
    claimed: AtomicUsize,
    full: AtomicBool,
}

impl Learned {
    pub(crate) fn new() -> Learned {
        Learned {
            slots: (0..LEARNED_MAX).map(|_| OnceLock::new()).collect(),
            claimed: AtomicUsize::new(0),
            full: AtomicBool::new(false),
        }
    }

    /// Keeps `secret` unless a slot holds it already. Returns `true` for the
    /// first secret that finds no slot, and only for that one.
    pub(crate) fn add(&self, secret: &str) -> bool {
        assert!(!secret.is_empty(), "an empty secret would match everywhere");
        if self.full.load(Ordering::Relaxed) || self.iter().any(|known| known == secret) {
            return false;
        }
        let at = self.claimed.fetch_add(1, Ordering::Relaxed);
        let Some(slot) = self.slots.get(at) else {
            return !self.full.swap(true, Ordering::Relaxed);
        };
        let set = slot.set(secret.to_owned());
        assert!(set.is_ok(), "a claimed slot has one writer");
        false
    }

    /// The secrets set so far. A slot claimed and not yet set is passed over.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &str> {
        let claimed = self.claimed.load(Ordering::Relaxed);
        self.slots[..claimed.min(self.slots.len())]
            .iter()
            .filter_map(OnceLock::get)
            .map(String::as_str)
    }
}

/// Replaces every occurrence of every secret in `text` with `[redacted]`.
/// Matches are found in the original text and their union is replaced,
/// so overlapping secrets and the marker itself never leave a fragment.
///
/// # Panics
///
/// Panics when a secret is empty.
pub(crate) fn scrub(text: &str, secrets: &[String]) -> String {
    let (out, copied) = redact_before(text, &matches(text, secrets), text.len());
    assert_eq!(copied, text.len());
    out
}

/// Finds every secret in `text` and merges overlapping or touching
/// matches. Input: the text and non-empty secrets. Output: sorted,
/// disjoint byte ranges.
fn matches(text: &str, secrets: &[String]) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for secret in secrets {
        assert!(!secret.is_empty(), "an empty secret would match everywhere");
        let mut from = 0;
        while let Some(at) = text[from..].find(secret.as_str()) {
            let start = from + at;
            ranges.push((start, start + secret.len()));
            from = start + text[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Copies `text` up to byte `trust`, replacing each range that starts
/// before it with `[redacted]`; a range may carry the copy past `trust`.
/// Input: text, merged ranges, a char boundary. Output: the clean text
/// and how many bytes of `text` it covers.
fn redact_before(text: &str, ranges: &[(usize, usize)], trust: usize) -> (String, usize) {
    let mut out = String::with_capacity(trust.min(text.len()));
    let mut copied = 0;
    for &(start, end) in ranges.iter().take_while(|r| r.0 < trust) {
        assert!(copied <= start && end <= text.len());
        out.push_str(&text[copied..start]);
        out.push_str(REDACTED);
        copied = end;
    }
    if copied < trust {
        out.push_str(&text[copied..trust]);
        copied = trust;
    }
    (out, copied)
}

/// Scrubs and cuts one value while searching only as far into `text` as
/// the kept part needs, doubling the searched window until the clean text
/// fills the field limit, so a multi-MiB value costs about the limit per
/// secret. A secret that starts in the kept part is always redacted; the
/// cut count is the clean bytes dropped plus the raw bytes never searched.
/// Input: the text and secrets. Output: the clean text and cut flag.
pub(crate) fn scrub_cut(text: &str, secrets: &[String]) -> (String, bool) {
    let longest = secrets.iter().map(String::len).max().unwrap_or(0);
    let mut bound = FIELD_BYTES_MAX + longest;
    while bound < text.len() {
        let window = cut_to(text, bound);
        let trust = cut_to(window, window.len() - longest).len();
        let (out, copied) = redact_before(text, &matches(window, secrets), trust);
        if out.len() >= FIELD_BYTES_MAX && copied < text.len() {
            let kept = cut_to(&out, FIELD_BYTES_MAX);
            let removed = out.len() - kept.len() + text.len() - copied;
            assert!(removed > 0);
            return (format!("{kept}...[cut {removed} bytes]"), true);
        }
        bound = bound.saturating_mul(2);
    }
    cut(scrub(text, secrets))
}

/// Returns whether a field named `name` must never show a string value.
/// ASCII case-insensitive, and `-` counts as `_`, so `X-Api-Key` matches.
pub(crate) fn is_denied(name: &str) -> bool {
    let folded: String = name
        .chars()
        .map(|c| {
            if c == '-' {
                '_'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    assert_eq!(folded.len(), name.len());
    DENIED_NAMES.iter().any(|denied| folded.contains(denied))
}

/// Cuts `text` past 16 KiB at a char boundary and appends `...[cut N bytes]`.
/// Returns the text and whether it was cut.
pub(crate) fn cut(text: String) -> (String, bool) {
    if text.len() <= FIELD_BYTES_MAX {
        return (text, false);
    }
    let kept = cut_to(&text, FIELD_BYTES_MAX);
    let removed = text.len() - kept.len();
    assert!(removed > 0);
    (format!("{kept}...[cut {removed} bytes]"), true)
}

/// Returns a field name scrubbed and cut to 64 bytes.
pub(crate) fn name(raw: &str, secrets: &[String]) -> String {
    let scrubbed = scrub(raw, secrets);
    let clean = cut_to(&scrubbed, NAME_BYTES_MAX).to_owned();
    assert!(clean.len() <= NAME_BYTES_MAX);
    clean
}

/// Returns `name`, or when `taken` already holds it, the name cut to make
/// room for a `~N` suffix that no taken name has, so the JSON object never
/// repeats a member. `taken` holds at most `FIELDS_MAX` names; the result
/// is at most 64 bytes.
pub(crate) fn unique_name(name: String, taken: &[String]) -> String {
    assert!(taken.len() <= FIELDS_MAX);
    if !taken.contains(&name) {
        return name;
    }
    for n in 2..=FIELDS_MAX + 1 {
        let suffix = format!("~{n}");
        let candidate = format!("{}{suffix}", cut_to(&name, NAME_BYTES_MAX - suffix.len()));
        assert!(candidate.len() <= NAME_BYTES_MAX);
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!("at most {FIELDS_MAX} names are taken")
}

/// Redacts one field value in the fixed order: scrub secrets, deny by
/// field name, withhold content, then cut long strings.
/// Returns the clean value and whether it was cut.
pub(crate) fn value(name: &str, value: Value, policy: &Policy<'_>) -> (Clean, bool) {
    let text = match value {
        Value::Int(n) => return (Clean::Int(n), false),
        Value::UInt(n) => return (Clean::UInt(n), false),
        Value::Float(n) => return (Clean::Float(n), false),
        Value::Bool(b) => return (Clean::Bool(b), false),
        Value::Str(text) => text,
        Value::Content(text) if policy.content || is_denied(name) => text,
        Value::Content(text) => return (Clean::Withheld(text.len() as u64), false),
    };
    if is_denied(name) {
        return (Clean::Str(REDACTED.to_owned()), false);
    }
    let (text, was_cut) = scrub_cut(&text, policy.secrets);
    (Clean::Str(text), was_cut)
}

/// Returns `url` with only scheme, host, port and path: user info, query
/// and fragment are dropped. The text is first cleaned as URL parsers do
/// (C0 controls and spaces trimmed at both ends, tab, LF and CR removed),
/// then reduced until a further pass changes nothing, so no reading of
/// the result holds userinfo. A malformed authority, such as a password
/// cut by `/`, `?` or `#` before its `@`, becomes `[redacted]` with the
/// path dropped. Use it for every URL written to a trace.
///
/// # Examples
///
/// ```
/// use troupekit_trace::url_for_trace;
///
/// let clean = url_for_trace("https://user:pw@host:8080/p?q=1#f");
/// assert_eq!(clean, "https://host:8080/p");
/// ```
pub fn url_for_trace(url: &str) -> String {
    let mut out: String = url
        .trim_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    loop {
        let next = reduce_once(&out);
        assert!(next.len() <= out.len() + REDACTED.len());
        if next == out {
            break;
        }
        out = next;
    }
    assert_eq!(reduce_once(&out), out);
    assert!(!out.contains(['?', '#', '\t', '\n', '\r']));
    out
}

/// One reduction step of `url_for_trace` on cleaned text: drops query and
/// fragment, skips any run of `/` or `\\` before the authority, ends it at
/// `/` or `\\` and drops it through its last `@`.
fn reduce_once(url: &str) -> String {
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let url = &url[..end];
    let (scheme, rest) = split_scheme(url).unwrap_or(("", url));
    let after = rest.trim_start_matches(['/', '\\']);
    let lead = match scheme {
        "" => &rest[..rest.len() - after.len()],
        _ => "//",
    };
    let authority_end = after.find(['/', '\\']).unwrap_or(after.len());
    let (authority, path) = after.split_at(authority_end);
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let cut_userinfo = match port_of(host) {
        None => true,
        Some(port) => !port.is_empty() && path.contains('@'),
    };
    if cut_userinfo {
        return format!("{scheme}{lead}{REDACTED}");
    }
    format!("{scheme}{lead}{host}{path}")
}

/// Returns the port text of `host` when it reads as a host with an
/// optional port: a bracketed IPv6 literal or text without `:`, then at
/// most one `:` and digits (empty when there is no port). `None` means a
/// cut userinfo, such as `user:pa` from `user:pa?ss@host`.
/// Takes the authority after its last `@`.
fn port_of(host: &str) -> Option<&str> {
    let rest = match host.strip_prefix('[') {
        Some(inner) => inner.split_once(']')?.1,
        None => host.find(':').map_or("", |at| &host[at..]),
    };
    if rest.is_empty() {
        return Some("");
    }
    let port = rest.strip_prefix(':')?;
    port.bytes().all(|b| b.is_ascii_digit()).then_some(port)
}

/// Splits `url` into `scheme:` and the rest when it starts with a scheme
/// (a letter, then letters, digits, `+`, `-` or `.`) followed by `:` and
/// a `/` or `\\`; returns `None` for any other text.
fn split_scheme(url: &str) -> Option<(&str, &str)> {
    let colon = url.find(':')?;
    let name = &url[..colon];
    let valid = name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    let rest = &url[colon + 1..];
    let slashed = rest.starts_with(['/', '\\']);
    (valid && slashed).then(|| url.split_at(colon + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_secrets_are_redacted_against_the_original_text() {
        let secrets = [
            "abc".to_owned(),
            "abc-private".to_owned(),
            "c-pri".to_owned(),
        ];
        assert_eq!(scrub("x abc-private y", &secrets), "x [redacted] y");
        let shifted = ["bcd".to_owned(), "abc".to_owned()];
        assert_eq!(scrub("abcde", &shifted), "[redacted]e");
        let marker = ["key1".to_owned(), "dact".to_owned()];
        assert_eq!(scrub("key1 key1", &marker), "[redacted] [redacted]");
        assert_eq!(scrub("no match", &secrets), "no match");
    }

    fn clean_text(text: &str, secrets: &[String]) -> String {
        let policy = Policy {
            secrets,
            content: false,
        };
        match value("output", Value::from(text), &policy).0 {
            Clean::Str(text) => text,
            _ => unreachable!("a string field stays a string"),
        }
    }

    #[test]
    fn a_long_value_is_scrubbed_only_up_to_the_cut() {
        let secret = "s3cret-0123456789-abcdef".to_owned();
        let text = format!("{}{}", "x".repeat(FIELD_BYTES_MAX - 4), secret.repeat(1001));
        let clean = clean_text(&text, &[secret]);
        assert!(!clean.contains("s3cret"));
        assert!(
            clean.ends_with("[red...[cut 24006 bytes]"),
            "the writer scrubbed past the part it keeps: {}",
            &clean[clean.len() - 40..]
        );
    }

    #[test]
    fn secrets_that_shrink_the_value_never_leave_a_fragment() {
        let secret = "k".repeat(200);
        let text = format!("{secret}-").repeat(3000);
        let clean = clean_text(&text, &[secret]);
        assert!(!clean.contains("kk"), "a secret fragment was kept");
        assert!(clean.starts_with("[redacted]-[redacted]-"));
        assert!(clean.len() <= FIELD_BYTES_MAX + 32);
        let straddle = format!("{}{}", "x".repeat(FIELD_BYTES_MAX - 3), "pass-word-1");
        let clean = clean_text(&straddle, &["pass-word-1".to_owned()]);
        assert!(!clean.contains("pas"), "a secret across the cut was kept");
    }

    #[test]
    fn the_order_of_secrets_does_not_change_the_result() {
        for (secrets, text, clean) in [
            (
                ["key", "key-long"],
                "a key-long b key",
                "a [redacted] b [redacted]",
            ),
            (["abcd", "cdef"], "x abcdef y", "x [redacted] y"),
            (["inner", "an inner one"], "an inner one", "[redacted]"),
        ] {
            let mut secrets = secrets.map(str::to_owned);
            assert_eq!(scrub(text, &secrets), clean);
            secrets.reverse();
            assert_eq!(scrub(text, &secrets), clean);
        }
    }

    #[test]
    fn a_learned_secret_takes_one_slot_and_a_full_list_says_so_once() {
        let learned = Learned::new();
        for n in 0..LEARNED_MAX {
            assert!(!learned.add(&format!("key-{n}")));
            assert!(!learned.add("key-0"));
        }
        assert_eq!(learned.iter().count(), LEARNED_MAX);
        assert!(learned.add("one too many"));
        assert!(!learned.add("two too many"));
        assert!(learned.iter().all(|secret| secret.starts_with("key-")));
    }

    #[test]
    fn a_slot_claimed_and_not_set_hides_no_later_one() {
        let learned = Learned::new();
        learned.claimed.store(1, Ordering::Relaxed);
        assert!(!learned.add("after the gap"));
        assert_eq!(learned.iter().collect::<Vec<_>>(), ["after the gap"]);
    }

    #[test]
    #[should_panic(expected = "one writer")]
    fn a_slot_with_two_writers_is_a_bug() {
        let learned = Learned::new();
        learned.slots[0]
            .set("first".to_owned())
            .expect("an unused slot");
        learned.add("second");
    }

    #[test]
    #[should_panic(expected = "empty secret")]
    fn empty_secret_is_a_bug() {
        scrub("text", &[String::new()]);
    }

    #[test]
    fn numbers_under_denied_names_stay() {
        let policy = Policy {
            secrets: &[],
            content: false,
        };
        assert!(matches!(
            value("tokens", Value::UInt(5), &policy).0,
            Clean::UInt(5)
        ));
        assert!(
            matches!(value("tokens", Value::from("5"), &policy).0, Clean::Str(s) if s == REDACTED)
        );
    }
}

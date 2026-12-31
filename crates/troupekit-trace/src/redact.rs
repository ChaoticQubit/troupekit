use crate::value::{Value, cut_to};
use std::hash::{BuildHasher, RandomState};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// How many groups of secrets a trace can learn from tracers entered inside it.
pub(crate) const LEARNED_MAX: usize = 64;
/// A shorter secret is not learned: it could blank common text in every record.
const LEARNED_BYTES_MIN: usize = 8;
/// How often `claim` looks at a slot of its tag that is not filled yet.
const LEARNED_LOOKS_MAX: usize = 128;
pub(crate) const FIELD_BYTES_MAX: usize = 16 * 1024;
pub(crate) const FIELDS_MAX: usize = 32;
pub(crate) const NAME_BYTES_MAX: usize = 64;
const REDACTED: &str = "[redacted]";
const DENIED_NAMES: [&str; 21] = [
    "authorization",
    "apikey",
    "token",
    "secret",
    "password",
    "cookie",
    "passwd",
    "passphrase",
    "credential",
    "privatekey",
    "accesskey",
    "bearer",
    "jwt",
    "signature",
    "sessionkey",
    "pwd",
    "passcode",
    "connectionstring",
    "sshkey",
    "signingkey",
    "encryptionkey",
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
    pub(crate) secrets: &'a [&'a str],
    pub(crate) content: bool,
}

/// The secrets one entry brought, in the slot its tag claimed.
struct Group {
    /// The keyed hash of the group, 0 while the slot is free.
    tag: AtomicU64,
    secrets: OnceLock<Box<[String]>>,
}

/// The secrets a trace learned from tracers entered inside its outermost one,
/// a group for each entry. A compare and exchange of the tag claims a slot, so
/// it has one writer, and readers only `get` it: nothing here waits, also in a
/// forked child. Entries that bring the same group at once usually meet at one
/// slot; when its writer is late or was lost in a fork, another takes its own,
/// so a group can be in more than one slot.
pub(crate) struct Learned {
    slots: Box<[Group]>,
    keys: RandomState,
    used: AtomicBool,
    full: AtomicBool,
}

impl Learned {
    pub(crate) fn new() -> Learned {
        let free = || Group {
            tag: AtomicU64::new(0),
            secrets: OnceLock::new(),
        };
        Learned {
            slots: (0..LEARNED_MAX).map(|_| free()).collect(),
            keys: RandomState::new(),
            used: AtomicBool::new(false),
            full: AtomicBool::new(false),
        }
    }

    /// Keeps, as one group, the secrets of `brought` of at least 8 bytes that
    /// no slot holds yet. Returns `true` for the first group that finds no slot, and only then.
    pub(crate) fn add(&self, mut brought: Vec<&str>) -> bool {
        brought.retain(|secret| secret.len() >= LEARNED_BYTES_MIN);
        if brought.is_empty() || self.full.load(Ordering::Relaxed) {
            return false;
        }
        brought.sort_unstable();
        let mut held = vec![false; brought.len()];
        for known in self.iter() {
            if let Ok(at) = brought.binary_search(&known) {
                held[at] = true;
            }
        }
        let mut held = held.into_iter();
        brought.retain(|_| held.next() == Some(false));
        !brought.is_empty() && !self.claim(&brought) && !self.full.swap(true, Ordering::Relaxed)
    }

    /// Fills the first free slot from the one the hash of `group` names, or
    /// finds a slot already filled with it: `true` means `iter` gives the
    /// group. `false` when neither is there.
    fn claim(&self, group: &[&str]) -> bool {
        let tag = self.keys.hash_one(group).max(1);
        let start = (tag % LEARNED_MAX as u64) as usize;
        let owned: Box<[String]> = group.iter().map(|&secret| secret.to_owned()).collect();
        for step in 0..LEARNED_MAX {
            let slot = &self.slots[(start + step) % LEARNED_MAX];
            let claimed = slot
                .tag
                .compare_exchange(0, tag, Ordering::Relaxed, Ordering::Relaxed);
            match claimed {
                Ok(_) => {
                    self.used.store(true, Ordering::Relaxed);
                    let set = slot.secrets.set(owned);
                    assert!(set.is_ok(), "a claimed slot has one writer");
                    return true;
                }
                Err(found) if found == tag => {
                    if filled(slot).is_some_and(|kept| kept[..] == owned[..]) {
                        return true;
                    }
                }
                Err(_) => {}
            }
        }
        false
    }

    /// The secrets set so far. A slot claimed and not yet set is passed over.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &str> {
        let used = self.used.load(Ordering::Relaxed);
        let slots = if used { &self.slots[..] } else { &[] };
        slots
            .iter()
            .filter_map(|slot| slot.secrets.get())
            .flatten()
            .map(String::as_str)
    }
}

/// The secrets of a claimed slot, looked for at most `LEARNED_LOOKS_MAX`
/// times; `None` when its writer has not filled it by then. Never waits.
fn filled(slot: &Group) -> Option<&[String]> {
    for _ in 0..LEARNED_LOOKS_MAX {
        if let Some(kept) = slot.secrets.get() {
            return Some(kept);
        }
        std::hint::spin_loop();
    }
    None
}

/// Replaces every occurrence of every secret in `text` with `[redacted]`.
/// Matches are found in the original text and their union is replaced,
/// so overlapping secrets and the marker itself never leave a fragment.
///
/// # Panics
///
/// Panics when a secret is empty.
pub(crate) fn scrub(text: &str, secrets: &[&str]) -> String {
    let (out, copied) = redact_before(text, &matches(text, secrets), text.len());
    assert_eq!(copied, text.len());
    out
}

/// Finds every secret in `text` and merges overlapping or touching
/// matches. Input: the text and non-empty secrets. Output: sorted,
/// disjoint byte ranges.
fn matches(text: &str, secrets: &[&str]) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for secret in secrets {
        assert!(!secret.is_empty(), "an empty secret would match everywhere");
        if secret.len() > text.len() {
            continue;
        }
        let mut from = 0;
        while let Some(at) = text[from..].find(secret) {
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
pub(crate) fn scrub_cut(text: &str, secrets: &[&str]) -> (String, bool) {
    let longest = secrets.iter().map(|secret| secret.len()).max().unwrap_or(0);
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
/// ASCII case-insensitive, and `_` and `-` are skipped, so `X-Api-Key` and
/// `apiKey` match.
pub(crate) fn is_denied(name: &str) -> bool {
    let folded: String = name
        .chars()
        .filter(|c| !matches!(c, '_' | '-'))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    assert!(folded.len() <= name.len());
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
pub(crate) fn name(raw: &str, secrets: &[&str]) -> String {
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
/// then reduced until a further pass changes nothing. Where it is not clear
/// that the host is not a piece of userinfo, such as a password cut by `/`,
/// `\\`, `?` or `#` before its `@`, a percent-encoded or full-width marked
/// host, or a name without a dot (other than `localhost`) followed by an
/// `@`, the host and path become `[redacted]`. These are rules on the text,
/// not a proof that no secret is left: the path is otherwise kept as
/// written, so a secret or a second URL inside it stays.
/// Use it for every URL written to a trace.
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
/// `/` or `\\` and drops it through its last `@`. Text that may still hold
/// userinfo is replaced by `[redacted]`.
fn reduce_once(url: &str) -> String {
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let (url, dropped) = url.split_at(end);
    let (scheme, rest) = split_scheme(url).unwrap_or(("", url));
    let after = rest.trim_start_matches(['/', '\\']);
    let slashes = rest.len() - after.len();
    let lead = match scheme {
        "" => &rest[..slashes],
        _ => "//",
    };
    let authority_end = after.find(['/', '\\']).unwrap_or(after.len());
    let (authority, path) = after.split_at(authority_end);
    let userinfo_end = authority.rsplit_once('@');
    let host = userinfo_end.map_or(authority, |(_, host)| host);
    if userinfo_end.is_some() && slashes < 2 && !scheme.is_empty() && !is_web(scheme) {
        return REDACTED.to_owned();
    }
    let relative = scheme.is_empty() && slashes == 1;
    if may_hold_userinfo(authority, relative, path, dropped) {
        return format!("{scheme}{lead}{REDACTED}");
    }
    format!("{scheme}{lead}{host}{path}")
}

/// Whether `scheme`, with its `:`, is one whose URLs have an authority
/// however many slashes follow.
fn is_web(scheme: &str) -> bool {
    ["http:", "https:", "ws:", "wss:", "ftp:", "file:"]
        .iter()
        .any(|web| scheme.eq_ignore_ascii_case(web))
}

/// Whether the host of `authority` may be a piece of userinfo: it is
/// percent-encoded or full-width marked or has no readable port, or an `@`
/// comes later. In the path it counts after a port or a bare name, or when
/// the path starts with `\\`. In the query or fragment it counts after a
/// bare name or an empty port, or when the authority has a colon and no
/// path. A `relative` path has no host, so its first segment counts as
/// percent-encoded only when it holds `%40`.
fn may_hold_userinfo(authority: &str, relative: bool, path: &str, dropped: &str) -> bool {
    let (userinfo, host) = authority.rsplit_once('@').unwrap_or(("", authority));
    if host.contains(['\u{ff20}', '\u{ff1a}']) {
        return true;
    }
    let Some(port) = port_of(host) else {
        return true;
    };
    let encoded = host.contains(if relative { "%40" } else { "%" });
    if encoded && !host.starts_with('[') {
        return true;
    }
    let has_at = |text: &str| text.contains('@') || text.contains("%40");
    let colon = !port.is_empty() || host.ends_with(':');
    let name = host.split(':').next().unwrap_or(host);
    let bare = !relative
        && !host.starts_with('[')
        && !name.contains('.')
        && !name.eq_ignore_ascii_case("localhost");
    let cut_short = path.is_empty() && (colon || userinfo.contains(':'));
    (has_at(path) && (colon || bare || path.starts_with('\\')))
        || (has_at(dropped) && (bare || host.ends_with(':') || cut_short))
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
    use std::sync::Barrier;

    #[test]
    fn overlapping_secrets_are_redacted_against_the_original_text() {
        let secrets = ["abc", "abc-private", "c-pri"];
        assert_eq!(scrub("x abc-private y", &secrets), "x [redacted] y");
        let shifted = ["bcd", "abc"];
        assert_eq!(scrub("abcde", &shifted), "[redacted]e");
        let marker = ["key1", "dact"];
        assert_eq!(scrub("key1 key1", &marker), "[redacted] [redacted]");
        assert_eq!(scrub("no match", &secrets), "no match");
    }

    fn clean_text(text: &str, secrets: &[&str]) -> String {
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
        let clean = clean_text(&text, &[&secret]);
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
        let clean = clean_text(&text, &[&secret]);
        assert!(!clean.contains("kk"), "a secret fragment was kept");
        assert!(clean.starts_with("[redacted]-[redacted]-"));
        assert!(clean.len() <= FIELD_BYTES_MAX + 32);
        let straddle = format!("{}{}", "x".repeat(FIELD_BYTES_MAX - 3), "pass-word-1");
        let clean = clean_text(&straddle, &["pass-word-1"]);
        assert!(!clean.contains("pas"), "a secret across the cut was kept");
    }

    fn edge_clean(start: usize, out_before: usize, secret: &str) -> String {
        let long = "k".repeat(200);
        let per = long.len() - REDACTED.len();
        let saved = start - out_before;
        let copies = (saved - 1) / per;
        let short = "q".repeat(REDACTED.len() + saved - copies * per);
        let prefix = format!("{short}-{}", format!("{long}-").repeat(copies));
        let text = format!(
            "{prefix}{}{secret}{}",
            "x".repeat(start - prefix.len()),
            "y".repeat(FIELD_BYTES_MAX)
        );
        clean_text(&text, &[&short, &long, secret])
    }

    #[test]
    fn a_secret_across_the_edge_of_the_trusted_window_leaves_no_fragment() {
        let secret = "pass-word-1";
        let longest = 200;
        let window_end = 2 * (FIELD_BYTES_MAX + longest);
        for inside in 1..=3 {
            let clean = edge_clean(window_end - inside, FIELD_BYTES_MAX - inside, secret);
            assert!(
                !clean.contains(&secret[..inside]),
                "fragment kept {inside} bytes inside the window end"
            );
            assert!(clean.contains("...[cut"), "not cut at -{inside}");
        }
        let trust = window_end - longest;
        for before in 1..=3 {
            let clean = edge_clean(trust - before, FIELD_BYTES_MAX - 3, secret);
            assert!(!clean.contains("pas"), "fragment kept at trust -{before}");
            assert!(!clean.contains("word"), "fragment kept at trust -{before}");
        }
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
            let mut secrets = secrets;
            assert_eq!(scrub(text, &secrets), clean);
            secrets.reverse();
            assert_eq!(scrub(text, &secrets), clean);
        }
    }

    /// Claims the slot the hash of `group` names and never fills it, as a fork
    /// between the claim and the fill leaves it in the child.
    fn leave_unfilled(learned: &Learned, group: &str) {
        let tag = learned.keys.hash_one([group].as_slice()).max(1);
        let slot = &learned.slots[(tag % LEARNED_MAX as u64) as usize];
        slot.tag.store(tag, Ordering::Relaxed);
    }

    #[test]
    fn a_group_behind_an_unfilled_slot_takes_its_own_and_later_ones_fit() {
        let learned = Learned::new();
        leave_unfilled(&learned, "claimed-key");
        assert!(!learned.add(vec!["claimed-key"]));
        assert!(learned.iter().any(|secret| secret == "claimed-key"));
        let later: Vec<String> = (2..LEARNED_MAX)
            .map(|n| format!("later-key-{n:02}"))
            .collect();
        for secret in &later {
            assert!(!learned.add(vec![secret]));
        }
        assert_eq!(learned.iter().count(), LEARNED_MAX - 1);
        assert!(
            later
                .iter()
                .all(|key| learned.iter().any(|kept| kept == key))
        );
    }

    #[test]
    fn an_unfilled_slot_and_no_free_one_counts_as_not_learned() {
        let learned = Learned::new();
        leave_unfilled(&learned, "claimed-key");
        let others: Vec<String> = (1..LEARNED_MAX)
            .map(|n| format!("other-key-{n:02}"))
            .collect();
        for secret in &others {
            assert!(!learned.add(vec![secret]));
        }
        assert!(learned.add(vec!["claimed-key"]));
        assert!(!learned.add(vec!["claimed-key"]));
        assert!(learned.iter().all(|secret| secret != "claimed-key"));
    }

    #[test]
    fn threads_that_bring_one_group_at_once_all_find_it_after_their_add() {
        const THREADS: usize = 16;
        for round in 0..500 {
            let learned = Learned::new();
            let start = Barrier::new(THREADS);
            std::thread::scope(|threads| {
                for _ in 0..THREADS {
                    threads.spawn(|| {
                        start.wait();
                        assert!(!learned.add(vec!["raced-key"]));
                        let found = learned.iter().any(|secret| secret == "raced-key");
                        assert!(found, "not readable after add, round {round}");
                    });
                }
            });
            let used = learned
                .slots
                .iter()
                .filter(|slot| slot.secrets.get().is_some())
                .count();
            assert!((1..=THREADS).contains(&used), "round {round}: {used}");
        }
    }

    #[test]
    fn a_group_in_two_slots_is_redacted_once_and_still_held() {
        let learned = Learned::new();
        for slot in &learned.slots[..2] {
            slot.tag.store(1, Ordering::Relaxed);
            let twice: Box<[String]> = Box::new(["twice-key".to_owned()]);
            slot.secrets.set(twice).expect("an unused slot");
        }
        learned.used.store(true, Ordering::Relaxed);
        assert!(!learned.add(vec!["twice-key"]));
        let kept: Vec<&str> = learned.iter().collect();
        assert_eq!(kept, ["twice-key", "twice-key"]);
        assert_eq!(scrub("a twice-key b", &kept), "a [redacted] b");
    }

    #[test]
    fn a_group_takes_one_slot_and_a_full_list_says_so_once() {
        let learned = Learned::new();
        let keys: Vec<String> = (0..LEARNED_MAX).map(|n| format!("key-{n:06}")).collect();
        for key in &keys {
            assert!(!learned.add(vec![key]));
            assert!(!learned.add(vec![&keys[0]]));
        }
        assert_eq!(learned.iter().count(), LEARNED_MAX);
        assert!(learned.add(vec!["one-too-many"]));
        assert!(!learned.add(vec!["two-too-many"]));
        assert!(learned.iter().all(|secret| secret.starts_with("key-")));
    }

    #[test]
    fn a_group_whose_hash_another_group_holds_takes_the_next_slot() {
        let learned = Learned::new();
        let tag = learned.keys.hash_one(["second-key"].as_slice()).max(1);
        let held = &learned.slots[(tag % LEARNED_MAX as u64) as usize];
        held.tag.store(tag, Ordering::Relaxed);
        let first: Box<[String]> = Box::new(["first-key".to_owned()]);
        held.secrets.set(first).expect("an unused slot");
        assert!(!learned.add(vec!["second-key"]));
        let mut kept: Vec<&str> = learned.iter().collect();
        kept.sort_unstable();
        assert_eq!(kept, ["first-key", "second-key"]);
    }

    #[test]
    #[should_panic(expected = "one writer")]
    fn a_slot_with_two_writers_is_a_bug() {
        let learned = Learned::new();
        for slot in &learned.slots {
            slot.secrets.set(Box::default()).expect("an unused slot");
        }
        learned.add(vec!["second-key"]);
    }

    #[test]
    #[should_panic(expected = "empty secret")]
    fn empty_secret_is_a_bug() {
        scrub("text", &[""]);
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

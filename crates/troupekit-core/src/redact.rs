use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::net::{Ipv4Addr, Ipv6Addr};

/// Compiled size cap of one regex, so a developer pattern cannot make the
/// redactor allocate without bound.
const PATTERN_BYTES_MAX: usize = 1 << 20;

/// A built-in kind of personal data the redactor finds without help:
/// email addresses, payment card numbers that pass the Luhn check, phone
/// numbers, IPv4 and IPv6 addresses, IBANs that pass the mod-97 check, and
/// the names the developer lists. Serializes in snake case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Email,
    Card,
    Phone,
    Ip,
    Iban,
    Names,
}

impl Kind {
    /// The word `{kind}` becomes in the replacement for this kind.
    /// Output: the word.
    fn label(self) -> &'static str {
        match self {
            Kind::Email => "email",
            Kind::Card => "card",
            Kind::Phone => "phone",
            Kind::Ip => "ip",
            Kind::Iban => "iban",
            Kind::Names => "name",
        }
    }
}

/// A developer pattern: a `name` used in the replacement and a `regex`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pattern {
    pub name: String,
    pub regex: String,
}

/// What to redact, as written in a `[record.redact]` table or built in code.
/// `kinds` are the built-in finders, `names` the names `Kind::Names`
/// matches as whole words in any case, `fields` JSON pointers (`/a/b`) or
/// bare keys matched at any depth whose whole value is replaced,
/// `patterns` the developer's own regexes and `replace` the replacement,
/// where `{kind}` becomes the kind, pattern name or `field`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedactConfig {
    #[serde(default)]
    pub kinds: Vec<Kind>,
    #[serde(default)]
    pub names: Vec<String>,
    #[serde(default)]
    pub fields: Vec<String>,
    #[serde(default, rename = "pattern")]
    pub patterns: Vec<Pattern>,
    #[serde(default = "default_replace")]
    pub replace: String,
}

impl Default for RedactConfig {
    fn default() -> Self {
        Self {
            kinds: Vec::new(),
            names: Vec::new(),
            fields: Vec::new(),
            patterns: Vec::new(),
            replace: default_replace(),
        }
    }
}

fn default_replace() -> String {
    "[{kind}]".into()
}

/// Why a redaction config cannot be built. Each variant names the part
/// of the config that is wrong, so `build` can point at the setting.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RedactError {
    #[error("redact pattern `{name}` is not a valid regex: {reason}")]
    BadPattern { name: String, reason: String },
    #[error("redact pattern needs a name")]
    UnnamedPattern,
    #[error("redact field `{0}` is empty or a pointer with an empty segment")]
    BadField(String),
    #[error("redact names list holds an empty name")]
    EmptyName,
    #[error("`names` is set but the `names` kind is not enabled")]
    NamesWithoutKind,
    #[error("the `names` kind is enabled but the `names` list is empty")]
    KindWithoutNames,
}

/// One compiled text finder: its regex, the word for the replacement and
/// an optional check a match must pass.
#[derive(Debug, Clone)]
struct Finder {
    regex: Regex,
    label: String,
    check: fn(&str) -> bool,
}

/// A compiled redaction config. Build it once with `new`; `text` and
/// `value` then replace every finding before anything is stored.
#[derive(Debug, Clone)]
pub struct Redactor {
    finders: Vec<Finder>,
    pointers: Vec<String>,
    keys: Vec<String>,
    replace: String,
}

fn compile(source: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(source)
        .size_limit(PATTERN_BYTES_MAX)
        .dfa_size_limit(PATTERN_BYTES_MAX)
        .build()
}

fn built_in(source: &str) -> Regex {
    compile(source).expect("built-in redact regexes compile")
}

fn always(_: &str) -> bool {
    true
}

/// Whether the digits of `found` pass the Luhn check, the checksum every
/// payment card number carries. Input: the match. Output: true when valid.
fn luhn(found: &str) -> bool {
    let digits: Vec<u32> = found.chars().filter_map(|c| c.to_digit(10)).collect();
    if !(13..=19).contains(&digits.len()) {
        return false;
    }
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| {
            if i % 2 == 1 {
                if d * 2 > 9 {
                    d * 2 - 9
                } else {
                    d * 2
                }
            } else {
                d
            }
        })
        .sum();
    sum % 10 == 0
}

/// Whether `found` is an IBAN whose check digits pass mod 97.
/// Input: the match, spaces allowed. Output: true when valid.
fn iban(found: &str) -> bool {
    let compact: String = found.chars().filter(|c| !c.is_whitespace()).collect();
    if !(15..=34).contains(&compact.len()) {
        return false;
    }
    let (head, tail) = compact.split_at(4);
    let mut rem: u32 = 0;
    for c in tail.chars().chain(head.chars()) {
        let Some(v) = c.to_digit(36) else {
            return false;
        };
        for d in v.to_string().chars() {
            rem = (rem * 10 + d.to_digit(10).expect("decimal digit")) % 97;
        }
    }
    rem == 1
}

fn ipv4(found: &str) -> bool {
    found.parse::<Ipv4Addr>().is_ok()
}

/// Whether `found` is an IPv6 address with at least three written groups,
/// so code paths such as `std::fmt` (which holds `d::f`) are kept.
/// Input: the match. Output: true when it is an address.
fn ipv6(found: &str) -> bool {
    found.split(':').filter(|g| !g.is_empty()).count() >= 3 && found.parse::<Ipv6Addr>().is_ok()
}

/// Redacts the longest run of whole tokens in `span` that passes
/// `check`, then the rest after it. A greedy match can take a neighbour
/// such as an expiry date or a reference number, which makes the whole
/// span fail its check; trying shorter runs cut at spaces and dashes
/// still finds the card or IBAN inside. Output: borrowed when kept.
fn redact_span<'a>(span: &'a str, check: fn(&str) -> bool, marker: &str) -> Cow<'a, str> {
    if check(span) {
        return Cow::Owned(marker.to_string());
    }
    let tokens: Vec<(usize, usize)> = span
        .split([' ', '-'])
        .scan(0, |at, t| {
            let start = *at;
            *at += t.len() + 1;
            Some((start, start + t.len()))
        })
        .filter(|(s, e)| s < e)
        .collect();
    assert!(
        tokens.len() <= span.len(),
        "tokens are disjoint and non-empty"
    );
    for len in (1..tokens.len()).rev() {
        for i in 0..=tokens.len() - len {
            let (start, end) = (tokens[i].0, tokens[i + len - 1].1);
            if check(&span[start..end]) {
                let rest = redact_span(&span[end..], check, marker);
                return Cow::Owned(format!("{}{marker}{rest}", &span[..start]));
            }
        }
    }
    Cow::Borrowed(span)
}

impl Redactor {
    /// Compiles `config`. Returns `RedactError` for an invalid or unnamed
    /// pattern, an empty field or name, or names without the names kind.
    pub fn new(config: &RedactConfig) -> Result<Self, RedactError> {
        let mut finders = Vec::new();
        let mut add = |source: &str, label: &str, check: fn(&str) -> bool| {
            finders.push(Finder {
                regex: built_in(source),
                label: label.into(),
                check,
            });
        };
        let has = |k: Kind| config.kinds.contains(&k);
        if has(Kind::Email) {
            add(
                r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}",
                Kind::Email.label(),
                always,
            );
        }
        if has(Kind::Iban) {
            add(
                r"\b[A-Z]{2}[0-9]{2}(?: ?[A-Z0-9]){11,30}\b",
                Kind::Iban.label(),
                iban,
            );
        }
        if has(Kind::Card) {
            add(r"\b[0-9](?:[ -]?[0-9]){12,18}\b", Kind::Card.label(), luhn);
        }
        if has(Kind::Ip) {
            add(r"\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}\b", Kind::Ip.label(), ipv4);
            add(
                r"(?:[0-9A-Fa-f]{0,4}:){2,7}[0-9A-Fa-f]{0,4}",
                Kind::Ip.label(),
                ipv6,
            );
        }
        if has(Kind::Phone) {
            add(r"\+[1-9][0-9]{6,14}\b", Kind::Phone.label(), always);
            add(
                r"\(?\b[0-9]{3}\)?[ .-][0-9]{3}[ .-][0-9]{4}\b",
                Kind::Phone.label(),
                always,
            );
        }
        if has(Kind::Names) && config.names.is_empty() {
            return Err(RedactError::KindWithoutNames);
        }
        if !config.names.is_empty() {
            if !has(Kind::Names) {
                return Err(RedactError::NamesWithoutKind);
            }
            if config.names.iter().any(|n| n.trim().is_empty()) {
                return Err(RedactError::EmptyName);
            }
            let alternatives: Vec<String> = config
                .names
                .iter()
                .map(|n| regex::escape(n.trim()))
                .collect();
            let source = format!(r"(?i)\b(?:{})\b", alternatives.join("|"));
            let regex = compile(&source).map_err(|e| RedactError::BadPattern {
                name: "names".into(),
                reason: e.to_string(),
            })?;
            finders.push(Finder {
                regex,
                label: Kind::Names.label().into(),
                check: always,
            });
        }
        for p in &config.patterns {
            if p.name.trim().is_empty() {
                return Err(RedactError::UnnamedPattern);
            }
            let regex = compile(&p.regex).map_err(|e| RedactError::BadPattern {
                name: p.name.clone(),
                reason: e.to_string(),
            })?;
            finders.push(Finder {
                regex,
                label: p.name.clone(),
                check: always,
            });
        }
        let mut pointers = Vec::new();
        let mut keys = Vec::new();
        for f in &config.fields {
            if f.is_empty() || (f.starts_with('/') && f[1..].split('/').any(str::is_empty)) {
                return Err(RedactError::BadField(f.clone()));
            }
            if f.starts_with('/') {
                pointers.push(f.clone());
            } else {
                keys.push(f.clone());
            }
        }
        Ok(Self {
            finders,
            pointers,
            keys,
            replace: config.replace.clone(),
        })
    }

    /// The replacement for a finding of `label`. Output: the text.
    fn marker(&self, label: &str) -> String {
        self.replace.replace("{kind}", label)
    }

    /// Replaces every finding in `text`. Output: the text, borrowed when
    /// nothing was found, so `matches!(out, Cow::Borrowed(_))` means clean.
    pub fn text<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut out = Cow::Borrowed(text);
        for f in &self.finders {
            let marker = self.marker(&f.label);
            let mut next = String::new();
            let mut last = 0;
            let mut changed = false;
            for m in f.regex.find_iter(&out) {
                let redacted = redact_span(m.as_str(), f.check, &marker);
                if let Cow::Owned(r) = redacted {
                    next.push_str(&out[last..m.start()]);
                    next.push_str(&r);
                    last = m.end();
                    changed = true;
                }
            }
            if changed {
                next.push_str(&out[last..]);
                out = Cow::Owned(next);
            }
        }
        out
    }

    /// Replaces every finding in `value`: whole values of the configured
    /// fields, then findings inside every string. Object keys are kept.
    /// Output: the redacted value and whether anything changed.
    pub fn value(&self, value: &Value) -> (Value, bool) {
        let mut out = value.clone();
        let mut changed = false;
        let field = Value::String(self.marker("field"));
        for p in &self.pointers {
            if let Some(slot) = out.pointer_mut(p) {
                if *slot != field {
                    *slot = field.clone();
                    changed = true;
                }
            }
        }
        self.walk(&mut out, &field, &mut changed);
        (out, changed)
    }

    /// Replaces findings inside every string of `value` without the
    /// field rules, for vendor blocks whose keys are not the developer's.
    /// Output: the redacted value and whether anything changed.
    pub fn strings(&self, value: &Value) -> (Value, bool) {
        let mut out = value.clone();
        let mut changed = false;
        self.walk_strings(&mut out, &mut changed);
        (out, changed)
    }

    fn walk_strings(&self, value: &mut Value, changed: &mut bool) {
        match value {
            Value::String(s) => {
                if let Cow::Owned(r) = self.text(s) {
                    *s = r;
                    *changed = true;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|v| self.walk_strings(v, changed)),
            Value::Object(map) => map.values_mut().for_each(|v| self.walk_strings(v, changed)),
            _ => {}
        }
    }

    fn walk(&self, value: &mut Value, field: &Value, changed: &mut bool) {
        match value {
            Value::String(s) => {
                if let Cow::Owned(r) = self.text(s) {
                    *s = r;
                    *changed = true;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|v| self.walk(v, field, changed)),
            Value::Object(map) => {
                for (k, v) in map.iter_mut() {
                    if self.keys.iter().any(|key| key == k) {
                        if v != field {
                            *v = field.clone();
                            *changed = true;
                        }
                    } else {
                        self.walk(v, field, changed);
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn all() -> Redactor {
        Redactor::new(&RedactConfig {
            kinds: vec![
                Kind::Email,
                Kind::Card,
                Kind::Phone,
                Kind::Ip,
                Kind::Iban,
                Kind::Names,
            ],
            names: vec!["Ada Lovelace".into()],
            fields: vec!["/customer/ssn".into(), "password".into()],
            patterns: vec![Pattern {
                name: "order_id".into(),
                regex: "ORD-[0-9]{8}".into(),
            }],
            ..RedactConfig::default()
        })
        .unwrap()
    }

    #[test]
    fn each_built_in_kind_is_replaced() {
        let r = all();
        let cases = [
            ("mail ada@example.co.uk now", "mail [email] now"),
            ("card 4111 1111 1111 1111 ok", "card [card] ok"),
            ("call +14155550123 today", "call [phone] today"),
            ("call (415) 555-0123 today", "call [phone] today"),
            ("from 192.168.10.4 port", "from [ip] port"),
            ("from 2001:db8::1 port", "from [ip] port"),
            ("pay GB82 WEST 1234 5698 7654 32 now", "pay [iban] now"),
            ("ask ADA LOVELACE first", "ask [name] first"),
            ("order ORD-12345678 shipped", "order [order_id] shipped"),
        ];
        for (input, want) in cases {
            assert_eq!(r.text(input), want, "{input}");
        }
    }

    #[test]
    fn numbers_that_fail_their_checks_are_kept() {
        let r = all();
        for kept in [
            "order 4111 1111 1111 1112",
            "ref GB82 WEST 1234 5698 7654 33",
            "at 10:30:45",
            "v 999.1.1.1",
            "use std::fmt::Display",
        ] {
            assert_eq!(r.text(kept), kept);
            assert!(matches!(r.text(kept), Cow::Borrowed(_)), "{kept}");
        }
    }

    #[test]
    fn a_card_or_iban_next_to_other_tokens_is_still_replaced() {
        let r = all();
        let cases = [
            ("4111-1111-1111-1111 12/27", "[card] 12/27"),
            ("4111111111111111 123", "[card] 123"),
            ("ref 12 4111 1111 1111 1111", "ref 12 [card]"),
            ("GB82WEST12345698765432 BIC NWBKGB2L", "[iban] BIC NWBKGB2L"),
            (
                "GB82 WEST 1234 5698 7654 32 2024-01-01",
                "[iban] 2024-01-01",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(r.text(input), want, "{input}");
        }
    }

    #[test]
    fn names_match_whole_words_only() {
        let r = all();
        assert_eq!(r.text("Ada Lovelaces"), "Ada Lovelaces");
        assert_eq!(r.text("ada lovelace."), "[name].");
    }

    #[test]
    fn fields_replace_whole_values_by_pointer_or_key_at_any_depth() {
        let r = all();
        let v = json!({"customer": {"ssn": 123, "note": "mail ada@example.com"}, "rows": [{"password": {"a": 1}}]});
        let (out, changed) = r.value(&v);
        assert!(changed);
        assert_eq!(
            out,
            json!({"customer": {"ssn": "[field]", "note": "mail [email]"}, "rows": [{"password": "[field]"}]})
        );
        let (same, changed) = r.value(&out);
        assert!(!changed);
        assert_eq!(same, out);
    }

    #[test]
    fn bad_configs_name_what_is_wrong() {
        let bad = |c: RedactConfig| Redactor::new(&c).unwrap_err();
        let err = bad(RedactConfig {
            patterns: vec![Pattern {
                name: "order_id".into(),
                regex: "ORD-(".into(),
            }],
            ..RedactConfig::default()
        });
        assert!(
            matches!(&err, RedactError::BadPattern { name, .. } if name == "order_id"),
            "{err}"
        );
        assert_eq!(
            bad(RedactConfig {
                fields: vec!["/a//b".into()],
                ..RedactConfig::default()
            }),
            RedactError::BadField("/a//b".into())
        );
        assert_eq!(
            bad(RedactConfig {
                kinds: vec![Kind::Names],
                ..RedactConfig::default()
            }),
            RedactError::KindWithoutNames
        );
        assert_eq!(
            bad(RedactConfig {
                names: vec!["Ada".into()],
                ..RedactConfig::default()
            }),
            RedactError::NamesWithoutKind
        );
        assert_eq!(
            bad(RedactConfig {
                patterns: vec![Pattern {
                    name: " ".into(),
                    regex: "x".into()
                }],
                ..RedactConfig::default()
            }),
            RedactError::UnnamedPattern
        );
    }

    #[test]
    fn config_reads_from_toml_shaped_json_and_refuses_unknown_keys() {
        let c: RedactConfig = serde_json::from_value(
            json!({"kinds": ["email"], "pattern": [{"name": "x", "regex": "y"}]}),
        )
        .unwrap();
        assert_eq!(c.replace, "[{kind}]");
        assert_eq!(c.patterns.len(), 1);
        assert!(serde_json::from_value::<RedactConfig>(json!({"kindz": ["email"]})).is_err());
    }
}

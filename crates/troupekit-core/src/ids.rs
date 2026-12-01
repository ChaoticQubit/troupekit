use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// The largest millisecond timestamp a v7 id holds: 48 bits.
const MAX_MS: u64 = (1 << 48) - 1;

/// The sequence bits that order ids made in one millisecond: 12 in the
/// version-7 `rand_a` field and the top 30 of `rand_b`.
const SEQ_BITS: u32 = 42;

/// A fresh millisecond starts its sequence below this, so at least
/// 2^41 more ids fit in that millisecond before the clock part moves on.
const SEQ_SEED_MAX: u64 = 1 << (SEQ_BITS - 1);

/// The last millisecond and sequence `RunId::new` used in this process.
static LAST: Mutex<(u64, u64)> = Mutex::new((0, 0));

/// Identifier of one workflow run: 16 bytes in the UUID layout.
/// `new` makes a version 7 id, so ids sort by creation time as values and
/// as text; `derived` makes a stable version 8 id. Displays, parses and
/// serializes as the lowercase hyphenated text 0.4 wrote, so stored ids
/// keep working.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RunId([u8; 16]);

/// Why text is not a run id. Never holds the refused text, since a caller
/// may pass anything there.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not a run id: expected 32 hex digits as 8-4-4-4-12 with hyphens")]
pub struct ParseRunIdError(());

impl RunId {
    /// Creates a new version 7 run id from the current time and the OS
    /// random source. Ids made later in the same process sort after
    /// earlier ones, across threads and when the clock steps back.
    /// Panics when the OS random source fails. Returns the new id.
    pub fn new() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(MAX_MS))
            .min(MAX_MS);
        let mut noise = [0u8; 16];
        getrandom::fill(&mut noise).expect("the OS random source works");
        let noise = u128::from_be_bytes(noise);
        let low = (noise & u128::from(u32::MAX)) as u32;
        let seed = ((noise >> 64) as u64) % SEQ_SEED_MAX;
        let (ms, seq) = {
            let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
            let next = if now > last.0 {
                (now, seed)
            } else if last.1 + 1 < (1 << SEQ_BITS) {
                (last.0, last.1 + 1)
            } else {
                (last.0 + 1, seed)
            };
            assert!(next > *last, "run ids strictly increase");
            assert!(next.0 <= MAX_MS, "the clock part fits 48 bits");
            *last = next;
            next
        };
        let value = (u128::from(ms) << 80)
            | (0x7 << 76)
            | (u128::from(seq >> 30) << 64)
            | (0b10 << 62)
            | (u128::from(seq & ((1 << 30) - 1)) << 32)
            | u128::from(low);
        let id = Self(value.to_be_bytes());
        assert_eq!(id.version(), 7, "new ids are version 7");
        id
    }

    /// Derives a stable id from run `parent` and `key`, such as a member
    /// run from its caller's run and the call's idempotency key. Equal
    /// inputs give equal ids, the same as in 0.4. Hashes with 128-bit
    /// FNV-1a and sets the version 8 and variant bits. Returns the id.
    pub fn derived(parent: RunId, key: &str) -> Self {
        const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
        const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
        let mut hash = OFFSET;
        for byte in parent.0.iter().chain(key.as_bytes()) {
            hash ^= u128::from(*byte);
            hash = hash.wrapping_mul(PRIME);
        }
        let mut bytes = hash.to_be_bytes();
        bytes[6] = (bytes[6] & 0x0f) | 0x80;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let id = Self(bytes);
        assert_eq!(id.version(), 8, "derived ids are version 8");
        id
    }

    /// Builds the run id with these 16 bytes, in the order `to_bytes`
    /// returns. Returns the id.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Returns the 16 bytes of the id, big-endian, as the text shows them.
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }

    /// Returns the version nibble: 7 for `new`, 8 for `derived`.
    fn version(self) -> u8 {
        self.0[6] >> 4
    }
}

impl Default for RunId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for RunId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, byte) in self.0.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl std::fmt::Debug for RunId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RunId({self})")
    }
}

/// Parses the hyphenated text that `Display` writes, hex digits in either
/// case, so a host can keep a run id as text (a URL, a file, a job row)
/// and read it back. Returns `ParseRunIdError` for any other text.
impl std::str::FromStr for RunId {
    type Err = ParseRunIdError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.as_bytes();
        if text.len() != 36 {
            return Err(ParseRunIdError(()));
        }
        let mut digits = [0u8; 32];
        let mut n = 0;
        for (i, c) in text.iter().enumerate() {
            if matches!(i, 8 | 13 | 18 | 23) {
                if *c != b'-' {
                    return Err(ParseRunIdError(()));
                }
                continue;
            }
            let d = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => return Err(ParseRunIdError(())),
            };
            digits[n] = d;
            n += 1;
        }
        assert_eq!(n, 32, "36 characters less 4 hyphens are 32 digits");
        let mut bytes = [0u8; 16];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (digits[2 * i] << 4) | digits[2 * i + 1];
        }
        Ok(Self(bytes))
    }
}

impl Serialize for RunId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for RunId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(RunIdVisitor)
    }
}

/// Reads a run id from its hyphenated text.
struct RunIdVisitor;

impl de::Visitor<'_> for RunIdVisitor {
    type Value = RunId;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a hyphenated run id")
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<RunId, E> {
        text.parse().map_err(E::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V04: &str = "019ad2b4-7c1e-7a3f-9b2d-4e5f60718293";

    #[test]
    fn run_id_round_trips_through_text() {
        let id = RunId::new();
        assert_eq!(id.to_string().parse::<RunId>().unwrap(), id);
        assert_eq!(id.to_string().len(), 36);
        let old: RunId = V04.parse().unwrap();
        assert_eq!(old.to_string(), V04);
        assert_eq!(V04.to_uppercase().parse::<RunId>().unwrap(), old);
        assert_eq!(format!("{old:?}"), format!("RunId({V04})"));
    }

    #[test]
    fn other_text_is_refused_without_echo() {
        for text in [
            "not-a-run",
            "",
            "019ad2b47c1e7a3f9b2d4e5f60718293",
            "{019ad2b4-7c1e-7a3f-9b2d-4e5f60718293}",
            "urn:uuid:019ad2b4-7c1e-7a3f-9b2d-4e5f60718293",
            "019ad2b4-7c1e-7a3f-9b2d-4e5f6071829g",
            "019ad2b4-7c1e-7a3f-9b2d_4e5f60718293",
            "019ad2b4-7c1e-7a3f-9b2d-4e5f60718293 ",
            "019ad2b4-7c1e-7a3f-9b2d-4e5f6071829é",
        ] {
            let err = text.parse::<RunId>().unwrap_err();
            assert!(text.is_empty() || !err.to_string().contains(text), "{err}");
        }
    }

    #[test]
    fn new_ids_are_version_7_with_the_variant_bits() {
        let id = RunId::new();
        assert_eq!(id.0[6] >> 4, 7);
        assert_eq!(id.0[8] >> 6, 0b10);
        let ms = u64::from_be_bytes([0, 0, id.0[0], id.0[1], id.0[2], id.0[3], id.0[4], id.0[5]]);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        assert!(
            u128::from(ms) <= now && now - u128::from(ms) < 60_000,
            "{ms} vs {now}"
        );
    }

    #[test]
    fn ids_are_unique_and_time_ordered() {
        let mut last = RunId::new();
        for _ in 0..20_000 {
            let next = RunId::new();
            assert!(next > last);
            assert!(next.to_string() > last.to_string());
            last = next;
        }
        let back: RunId = serde_json::from_str(&serde_json::to_string(&last).unwrap()).unwrap();
        assert_eq!(back, last);
    }

    #[test]
    fn ids_from_many_threads_are_unique_and_ordered_per_thread() {
        let threads: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    let ids: Vec<RunId> = (0..5_000).map(|_| RunId::new()).collect();
                    assert!(ids.windows(2).all(|w| w[0] < w[1]));
                    ids
                })
            })
            .collect();
        let mut seen = std::collections::HashSet::new();
        for t in threads {
            for id in t.join().unwrap() {
                assert!(seen.insert(id));
            }
        }
        assert_eq!(seen.len(), 20_000);
    }

    #[test]
    fn derived_run_id_matches_0_4() {
        let parent: RunId = V04.parse().unwrap();
        assert_eq!(
            RunId::derived(parent, "run:3:1").to_string(),
            "314bb5d6-be50-856d-89fa-838adea30535"
        );
        assert_eq!(
            RunId::derived(parent, "f:0").to_string(),
            "4d6f7688-0d51-859e-b599-45eafe638f76"
        );
    }

    #[test]
    fn derived_run_id_is_stable_and_distinct() {
        let parent = RunId::new();
        let other = RunId::new();
        let a = RunId::derived(parent, "run:3:1");
        assert_eq!(a, RunId::derived(parent, "run:3:1"));
        assert_ne!(a, RunId::derived(parent, "run:3:2"));
        assert_ne!(a, RunId::derived(other, "run:3:1"));
        assert_ne!(a, parent);
        assert_eq!(a.0[8] >> 6, 0b10);
        let mut seen = std::collections::HashSet::new();
        for i in 0..10_000 {
            assert!(seen.insert(RunId::derived(parent, &format!("key-{i}"))));
        }
        assert_eq!(seen.len(), 10_000);
    }

    #[test]
    fn json_from_0_4_reads_as_values_and_map_keys() {
        let id: RunId = serde_json::from_str(&format!("\"{V04}\"")).unwrap();
        assert_eq!(id.to_string(), V04);
        let text = format!("{{\"{V04}\":1}}");
        let map: std::collections::BTreeMap<RunId, u32> = serde_json::from_str(&text).unwrap();
        assert_eq!(map[&id], 1);
        assert_eq!(serde_json::to_string(&map).unwrap(), text);
        assert!(serde_json::from_str::<RunId>("\"nope\"").is_err());
        assert!(serde_json::from_str::<RunId>("[1,2]").is_err());
    }

    #[test]
    fn bytes_round_trip_and_keep_the_low_bits() {
        let id: RunId = V04.parse().unwrap();
        assert_eq!(RunId::from_bytes(id.to_bytes()), id);
        assert_eq!(
            u128::from_be_bytes(id.to_bytes()) as u64,
            0x9b2d_4e5f_6071_8293
        );
    }
}

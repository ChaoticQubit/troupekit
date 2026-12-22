use crate::middleware::MeteredModel;
use crate::model::{Endpoint, HttpModel, Model, valid_model_id};
use crate::request::{CompletionRequest, CompletionResponse};
use crate::transport::Transport;
use crate::wire::{AuthStyle, Protocol, Quirks, ReasoningEffort};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use troupekit_core::event::Usage;
use troupekit_core::secret::Secret;
use troupekit_core::tool::WEB_SEARCH;

/// Why a catalog could not be loaded or a model could not be connected.
///
/// `Parse` and `Invalid` come from [`Catalog::load`]; the rest from
/// selecting and connecting a `vendor/model`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    #[error("catalog is not valid TOML: {0}")]
    Parse(String),
    #[error("invalid catalog: {0}")]
    Invalid(String),
    #[error("model selector must look like vendor/model: {0}")]
    BadSelector(String),
    #[error("unknown vendor: {0}")]
    UnknownVendor(String),
    #[error("unknown model: {0}")]
    UnknownModel(String),
    #[error("vendor {0} needs an API key")]
    MissingKey(String),
    #[error("transport: {0}")]
    Transport(String),
}

/// Higher rates a model charges for a whole call once its input passes
/// `above_input_tokens`, in millionths of a dollar per million tokens.
/// Written inline as `long_context = { ... }` on a catalog model. The
/// cache prices replace the model's own above the threshold; unset, they
/// fall back as on `Price`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LongContextPrice {
    pub above_input_tokens: u64,
    pub input_usd_micros_per_mtok: u64,
    pub output_usd_micros_per_mtok: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_usd_micros_per_mtok: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_usd_micros_per_mtok: Option<u64>,
}

/// A model's cache write price: the short-lived rate in millionths of a
/// dollar per million tokens, and optionally what its long-lived writes
/// cost as a multiple of the input rate, in thousandths.
///
/// Anthropic bills 1-hour writes at 2000 permille and OpenAI Responses
/// 12-hour writes at 2500; unset means 2000. A multiple below 1000 would
/// bill a write below plain input, so [`CacheWritePrice::new`] and
/// deserialization refuse it. Reads and writes in the TOML catalog as a bare
/// integer while no long multiple is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "CacheWriteRepr", into = "CacheWriteRepr")]
pub struct CacheWritePrice {
    pub usd_micros_per_mtok: u64,
    long_input_permille: Option<u64>,
}

const MIN_LONG_WRITE_PERMILLE: u64 = 1000;

/// A long cache write rate as a multiple of the input rate in thousandths,
/// never below 1000.
///
/// The only way to build one is [`LongWritePermille::new`] or
/// deserialization, both of which refuse a multiple that would bill a long
/// write under plain input, so a [`ModelSpec`] cannot hold an invalid one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct LongWritePermille(u64);

impl LongWritePermille {
    /// Checks a multiple in thousandths of the input rate.
    ///
    /// # Errors
    ///
    /// Returns the message to show when the multiple is below 1000.
    pub fn new(permille: u64) -> Result<Self, String> {
        if permille < MIN_LONG_WRITE_PERMILLE {
            return Err(format!(
                "cache_write_long_input_permille {permille} is below {MIN_LONG_WRITE_PERMILLE}, \
                 which would bill a long cache write under plain input"
            ));
        }
        Ok(Self(permille))
    }

    /// The multiple in thousandths.
    pub fn get(self) -> u64 {
        self.0
    }
}

impl TryFrom<u64> for LongWritePermille {
    type Error = String;

    fn try_from(permille: u64) -> Result<Self, String> {
        Self::new(permille)
    }
}

impl From<LongWritePermille> for u64 {
    fn from(permille: LongWritePermille) -> u64 {
        permille.0
    }
}

impl CacheWritePrice {
    /// Builds a price from the short-lived rate and an optional long-lived
    /// multiple of the input rate in thousandths.
    ///
    /// # Errors
    ///
    /// Returns the message to show when the multiple is below 1000.
    pub fn new(usd_micros_per_mtok: u64, long_input_permille: Option<u64>) -> Result<Self, String> {
        let long_input_permille = long_input_permille
            .map(|permille| LongWritePermille::new(permille).map(LongWritePermille::get))
            .transpose()?;
        Ok(Self {
            usd_micros_per_mtok,
            long_input_permille,
        })
    }

    /// The long-lived write rate as a multiple of the input rate in
    /// thousandths, or `None` when the default applies.
    pub fn long_input_permille(&self) -> Option<u64> {
        self.long_input_permille
    }
}

impl From<u64> for CacheWritePrice {
    fn from(usd_micros_per_mtok: u64) -> Self {
        Self {
            usd_micros_per_mtok,
            long_input_permille: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum CacheWriteRepr {
    Bare(u64),
    Tiered {
        usd_micros_per_mtok: u64,
        long_input_permille: u64,
    },
}

impl TryFrom<CacheWriteRepr> for CacheWritePrice {
    type Error = String;

    fn try_from(repr: CacheWriteRepr) -> Result<Self, String> {
        match repr {
            CacheWriteRepr::Bare(rate) => Ok(rate.into()),
            CacheWriteRepr::Tiered {
                usd_micros_per_mtok,
                long_input_permille,
            } => Self::new(usd_micros_per_mtok, Some(long_input_permille)),
        }
    }
}

impl From<CacheWritePrice> for CacheWriteRepr {
    fn from(price: CacheWritePrice) -> Self {
        match price.long_input_permille {
            None => CacheWriteRepr::Bare(price.usd_micros_per_mtok),
            Some(long_input_permille) => CacheWriteRepr::Tiered {
                usd_micros_per_mtok: price.usd_micros_per_mtok,
                long_input_permille,
            },
        }
    }
}

/// A model's prices in millionths of a US dollar per million tokens.
///
/// `verified` is false when nobody checked them against the vendor's
/// price page: budgets must not read an unverified zero as free.
/// `search_usd_micros` is the vendor's fee per hosted web search.
/// Cache reads and writes have their own prices; an unset read price is
/// the input price and an unset write price twice the input price, the
/// default write multiplier, which a model may raise: a [`CacheWritePrice`]
/// sets its long-lived write rate, so a price can bill above twice input.
/// A [`CacheWritePrice`] sets the long-lived write rate for a model whose
/// vendor bills it differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Price {
    pub input_usd_micros_per_mtok: u64,
    pub output_usd_micros_per_mtok: u64,
    pub verified: bool,
    pub long_context: Option<LongContextPrice>,
    #[serde(default)]
    pub search_usd_micros: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_usd_micros_per_mtok: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_usd_micros_per_mtok: Option<CacheWritePrice>,
}

impl Price {
    /// A verified zero price, for local models that cost nothing to call.
    ///
    /// Open-model vendors such as Ollama use it for unlisted models. Every
    /// usage costs 0 under it.
    pub const FREE: Price = Price {
        input_usd_micros_per_mtok: 0,
        output_usd_micros_per_mtok: 0,
        verified: true,
        long_context: None,
        search_usd_micros: 0,
        cache_read_usd_micros_per_mtok: None,
        cache_write_usd_micros_per_mtok: None,
    };

    /// Returns the cost of one finished `reply`: its tokens plus the fee of
    /// every hosted web search it ran.
    ///
    /// A failed search is counted too, so the figure never under-counts.
    /// Saturates at `u64::MAX`.
    pub fn reply_cost_usd_micros(&self, reply: &CompletionResponse) -> u64 {
        let searches = reply.message.hosted_calls(WEB_SEARCH);
        self.cost_usd_micros(&reply.usage)
            .saturating_add(searches.saturating_mul(self.search_usd_micros))
    }

    /// Returns the cost of a failed call to `req` that reported `usage`:
    /// its tokens plus the fee of every hosted web search `req` allows,
    /// since the vendor may have run them and no reply says how many.
    ///
    /// A failed call with no usage costs 0, such as one that got a non-2xx
    /// status reply or whose request never left.
    /// Saturates at `u64::MAX`.
    pub fn failure_cost_usd_micros(&self, req: &CompletionRequest, usage: &Usage) -> u64 {
        if *usage == Usage::default() {
            return 0;
        }
        let fees = req
            .max_web_searches()
            .saturating_mul(self.search_usd_micros);
        self.cost_usd_micros(usage).saturating_add(fees)
    }

    /// Cost of `usage` in millionths of a dollar, rounded up so budgets
    /// never under-count. Uncached input, cache reads and cache writes are
    /// each charged at their own rate; the 1-hour part of the writes is
    /// charged at its own rate, twice the input rate unless the price sets
    /// another. Long-context rates apply to the
    /// whole call once input passes their threshold; the result saturates
    /// at `u64::MAX`.
    pub fn cost_usd_micros(&self, usage: &Usage) -> u64 {
        let rates = self.rates(usage.input_tokens);
        let read = usage.cache_read_tokens.min(usage.input_tokens);
        let write = usage.cache_write_tokens.min(usage.input_tokens - read);
        let write_1h = usage.cache_write_1h_tokens.min(write);
        let plain = usage.input_tokens - read - write;
        assert_eq!(plain + read + write, usage.input_tokens);
        assert!(write_1h <= write, "1-hour writes are a part of all writes");
        let total = [
            (plain, rates.input),
            (read, rates.cache_read),
            (write - write_1h, rates.cache_write),
            (write_1h, rates.cache_write_long),
            (usage.output_tokens, rates.output),
        ]
        .into_iter()
        .map(|(tokens, rate)| u128::from(tokens) * u128::from(rate))
        .fold(0u128, u128::saturating_add);
        u64::try_from(total.div_ceil(1_000_000)).unwrap_or(u64::MAX)
    }

    /// Worst-case cost of `usage` before the call is made: the larger of
    /// `cost_usd_micros` and the whole prompt written to a cold cache, as
    /// 5-minute or as 1-hour writes. An unset write price bills writes at
    /// twice the input, so the bound holds for every model. Pre-flight budget
    /// checks use it so a cache write never pushes the bill past the estimate.
    pub fn worst_case_cost_usd_micros(&self, usage: &Usage) -> u64 {
        let plain = self.cost_usd_micros(usage);
        let cold = |write_1h_tokens| {
            self.cost_usd_micros(&Usage {
                cache_read_tokens: 0,
                cache_write_tokens: usage.input_tokens,
                cache_write_1h_tokens: write_1h_tokens,
                ..*usage
            })
        };
        let worst = plain.max(cold(0)).max(cold(usage.input_tokens));
        assert!(worst >= plain, "the bound never falls below the plain cost");
        worst
    }

    /// The per-million-token rates that apply to a call with
    /// `input_tokens` of prompt: the long-context ones above their
    /// threshold, else the base ones, with unset cache rates filled in.
    ///
    /// The rates are always ordered, whatever the price holds: a cache read
    /// is at most the input rate, a short write at least it, a long write at
    /// least the short one, and above the threshold every rate is at least
    /// its base rate. A hand-built price that breaks the order is repaired
    /// only by raising rates, never lowering one below its stated value, so
    /// the costlier of two usage reports always bills at least as much as
    /// either. [`check_order`]
    /// refuses such a price instead.
    ///
    /// [`check_order`]: Price::check_order
    pub fn rates(&self, input_tokens: u64) -> Rates {
        let base = self.resolved(0).ordered();
        match self.long_context {
            Some(lc) if input_tokens > lc.above_input_tokens => {
                self.resolved(input_tokens).ordered().at_least(&base)
            }
            _ => base,
        }
    }

    /// Checks the order [`rates`](Price::rates) would otherwise have to
    /// repair: cache read at most input, input at most a short write, a
    /// short write at most a long one, and every long-context rate at least
    /// its base rate.
    ///
    /// # Errors
    ///
    /// Returns the first break, worded for a catalog row or a log line.
    pub fn check_order(&self) -> Result<(), PriceError> {
        let base = self.resolved(0);
        let ordered = |r: &Rates, tier: &str| {
            if r.cache_read > r.input {
                return Err(PriceError(format!(
                    "{tier} cache read price is above its input price"
                )));
            }
            if r.input > r.cache_write {
                return Err(PriceError(format!(
                    "{tier} cache write price is below its input price"
                )));
            }
            if r.cache_write > r.cache_write_long {
                return Err(PriceError(format!(
                    "{tier} long cache write price is below its short one"
                )));
            }
            Ok(())
        };
        ordered(&base, "base")?;
        let Some(lc) = self.long_context else {
            return Ok(());
        };
        let high = self.resolved(lc.above_input_tokens.saturating_add(1));
        ordered(&high, "long-context")?;
        let below = [
            ("input", base.input, high.input),
            ("output", base.output, high.output),
            ("cache read", base.cache_read, high.cache_read),
            ("cache write", base.cache_write, high.cache_write),
            (
                "long cache write",
                base.cache_write_long,
                high.cache_write_long,
            ),
        ]
        .into_iter()
        .find(|(_, b, h)| h < b);
        match below {
            Some((name, ..)) => Err(PriceError(format!(
                "long-context {name} price is below its base price"
            ))),
            None => Ok(()),
        }
    }

    /// A flat price whose every rate is the highest any of `prices` bills
    /// at any input size, so its cost for a usage is at least each one's.
    ///
    /// Input, output, cache read, short write and long write take the
    /// per-rate maximum over each price's base and long-context tiers; the
    /// search fee takes its maximum and `verified` holds only if all are.
    /// An empty `prices` gives [`Price::FREE`].
    pub(crate) fn ceiling(prices: impl Iterator<Item = Price>) -> Price {
        let mut out = Price::FREE;
        let mut top = Rates {
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cache_write_long: 0,
        };
        for p in prices {
            let above = p
                .long_context
                .map_or(0, |l| l.above_input_tokens.saturating_add(1));
            for tier in [p.rates(0), p.rates(above)] {
                top.input = top.input.max(tier.input);
                top.output = top.output.max(tier.output);
                top.cache_read = top.cache_read.max(tier.cache_read);
                top.cache_write = top.cache_write.max(tier.cache_write);
                top.cache_write_long = top.cache_write_long.max(tier.cache_write_long);
            }
            out.search_usd_micros = out.search_usd_micros.max(p.search_usd_micros);
            out.verified = out.verified && p.verified;
        }
        out.input_usd_micros_per_mtok = top.input;
        out.output_usd_micros_per_mtok = top.output;
        let floor = out.rates(0);
        if top.cache_read > floor.cache_read {
            out.cache_read_usd_micros_per_mtok = Some(top.cache_read);
        }
        if top.cache_write > floor.cache_write || top.cache_write_long > floor.cache_write_long {
            let write = top.cache_write.max(floor.cache_write);
            let permille = (top.cache_write_long > write.max(floor.cache_write_long))
                .then(|| {
                    let scaled = u128::from(top.cache_write_long) * 1000;
                    let permille = scaled.div_ceil(u128::from(top.input.max(1)));
                    u64::try_from(permille).unwrap_or(u64::MAX)
                })
                .map(|m| m.max(MIN_LONG_WRITE_PERMILLE));
            out.cache_write_usd_micros_per_mtok =
                Some(CacheWritePrice::new(write, permille).expect("the multiple is at least 1000"));
        }
        let view = out.rates(0);
        assert!(
            view.input >= top.input
                && view.output >= top.output
                && view.cache_read >= top.cache_read
                && view.cache_write >= top.cache_write
                && view.cache_write_long >= top.cache_write_long,
            "a ceiling price bills every rate at least as high as each price"
        );
        out
    }

    fn resolved(&self, input_tokens: u64) -> Rates {
        let (input, output, read, write) = match self.long_context {
            Some(lc) if input_tokens > lc.above_input_tokens => (
                lc.input_usd_micros_per_mtok,
                lc.output_usd_micros_per_mtok,
                lc.cache_read_usd_micros_per_mtok,
                lc.cache_write_usd_micros_per_mtok,
            ),
            _ => (
                self.input_usd_micros_per_mtok,
                self.output_usd_micros_per_mtok,
                self.cache_read_usd_micros_per_mtok,
                self.cache_write_usd_micros_per_mtok
                    .map(|w| w.usd_micros_per_mtok),
            ),
        };
        let permille = self
            .cache_write_usd_micros_per_mtok
            .and_then(|w| w.long_input_permille())
            .unwrap_or(DEFAULT_LONG_WRITE_PERMILLE);
        let long = u128::from(input) * u128::from(permille);
        let cache_write = write.unwrap_or(input.saturating_mul(2));
        let cache_write_long = u64::try_from(long.div_ceil(1000)).unwrap_or(u64::MAX);
        Rates {
            input,
            output,
            cache_read: read.unwrap_or(input),
            cache_write,
            cache_write_long: cache_write_long.max(cache_write),
        }
    }
}

/// Why a [`Price`] cannot be billed with a bounded cost.
///
/// The message names the first rate that breaks the order checked by
/// [`Price::check_order`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PriceError(String);

const DEFAULT_LONG_WRITE_PERMILLE: u64 = 2000;

/// Per-million-token rates in millionths of a dollar for one call, cache
/// rates already resolved. Built by `Price::rates`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rates {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cache_write_long: u64,
}

impl Rates {
    fn ordered(self) -> Rates {
        let input = self.input.max(self.cache_read);
        let cache_write = self.cache_write.max(input);
        Rates {
            input,
            cache_write,
            cache_write_long: self.cache_write_long.max(cache_write),
            ..self
        }
    }

    fn at_least(self, floor: &Rates) -> Rates {
        Rates {
            input: self.input.max(floor.input),
            output: self.output.max(floor.output),
            cache_read: self.cache_read.max(floor.cache_read),
            cache_write: self.cache_write.max(floor.cache_write),
            cache_write_long: self.cache_write_long.max(floor.cache_write_long),
        }
    }
}

/// Which OpenAI API a model row uses: `chat_completions` or `responses`.
///
/// Set with `api` on a `[[vendor.model]]` row of an `openai` or
/// `openai_compatible` vendor; `responses` makes
/// [`VendorSpec::endpoint_for`] speak [`Protocol::OpenAiResponses`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiApi {
    ChatCompletions,
    Responses,
}

/// One model a vendor serves: its wire id, its context window in tokens
/// and its prices.
///
/// A `[[vendor.model]]` row in the catalog. [`price`](ModelSpec::price)
/// turns the price fields into a [`Price`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSpec {
    pub id: String,
    pub context_window: u64,
    pub input_usd_micros_per_mtok: u64,
    pub output_usd_micros_per_mtok: u64,
    pub price_verified: bool,
    #[serde(default)]
    pub long_context: Option<LongContextPrice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_usd_micros_per_mtok: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_usd_micros_per_mtok: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_long_input_permille: Option<LongWritePermille>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<OpenAiApi>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
}

impl ModelSpec {
    /// Collects this model's price fields into one [`Price`], verified or
    /// not as the catalog says.
    ///
    /// The search fee is 0 here; [`Catalog::price`] adds the vendor's.
    pub fn price(&self) -> Price {
        Price {
            input_usd_micros_per_mtok: self.input_usd_micros_per_mtok,
            output_usd_micros_per_mtok: self.output_usd_micros_per_mtok,
            verified: self.price_verified,
            long_context: self.long_context,
            search_usd_micros: 0,
            cache_read_usd_micros_per_mtok: self.cache_read_usd_micros_per_mtok,
            cache_write_usd_micros_per_mtok: self.cache_write_usd_micros_per_mtok.map(|rate| {
                CacheWritePrice {
                    usd_micros_per_mtok: rate,
                    long_input_permille: self.cache_write_long_input_permille.map(|p| p.get()),
                }
            }),
        }
    }
}

/// One vendor in the catalog: how to reach it and which models it serves.
///
/// `open_models` vendors (local servers) also accept model ids the catalog
/// does not list, at a verified zero price. `price_source` is the vendor's
/// price page that verified paid prices were checked against;
/// `search_usd_micros` its fee per hosted web search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VendorSpec {
    pub id: String,
    pub name: String,
    pub protocol: Protocol,
    pub base_url: String,
    pub auth: AuthStyle,
    #[serde(default)]
    pub price_source: Option<String>,
    #[serde(default)]
    pub open_models: bool,
    #[serde(default)]
    pub quirks: Quirks,
    #[serde(default)]
    pub search_usd_micros: u64,
    #[serde(default, rename = "model")]
    pub models: Vec<ModelSpec>,
}

impl VendorSpec {
    /// Builds the [`Endpoint`] that reaches this vendor: its protocol, base
    /// URL, auth style and quirks.
    ///
    /// Pure; [`HttpModel`] sends through it.
    pub fn endpoint(&self) -> Endpoint {
        Endpoint {
            protocol: self.protocol,
            base_url: self.base_url.clone(),
            auth: self.auth,
            quirks: self.quirks,
        }
    }

    /// Builds the [`Endpoint`] for `model`: [`endpoint`](VendorSpec::endpoint)
    /// with the model row's own settings laid over the vendor quirks.
    ///
    /// `api = "responses"` turns an `openai` or `openai_compatible` vendor
    /// into [`Protocol::OpenAiResponses`] for that model; `store` replaces
    /// the vendor's [`Quirks::store`].
    ///
    /// A model the catalog does not list (an `open_models` vendor) gets the
    /// vendor quirks unchanged.
    pub fn endpoint_for(&self, model: &str) -> Endpoint {
        let mut endpoint = self.endpoint();
        let row = self.models.iter().find(|m| m.id == model);
        if let Some(effort) = row.and_then(|m| m.tools_reasoning_effort) {
            endpoint.quirks.tools_reasoning_effort = Some(effort);
        }
        if let Some(store) = row.and_then(|m| m.store) {
            endpoint.quirks.store = store;
        }
        if row.and_then(|m| m.api) == Some(OpenAiApi::Responses)
            && matches!(
                endpoint.protocol,
                Protocol::OpenAi | Protocol::OpenAiCompatible
            )
        {
            endpoint.quirks.developer_role = endpoint.protocol == Protocol::OpenAi;
            endpoint.protocol = Protocol::OpenAiResponses;
        }
        endpoint
    }
}

/// Default inputs per embeddings request when a row names none.
/// Below every supported vendor's own limit.
/// Setting S29.
const DEFAULT_EMBEDDING_MAX_BATCH: usize = 64;

/// Largest embedding dimension or batch a catalog row may name.
/// Matches the index bound on vector dimensions.
/// Rows above it are `Invalid`.
const MAX_EMBEDDING_DIMS: usize = 65_536;

const MAX_EMBEDDING_BATCH: usize = 2_048;

fn default_embedding_max_batch() -> usize {
    DEFAULT_EMBEDDING_MAX_BATCH
}

/// One embedding model a vendor serves: a top-level `[[embedding]]` row.
///
/// `dims` is the vector length the endpoint returns, `max_batch` the
/// inputs per request, the price is per million input tokens.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddingSpec {
    pub vendor: String,
    pub id: String,
    pub dims: usize,
    #[serde(default = "default_embedding_max_batch")]
    pub max_batch: usize,
    pub input_usd_micros_per_mtok: u64,
    pub price_verified: bool,
}

/// The built-in provider catalog that ships inside this crate, as TOML
/// text for [`Catalog::load`].
///
/// The kit and the command line load it when no catalog file is given.
pub const BUILTIN_CATALOG: &str = include_str!("../catalog/providers.toml");

/// The provider catalog: vendors as data.
///
/// Loaded from TOML `[[vendor]]` tables with `[[vendor.model]]` rows and
/// top-level `[[embedding]]` rows. `connect` turns a
/// `vendor/model` choice into a ready [`Model`].
///
/// # Examples
///
/// ```no_run
/// use troupekit_core::secret::Secret;
/// use troupekit_providers::{BUILTIN_CATALOG, Catalog, CompletionRequest, Model};
///
/// # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
/// let catalog = Catalog::load(BUILTIN_CATALOG)?;
/// let key = Secret::new(std::env::var("ANTHROPIC_API_KEY")?)?;
/// let model = catalog.connect("anthropic/claude-sonnet-5-5", Some(key))?;
/// let reply = model.complete(&CompletionRequest::user("Say hello.", 256)).await?;
/// println!("{}", reply.message.text_content());
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "CatalogRows")]
pub struct Catalog {
    #[serde(default, rename = "vendor")]
    vendors: Vec<VendorSpec>,
    #[serde(default, rename = "embedding", skip_serializing_if = "Vec::is_empty")]
    embeddings: Vec<EmbeddingSpec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogRows {
    #[serde(default, rename = "vendor")]
    vendors: Vec<VendorSpec>,
    #[serde(default, rename = "embedding")]
    embeddings: Vec<EmbeddingSpec>,
}

impl TryFrom<CatalogRows> for Catalog {
    type Error = String;

    fn try_from(rows: CatalogRows) -> Result<Self, String> {
        let catalog = Catalog {
            vendors: rows.vendors,
            embeddings: rows.embeddings,
        };
        catalog.validate().map_err(|e| e.to_string())?;
        Ok(catalog)
    }
}

impl Catalog {
    /// Parses and checks a catalog from TOML `text`.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Parse`] for bad TOML or unknown fields,
    /// [`CatalogError::UnknownVendor`] for an embedding row naming no
    /// vendor, and [`CatalogError::Invalid`] for a bad id, URL, bound,
    /// repeated entry, or verified price without a price source.
    pub fn load(text: &str) -> Result<Self, CatalogError> {
        let rows: CatalogRows =
            toml::from_str(text).map_err(|e| CatalogError::Parse(e.to_string()))?;
        let catalog = Catalog {
            vendors: rows.vendors,
            embeddings: rows.embeddings,
        };
        catalog.validate()?;
        Ok(catalog)
    }

    /// Lists every vendor in catalog order, for a provider dropdown.
    ///
    /// Each carries its models and prices.
    pub fn vendors(&self) -> &[VendorSpec] {
        &self.vendors
    }

    /// Lists every embedding model in catalog order; empty for a catalog
    /// without any.
    ///
    /// Each names its vendor, dimension, batch size and price.
    pub fn embedding_specs(&self) -> &[EmbeddingSpec] {
        &self.embeddings
    }

    /// Returns the vendor with `id`, or `None` when the catalog has no such
    /// vendor.
    ///
    /// Ids match exactly.
    pub fn vendor(&self, id: &str) -> Option<&VendorSpec> {
        self.vendors.iter().find(|v| v.id == id)
    }

    /// Prices `selector`, written `vendor/model`, for budgets and the
    /// cost meter.
    ///
    /// The price carries the vendor's search fee. A model an `open_models`
    /// vendor does not list is [`Price::FREE`].
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::BadSelector`] when `selector` is not
    /// `vendor/model` or an open vendor's model id fails
    /// [`valid_model_id`], [`CatalogError::UnknownVendor`] for an unknown
    /// vendor, and [`CatalogError::UnknownModel`] for a model the vendor
    /// does not list.
    pub fn price(&self, selector: &str) -> Result<Price, CatalogError> {
        self.resolve(selector).map(|(_, _, price)| price)
    }

    /// Connects `selector` (`vendor/model`) through `transport` and returns
    /// a [`MeteredModel`] priced from the catalog, using `key` unless the
    /// vendor takes none.
    ///
    /// # Errors
    ///
    /// Returns the selector errors of [`price`](Catalog::price), and
    /// [`CatalogError::MissingKey`] when the vendor needs a key and `key`
    /// is `None`.
    pub fn connect_with(
        &self,
        selector: &str,
        key: Option<Secret>,
        transport: Arc<dyn Transport>,
    ) -> Result<Box<dyn Model>, CatalogError> {
        let (vendor, model, price) = self.resolve(selector)?;
        let key = required_key(vendor, key)?;
        let endpoint = vendor.endpoint_for(&model);
        let http = HttpModel::new(selector, model, endpoint, key, transport)
            .map_err(|e| CatalogError::BadSelector(e.message))?
            .with_price(price);
        Ok(Box::new(MeteredModel::new(Box::new(http), price)))
    }

    /// Connects `selector` like [`connect_with`](Catalog::connect_with),
    /// over a new default `ReqwestTransport`.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Transport`] when the HTTP client cannot
    /// start, else the errors of `connect_with`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use troupekit_core::secret::Secret;
    /// use troupekit_providers::{BUILTIN_CATALOG, Catalog, CompletionRequest, Model};
    ///
    /// # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
    /// let catalog = Catalog::load(BUILTIN_CATALOG)?;
    /// let key = Secret::new(std::env::var("ANTHROPIC_API_KEY")?)?;
    /// let model = catalog.connect("anthropic/claude-sonnet-5-5", Some(key))?;
    /// let reply = model.complete(&CompletionRequest::user("Say hello.", 256)).await?;
    /// println!("{}", reply.message.text_content());
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "reqwest")]
    pub fn connect(
        &self,
        selector: &str,
        key: Option<Secret>,
    ) -> Result<Box<dyn Model>, CatalogError> {
        let transport = crate::reqwest_transport::ReqwestTransport::new()
            .map_err(|e| CatalogError::Transport(e.message))?;
        self.connect_with(selector, key, Arc::new(transport))
    }

    /// Builds an embedder for `selector` (`vendor/model`, an embedding
    /// row) through `transport`, using `key` unless the vendor takes none.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::BadSelector`] when `selector` is not
    /// `vendor/model` or the vendor speaks the Anthropic protocol, which
    /// has no embeddings endpoint, [`CatalogError::UnknownVendor`] for an
    /// unknown vendor, [`CatalogError::UnknownModel`] for a selector with no
    /// embedding row, and [`CatalogError::MissingKey`] when the vendor
    /// needs a key and `key` is `None`.
    #[cfg(feature = "embeddings")]
    pub fn embedder_with(
        &self,
        selector: &str,
        key: Option<Secret>,
        transport: Arc<dyn Transport>,
    ) -> Result<crate::embed::HttpEmbedder, CatalogError> {
        let (vendor, vendor_id, model_id) = self.split_selector(selector)?;
        if vendor.protocol == Protocol::Anthropic {
            return Err(CatalogError::BadSelector(format!(
                "{selector}: vendor has no embeddings endpoint"
            )));
        }
        let spec = self
            .embeddings
            .iter()
            .find(|e| e.vendor == vendor_id && e.id == model_id)
            .ok_or_else(|| CatalogError::UnknownModel(selector.to_owned()))?;
        let key = required_key(vendor, key)?;
        Ok(crate::embed::HttpEmbedder::new(
            selector.to_owned(),
            spec.id.clone(),
            vendor.endpoint(),
            key,
            transport,
            spec.dims,
            spec.max_batch,
            self.embedding_price(spec),
            spec.price_verified,
        ))
    }

    /// Returns the price an embedder of `spec` bills per million input
    /// tokens: its own when confirmed, else the larger of its own and the
    /// highest confirmed embedding price in the catalog, so an unconfirmed
    /// price never bills less than any known one. The row stays
    /// unconfirmed, so a spend cap still refuses it.
    #[cfg(feature = "embeddings")]
    fn embedding_price(&self, spec: &EmbeddingSpec) -> u64 {
        if spec.price_verified {
            return spec.input_usd_micros_per_mtok;
        }
        let highest = self
            .embeddings
            .iter()
            .filter(|e| e.price_verified)
            .map(|e| e.input_usd_micros_per_mtok)
            .max()
            .unwrap_or(0);
        let price = spec.input_usd_micros_per_mtok.max(highest);
        assert!(price >= spec.input_usd_micros_per_mtok && price >= highest);
        price
    }

    /// Builds an embedder like `embedder_with`, over a new default
    /// `ReqwestTransport`. Returns `Transport` when the HTTP client
    /// cannot start, else what `embedder_with` returns.
    #[cfg(all(feature = "embeddings", feature = "reqwest"))]
    pub fn embedder(
        &self,
        selector: &str,
        key: Option<Secret>,
    ) -> Result<crate::embed::HttpEmbedder, CatalogError> {
        let transport = crate::reqwest_transport::ReqwestTransport::new()
            .map_err(|e| CatalogError::Transport(e.message))?;
        self.embedder_with(selector, key, Arc::new(transport))
    }

    /// Splits `vendor/model` and looks up the vendor, returning it with
    /// both ids.
    fn split_selector<'s>(
        &self,
        selector: &'s str,
    ) -> Result<(&VendorSpec, &'s str, &'s str), CatalogError> {
        let (vendor_id, model_id) = selector
            .split_once('/')
            .filter(|(v, m)| !v.is_empty() && !m.is_empty())
            .ok_or_else(|| CatalogError::BadSelector(selector.to_owned()))?;
        let vendor = self
            .vendor(vendor_id)
            .ok_or_else(|| CatalogError::UnknownVendor(vendor_id.to_owned()))?;
        Ok((vendor, vendor_id, model_id))
    }

    pub(crate) fn resolve(
        &self,
        selector: &str,
    ) -> Result<(&VendorSpec, String, Price), CatalogError> {
        let (vendor, _, model_id) = self.split_selector(selector)?;
        if let Some(model) = vendor.models.iter().find(|m| m.id == model_id) {
            let price = Price {
                search_usd_micros: vendor.search_usd_micros,
                ..model.price()
            };
            return Ok((vendor, model.id.clone(), price));
        }
        match (vendor.open_models, valid_model_id(model_id)) {
            (true, true) => Ok((vendor, model_id.to_owned(), Price::FREE)),
            (true, false) => Err(CatalogError::BadSelector(selector.to_owned())),
            (false, _) => Err(CatalogError::UnknownModel(selector.to_owned())),
        }
    }

    fn validate(&self) -> Result<(), CatalogError> {
        let mut vendor_ids = HashSet::new();
        for v in &self.vendors {
            if v.id.is_empty()
                || !v
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            {
                return invalid(format!(
                    "vendor id {:?} must be lowercase letters, digits and dashes",
                    v.id
                ));
            }
            if !vendor_ids.insert(v.id.as_str()) {
                return invalid(format!("vendor {} is listed twice", v.id));
            }
            if v.name.trim().is_empty() {
                return invalid(format!("vendor {} has a blank name", v.id));
            }
            let plain = v.base_url.starts_with("http://");
            if !plain && !v.base_url.starts_with("https://") {
                return invalid(format!("vendor {} base_url must start with https://", v.id));
            }
            if plain && v.auth != AuthStyle::NoKey {
                return invalid(format!(
                    "vendor {} would send its key over plain http",
                    v.id
                ));
            }
            if v.price_source
                .as_deref()
                .is_some_and(|s| !s.starts_with("https://"))
            {
                return invalid(format!(
                    "vendor {} price_source must start with https://",
                    v.id
                ));
            }
            let paid =
                |m: &ModelSpec| m.input_usd_micros_per_mtok > 0 || m.output_usd_micros_per_mtok > 0;
            if v.price_source.is_none() && v.models.iter().any(|m| m.price_verified && paid(m)) {
                return invalid(format!(
                    "vendor {} has verified prices but no price_source",
                    v.id
                ));
            }
            let chat = matches!(v.protocol, Protocol::OpenAi | Protocol::OpenAiCompatible);
            if !chat && v.quirks.tools_reasoning_effort.is_some() {
                return invalid(format!(
                    "vendor {} sets tools_reasoning_effort, which only the openai and openai_compatible protocols take",
                    v.id
                ));
            }
            let responses = v.protocol == Protocol::OpenAiResponses
                || v.models.iter().any(|m| m.api == Some(OpenAiApi::Responses));
            if v.quirks.store && !responses {
                return invalid(format!(
                    "vendor {} sets store, which only the Responses API takes",
                    v.id
                ));
            }
            let mut model_ids = HashSet::new();
            for m in &v.models {
                if m.cache_write_long_input_permille.is_some()
                    && m.cache_write_usd_micros_per_mtok.is_none()
                {
                    return invalid(format!(
                        "vendor {} model {} sets cache_write_long_input_permille without a cache write price",
                        v.id, m.id
                    ));
                }
                if !chat && m.api.is_some() {
                    return invalid(format!(
                        "vendor {} model {} sets api, which only the openai and openai_compatible protocols take",
                        v.id, m.id
                    ));
                }
                if !chat && m.tools_reasoning_effort.is_some() {
                    return invalid(format!(
                        "vendor {} model {} sets tools_reasoning_effort, which only the openai and openai_compatible protocols take",
                        v.id, m.id
                    ));
                }
                if m.api == Some(OpenAiApi::Responses) && m.tools_reasoning_effort.is_some() {
                    return invalid(format!(
                        "vendor {} model {} sets tools_reasoning_effort with api = \"responses\", which that wire ignores",
                        v.id, m.id
                    ));
                }
                if m.store.is_some()
                    && !(m.api == Some(OpenAiApi::Responses)
                        || v.protocol == Protocol::OpenAiResponses)
                {
                    return invalid(format!(
                        "vendor {} model {} sets store without api = \"responses\"",
                        v.id, m.id
                    ));
                }
                if !valid_model_id(&m.id) {
                    return invalid(format!(
                        "vendor {} model id {:?} is not allowed",
                        v.id, m.id
                    ));
                }
                if !model_ids.insert(m.id.as_str()) {
                    return invalid(format!("vendor {} lists model {} twice", v.id, m.id));
                }
                if m.long_context.is_some_and(|lc| lc.above_input_tokens == 0) {
                    return invalid(format!(
                        "vendor {} model {} has a zero long-context threshold",
                        v.id, m.id
                    ));
                }
                if let Err(problem) = m.price().check_order() {
                    return invalid(format!("vendor {} model {} {problem}", v.id, m.id));
                }
            }
        }
        self.validate_embeddings()
    }

    fn validate_embeddings(&self) -> Result<(), CatalogError> {
        let mut seen = HashSet::new();
        for e in &self.embeddings {
            let vendor = self
                .vendor(&e.vendor)
                .ok_or_else(|| CatalogError::UnknownVendor(e.vendor.clone()))?;
            if vendor.protocol == Protocol::Anthropic {
                return invalid(format!(
                    "embedding {}/{}: vendor has no embeddings endpoint",
                    e.vendor, e.id
                ));
            }
            if !valid_model_id(&e.id) {
                return invalid(format!("embedding id {:?} is not allowed", e.id));
            }
            if !seen.insert((e.vendor.as_str(), e.id.as_str())) {
                return invalid(format!("embedding {}/{} is listed twice", e.vendor, e.id));
            }
            if e.dims == 0 || e.dims > MAX_EMBEDDING_DIMS {
                return invalid(format!(
                    "embedding {}/{} dims must be in 1..={MAX_EMBEDDING_DIMS}",
                    e.vendor, e.id
                ));
            }
            if e.max_batch == 0 || e.max_batch > MAX_EMBEDDING_BATCH {
                return invalid(format!(
                    "embedding {}/{} max_batch must be in 1..={MAX_EMBEDDING_BATCH}",
                    e.vendor, e.id
                ));
            }
            if e.price_verified && e.input_usd_micros_per_mtok > 0 && vendor.price_source.is_none()
            {
                return invalid(format!(
                    "embedding {}/{} has a verified price but its vendor has no price_source",
                    e.vendor, e.id
                ));
            }
        }
        Ok(())
    }
}

/// Returns the key `vendor` is called with: none when it takes none.
fn required_key(vendor: &VendorSpec, key: Option<Secret>) -> Result<Option<Secret>, CatalogError> {
    Ok(match vendor.auth {
        AuthStyle::NoKey => None,
        _ => Some(key.ok_or_else(|| CatalogError::MissingKey(vendor.id.clone()))?),
    })
}

fn invalid(message: String) -> Result<(), CatalogError> {
    Err(CatalogError::Invalid(message))
}

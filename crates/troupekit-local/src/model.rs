use crate::error::LocalError;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

const MAX_TOKENS_DEFAULT: usize = 512;
const TEMPERATURE_DEFAULT: f32 = 0.7;
const TOP_P_DEFAULT: f32 = 0.95;
const SEED_DEFAULT: u32 = 0x5452_4B54;
const ROOT_MAX_BYTES: usize = 64;

/// One in-process model: tokenizer, chat template, generation, scoring
/// and embeddings.
///
/// Calls block; [`LocalChat`](crate::LocalChat) runs them off the async
/// runtime. `llama::LlamaModel` implements it behind the `llama` feature.
/// The trait is object safe, so `Arc<dyn LocalModel>` works.
pub trait LocalModel: Send + Sync {
    /// Returns the fixed facts about the loaded model: context length,
    /// vocabulary size, embedding size (0 when it cannot embed) and
    /// template presence.
    fn info(&self) -> &LocalInfo;

    /// Turns text into token ids, adding the model's start token when its
    /// vocabulary asks for one.
    ///
    /// `special` lets control tokens in the text (such as `<|im_start|>`)
    /// parse as themselves.
    ///
    /// # Errors
    ///
    /// Returns [`LocalError::Tokenize`] for a refused input, such as text
    /// holding a NUL byte or above the implementation's size limit.
    fn tokenize(&self, text: &str, special: bool) -> Result<Vec<u32>, LocalError>;

    /// Turns token ids from this model's vocabulary back into text.
    ///
    /// # Errors
    ///
    /// Returns [`LocalError::Tokenize`] for an id outside the vocabulary
    /// or text above the implementation's size limit.
    fn detokenize(&self, tokens: &[u32]) -> Result<String, LocalError>;

    /// Renders messages with the model's embedded chat template into
    /// prompt text.
    ///
    /// `add_assistant` ends the text with the assistant turn opener.
    ///
    /// # Errors
    ///
    /// Returns `LocalError::Unsupported("chat template")` when the model
    /// has no template or the template is unknown, and
    /// [`LocalError::Tokenize`] for no messages, a NUL byte or a prompt
    /// above the size limit.
    fn render_chat(&self, msgs: &[ChatMessage], add_assistant: bool) -> Result<String, LocalError>;

    /// Generates from a token prompt, calling `on_token` with each piece
    /// of text.
    ///
    /// The run stops at end of text, the token limit, a stop string,
    /// [`Flow::Stop`] from `on_token`, or the cancel flag in `params`;
    /// [`Generation::stop`] says which.
    ///
    /// # Errors
    ///
    /// Returns [`LocalError::ContextFull`] when the prompt is refused
    /// before decoding, or when the context fills mid-run, after
    /// `on_token` has already seen part of the reply. Other failures are
    /// [`LocalError::Tokenize`] for an empty prompt or an id outside the
    /// vocabulary, [`LocalError::Decode`] for bad sampling settings or a
    /// failed decode, [`LocalError::Grammar`] for a grammar the model
    /// refuses, and [`LocalError::Unsupported`] for a call on the same
    /// model from inside its own `on_token`.
    fn generate(
        &self,
        prompt: &[u32],
        params: &GenParams,
        on_token: &mut dyn FnMut(&str) -> Flow,
    ) -> Result<Generation, LocalError>;

    /// Scores a token sequence as the sum of each token's log-probability
    /// given the tokens before it, at most 0.
    ///
    /// # Errors
    ///
    /// Returns [`LocalError::ContextFull`] for a sequence longer than the
    /// context, [`LocalError::Tokenize`] for an id outside the vocabulary,
    /// and [`LocalError::Decode`] when decoding fails.
    fn score(&self, tokens: &[u32]) -> Result<f64, LocalError>;

    /// Embeds each text into one L2-normalized vector of
    /// `info().embedding_dims()` floats, pooled as the model was trained.
    ///
    /// # Errors
    ///
    /// Returns `LocalError::Unsupported("embeddings")` for a model that
    /// cannot embed, the [`tokenize`](LocalModel::tokenize) errors,
    /// [`LocalError::ContextFull`] for a text longer than the context, and
    /// [`LocalError::Decode`] when decoding fails.
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, LocalError>;

    /// Drops any cached prompt state, so the next call reuses no prefix.
    ///
    /// Never blocks: called while a call runs (also from its `on_token`
    /// callback), it takes effect before the next call.
    fn reset(&self);

    /// Counts the tokens of `text` with [`tokenize`](LocalModel::tokenize),
    /// control tokens not parsed.
    ///
    /// # Errors
    ///
    /// Returns the [`tokenize`](LocalModel::tokenize) errors.
    fn count_tokens(&self, text: &str) -> Result<usize, LocalError> {
        Ok(self.tokenize(text, false)?.len())
    }
}

/// Fixed facts about a loaded model: context length in tokens,
/// vocabulary size, embedding size (0 when the model cannot embed) and
/// whether it carries a chat template, read through the getters.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalInfo {
    context_length: usize,
    vocab_size: usize,
    embedding_dims: usize,
    chat_template: bool,
}

impl LocalInfo {
    /// Creates the facts for a [`LocalModel`] implementation from the
    /// context length, vocabulary size, embedding size (0 for none) and
    /// template presence.
    ///
    /// # Panics
    ///
    /// Panics when `context_length` or `vocab_size` is 0.
    pub fn new(
        context_length: usize,
        vocab_size: usize,
        embedding_dims: usize,
        chat_template: bool,
    ) -> Self {
        assert!(
            context_length > 0,
            "a model has a context of at least one token"
        );
        assert!(
            vocab_size > 0,
            "a model has at least one token in its vocabulary"
        );
        Self {
            context_length,
            vocab_size,
            embedding_dims,
            chat_template,
        }
    }

    /// Returns the context length in tokens, always above 0; prompt plus
    /// generated tokens never exceed it.
    pub fn context_length(&self) -> usize {
        self.context_length
    }

    /// Returns the number of tokens in the vocabulary, always above 0;
    /// every id the model returns is below it.
    pub fn vocab_size(&self) -> usize {
        self.vocab_size
    }

    /// Returns the length of each embedding vector.
    ///
    /// 0 means [`embed`](LocalModel::embed) returns
    /// [`LocalError::Unsupported`], and `LocalEmbedder` refuses the model.
    pub fn embedding_dims(&self) -> usize {
        self.embedding_dims
    }

    /// Returns whether the model carries a chat template.
    ///
    /// Without one [`render_chat`](LocalModel::render_chat) returns
    /// [`LocalError::Unsupported`]; `LocalChat` needs it.
    pub fn chat_template(&self) -> bool {
        self.chat_template
    }
}

/// The speaker of one chat message, [`ChatRole::User`] by default.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChatRole {
    /// The system prompt.
    System,
    /// The user.
    #[default]
    User,
    /// The model's own turns.
    Assistant,
    /// A tool result.
    Tool,
}

impl ChatRole {
    /// Returns the lowercase role name chat templates expect: `system`,
    /// `user`, `assistant` or `tool`.
    pub fn as_str(&self) -> &'static str {
        match self {
            ChatRole::System => "system",
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
            ChatRole::Tool => "tool",
        }
    }
}

/// One message given to [`LocalModel::render_chat`]: a role and its text,
/// passed to the template unchanged.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    role: ChatRole,
    content: String,
}

impl ChatMessage {
    /// Creates a message from its speaker and text.
    pub fn new(role: ChatRole, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
        }
    }

    /// Returns the speaker.
    pub fn role(&self) -> ChatRole {
        self.role
    }

    /// Returns the text as given to [`new`](ChatMessage::new).
    pub fn content(&self) -> &str {
        &self.content
    }
}

/// A GBNF grammar that constrains generation, with the name of its start
/// rule.
///
/// [`Grammar::new`] checks the text and the rule name;
/// [`schema_to_gbnf`](crate::schema_to_gbnf) builds one from a JSON
/// Schema.
///
/// # Examples
///
/// ```
/// use troupekit_local::{GenParams, Grammar};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let yes_no = Grammar::new(r#"root ::= "yes" | "no""#, "root")?;
/// let params = GenParams::default().with_grammar(Some(yes_no)).with_max_tokens(4);
/// assert!(params.grammar().is_some());
/// # Ok(())
/// # }
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grammar {
    gbnf: String,
    root: String,
}

impl Grammar {
    /// The longest grammar text accepted, in bytes: 256 KiB.
    pub const MAX_BYTES: usize = 256 * 1024;

    /// Checks and creates a grammar from GBNF text and the name of its
    /// start rule.
    ///
    /// The text is not parsed here; the model refuses GBNF it cannot
    /// parse when generation starts.
    ///
    /// # Errors
    ///
    /// Returns [`LocalError::Grammar`] when the text is empty or blank,
    /// above [`MAX_BYTES`](Grammar::MAX_BYTES) or holds a NUL byte, or when
    /// `root` is not 1 to 64 bytes of ASCII letters, digits, `-` and `_`.
    pub fn new(gbnf: &str, root: &str) -> Result<Self, LocalError> {
        if gbnf.trim().is_empty() {
            return Err(LocalError::Grammar("grammar text is empty".into()));
        }
        if gbnf.len() > Self::MAX_BYTES {
            return Err(LocalError::Grammar(format!(
                "grammar is {} bytes, limit {}",
                gbnf.len(),
                Self::MAX_BYTES
            )));
        }
        if gbnf.contains('\0') {
            return Err(LocalError::Grammar("grammar text holds a NUL byte".into()));
        }
        let root_ok = !root.is_empty()
            && root.len() <= ROOT_MAX_BYTES
            && root
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !root_ok {
            return Err(LocalError::Grammar(format!(
                "root rule name {root:?} is not a rule name"
            )));
        }
        Ok(Self {
            gbnf: gbnf.to_string(),
            root: root.to_string(),
        })
    }

    /// Returns the GBNF text, passed to the model unchanged: never blank,
    /// never above [`MAX_BYTES`](Grammar::MAX_BYTES), no NUL.
    pub fn gbnf(&self) -> &str {
        &self.gbnf
    }

    /// Returns the start rule name: 1 to 64 bytes of ASCII letters,
    /// digits, `-` and `_`.
    pub fn root(&self) -> &str {
        &self.root
    }
}

/// Settings for one [`LocalModel::generate`] call.
///
/// Defaults: 512 tokens, temperature 0.7, top-p 0.95, seed `0x5452_4B54`,
/// no stop strings, no grammar, no confidence, end of text allowed and no
/// cancel flag. Change them with the `with_*` setters.
///
/// # Examples
///
/// ```
/// use troupekit_local::GenParams;
///
/// let params = GenParams::default()
///     .with_max_tokens(128)
///     .with_temperature(0.0)
///     .with_stop(vec!["\n\n".to_string()]);
/// assert_eq!(params.max_tokens(), 128);
/// assert_eq!(params.top_p(), 0.95);
/// ```
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct GenParams {
    max_tokens: usize,
    temperature: f32,
    top_p: f32,
    seed: u32,
    stop: Vec<String>,
    grammar: Option<Grammar>,
    confidence: bool,
    ban_eos: bool,
    cancel: Option<Arc<AtomicBool>>,
}

impl Default for GenParams {
    fn default() -> Self {
        Self {
            max_tokens: MAX_TOKENS_DEFAULT,
            temperature: TEMPERATURE_DEFAULT,
            top_p: TOP_P_DEFAULT,
            seed: SEED_DEFAULT,
            stop: Vec::new(),
            grammar: None,
            confidence: false,
            ban_eos: false,
            cancel: None,
        }
    }
}

impl GenParams {
    /// Sets the most tokens generated in this call, 512 by default; the
    /// model also stops at its context limit.
    pub fn with_max_tokens(mut self, max_tokens: usize) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// Sets the sampling temperature, 0.7 by default; 0 picks the most
    /// likely token.
    ///
    /// The model refuses a negative or non-finite value when generation
    /// starts.
    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = temperature;
        self
    }

    /// Sets the nucleus sampling share, 0.95 by default.
    ///
    /// Valid from 0 (exclusive) to 1; 1 keeps every token. The model
    /// refuses other values when generation starts.
    pub fn with_top_p(mut self, top_p: f32) -> Self {
        self.top_p = top_p;
        self
    }

    /// Sets the sampler seed, `0x5452_4B54` by default; the same seed,
    /// prompt and model give the same text.
    pub fn with_seed(mut self, seed: u32) -> Self {
        self.seed = seed;
        self
    }

    /// Sets strings that end generation when they appear, none by default;
    /// the stop string is not part of the returned text.
    pub fn with_stop(mut self, stop: Vec<String>) -> Self {
        self.stop = stop;
        self
    }

    /// Sets the grammar every generated token must follow, none by
    /// default; tool calls and structured output use it.
    pub fn with_grammar(mut self, grammar: Option<Grammar>) -> Self {
        self.grammar = grammar;
        self
    }

    /// Asks for [`Generation::mean_logprob`], false by default.
    ///
    /// It costs one softmax over the vocabulary per token.
    pub fn with_confidence(mut self, confidence: bool) -> Self {
        self.confidence = confidence;
        self
    }

    /// Bans end-of-text tokens, so the run reaches `max_tokens`; false by
    /// default.
    ///
    /// Meant for fixed-length runs such as benchmarks.
    pub fn with_ban_eos(mut self, ban_eos: bool) -> Self {
        self.ban_eos = ban_eos;
        self
    }

    /// Sets a flag that stops generation within one token once true, none
    /// by default; [`LocalChat`](crate::LocalChat) sets it when its future
    /// is dropped.
    pub fn with_cancel(mut self, cancel: Option<Arc<AtomicBool>>) -> Self {
        self.cancel = cancel;
        self
    }

    /// Returns the token limit of the call, 512 by default.
    pub fn max_tokens(&self) -> usize {
        self.max_tokens
    }

    /// Returns the sampling temperature, 0.7 by default.
    pub fn temperature(&self) -> f32 {
        self.temperature
    }

    /// Returns the nucleus sampling share, 0.95 by default.
    pub fn top_p(&self) -> f32 {
        self.top_p
    }

    /// Returns the sampler seed, `0x5452_4B54` by default.
    pub fn seed(&self) -> u32 {
        self.seed
    }

    /// Returns the stop strings, empty by default.
    pub fn stop(&self) -> &[String] {
        &self.stop
    }

    /// Returns the grammar, if any; none by default.
    pub fn grammar(&self) -> Option<&Grammar> {
        self.grammar.as_ref()
    }

    /// Returns whether [`Generation::mean_logprob`] is computed, false by
    /// default.
    pub fn confidence(&self) -> bool {
        self.confidence
    }

    /// Returns whether end-of-text tokens are banned, false by default.
    pub fn ban_eos(&self) -> bool {
        self.ban_eos
    }

    /// Returns the cancel flag, if any; none by default.
    pub fn cancel(&self) -> Option<&Arc<AtomicBool>> {
        self.cancel.as_ref()
    }
}

/// Why a generation ended.
///
/// A full context is an error ([`LocalError::ContextFull`]), not a stop.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenStop {
    /// The model produced an end-of-text token.
    EndOfText,
    /// The run reached [`GenParams::max_tokens`].
    MaxTokens,
    /// A stop string appeared or the token callback returned
    /// [`Flow::Stop`].
    Stop,
    /// The cancel flag was set.
    Cancelled,
}

/// Speed and memory of one call: prefill and decode tokens per second,
/// time to first token, peak resident memory when the platform reports
/// it, and prompt tokens reused from the cache; all zero by default.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LocalMetrics {
    prefill_tokens_per_second: f64,
    decode_tokens_per_second: f64,
    time_to_first_token_ms: f64,
    peak_ram_bytes: Option<u64>,
    reused_prefix_tokens: usize,
}

impl LocalMetrics {
    /// Sets the prompt processing speed in tokens per second, a finite
    /// value at least 0.
    pub fn with_prefill_tokens_per_second(mut self, value: f64) -> Self {
        self.prefill_tokens_per_second = value;
        self
    }

    /// Sets the generation speed in tokens per second, a finite value at
    /// least 0.
    pub fn with_decode_tokens_per_second(mut self, value: f64) -> Self {
        self.decode_tokens_per_second = value;
        self
    }

    /// Sets the time from the call to the first token in milliseconds, a
    /// finite value at least 0.
    pub fn with_time_to_first_token_ms(mut self, value: f64) -> Self {
        self.time_to_first_token_ms = value;
        self
    }

    /// Sets the peak resident memory of the process in bytes, `None` where
    /// the platform has no query.
    pub fn with_peak_ram_bytes(mut self, value: Option<u64>) -> Self {
        self.peak_ram_bytes = value;
        self
    }

    /// Sets how many prompt tokens came from the cache instead of
    /// decoding, at most the prompt length.
    pub fn with_reused_prefix_tokens(mut self, value: usize) -> Self {
        self.reused_prefix_tokens = value;
        self
    }

    /// Returns the prompt processing speed in tokens per second.
    pub fn prefill_tokens_per_second(&self) -> f64 {
        self.prefill_tokens_per_second
    }

    /// Returns the generation speed in tokens per second.
    pub fn decode_tokens_per_second(&self) -> f64 {
        self.decode_tokens_per_second
    }

    /// Returns the time to the first token in milliseconds.
    pub fn time_to_first_token_ms(&self) -> f64 {
        self.time_to_first_token_ms
    }

    /// Returns the peak resident memory in bytes, when known.
    pub fn peak_ram_bytes(&self) -> Option<u64> {
        self.peak_ram_bytes
    }

    /// Returns how many prompt tokens were reused from the cache.
    pub fn reused_prefix_tokens(&self) -> usize {
        self.reused_prefix_tokens
    }
}

/// The result of one [`LocalModel::generate`] call: text, generated token
/// count, why it stopped, the mean token log-probability when asked for,
/// and the call's metrics.
///
/// [`LocalModel`] implementations build it with [`Generation::new`].
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct Generation {
    text: String,
    tokens: usize,
    stop: GenStop,
    mean_logprob: Option<f64>,
    metrics: LocalMetrics,
}

impl Generation {
    /// Creates a result from text, token count, stop reason, mean
    /// log-probability (`None` unless asked for) and metrics.
    ///
    /// # Panics
    ///
    /// Panics when `mean_logprob` is above 0 or NaN.
    pub fn new(
        text: String,
        tokens: usize,
        stop: GenStop,
        mean_logprob: Option<f64>,
        metrics: LocalMetrics,
    ) -> Self {
        if let Some(lp) = mean_logprob {
            assert!(lp <= 0.0, "a mean log-probability is at most 0");
        }
        Self {
            text,
            tokens,
            stop,
            mean_logprob,
            metrics,
        }
    }

    /// Returns the generated text, stop string excluded.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Returns how many tokens were generated.
    pub fn tokens(&self) -> usize {
        self.tokens
    }

    /// Returns why generation ended.
    pub fn stop(&self) -> GenStop {
        self.stop
    }

    /// Returns the mean token log-probability, at most 0; `None` unless
    /// [`GenParams::confidence`] was true.
    pub fn mean_logprob(&self) -> Option<f64> {
        self.mean_logprob
    }

    /// Returns the call's speed and memory figures.
    pub fn metrics(&self) -> &LocalMetrics {
        &self.metrics
    }
}

/// What a token callback tells [`LocalModel::generate`]: keep going or
/// stop now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// Keep generating.
    Continue,
    /// End the run with [`GenStop::Stop`].
    Stop,
}

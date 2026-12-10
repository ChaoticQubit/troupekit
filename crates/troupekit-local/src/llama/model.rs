use super::ffi;
use super::metrics;
use super::pooling::Pooling;
use super::sampler::Sampler;
use super::text::Gen;
use crate::error::LocalError;
use crate::model::{ChatMessage, Flow, GenParams, GenStop, Generation, LocalInfo, LocalModel};
use std::ffi::{CString, c_char};
use std::io::Read;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;
use troupekit_trace::Trace;

const CONTEXT_DEFAULT: usize = 4_096;
const THREADS_MAX: usize = 8;
const BATCH_MAX: usize = 512;
const FILE_MAX_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const TEXT_MAX_BYTES: usize = 64 * 1024 * 1024;
const GGUF_MAGIC: &[u8; 4] = b"GGUF";
const DECODE_NO_SLOT: i32 = 1;

/// Load settings for [`LlamaModel::load`].
///
/// Defaults: context 4 096 tokens, all layers on the GPU with Metal or
/// Vulkan and none on CPU, half the cores (1 to 8) as threads, mmap on,
/// embeddings off. Change them with the `with_*` setters.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlamaSettings {
    context: usize,
    gpu_layers: i32,
    threads: usize,
    mmap: bool,
    embeddings: bool,
}

impl Default for LlamaSettings {
    fn default() -> Self {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        let gpu = cfg!(any(
            target_os = "macos",
            target_os = "ios",
            feature = "llama-vulkan"
        ));
        Self {
            context: CONTEXT_DEFAULT,
            gpu_layers: if gpu { -1 } else { 0 },
            threads: (cores / 2).clamp(1, THREADS_MAX),
            mmap: true,
            embeddings: false,
        }
    }
}

impl LlamaSettings {
    /// Sets the context length in tokens, 4 096 by default; the model's own
    /// context caps it.
    ///
    /// [`LlamaModel::load`] refuses a value below 16.
    pub fn with_context(mut self, context: usize) -> Self {
        self.context = context;
        self
    }

    /// Sets how many layers go to the GPU; negative means all and 0 keeps
    /// the model on the CPU.
    ///
    /// The default is all on Metal and Vulkan builds, 0 otherwise.
    pub fn with_gpu_layers(mut self, gpu_layers: i32) -> Self {
        self.gpu_layers = gpu_layers;
        self
    }

    /// Sets the inference threads, half of the available cores (1 to 8)
    /// by default.
    ///
    /// [`LlamaModel::load`] refuses a value outside 1 to 256.
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }

    /// Sets whether the file is memory-mapped instead of read, true by
    /// default; mapping keeps resident memory low.
    pub fn with_mmap(mut self, mmap: bool) -> Self {
        self.mmap = mmap;
        self
    }

    /// Lets [`embed`](LocalModel::embed) run on this model with the pooling
    /// its GGUF declares, false by default.
    ///
    /// Each text is then decoded as one batch the size of the context. A
    /// rank-pooled model is refused at load.
    /// [`LocalInfo::embedding_dims`] is 0 unless this is set.
    pub fn with_embeddings(mut self, embeddings: bool) -> Self {
        self.embeddings = embeddings;
        self
    }

    /// Returns the requested context length in tokens, 4 096 by default.
    pub fn context(&self) -> usize {
        self.context
    }

    /// Returns the GPU layer count; negative means all.
    ///
    /// The default is all on Metal and Vulkan builds, 0 otherwise.
    pub fn gpu_layers(&self) -> i32 {
        self.gpu_layers
    }

    /// Returns the inference thread count, half of the available cores
    /// (1 to 8) by default.
    pub fn threads(&self) -> usize {
        self.threads
    }

    /// Returns whether the file is memory-mapped, true by default.
    pub fn mmap(&self) -> bool {
        self.mmap
    }

    /// Returns whether [`embed`](LocalModel::embed) is allowed, false by
    /// default.
    pub fn embeddings(&self) -> bool {
        self.embeddings
    }
}

struct State {
    ctx: NonNull<ffi::TkCtx>,
    cached: Vec<i32>,
}

thread_local! {
    static HELD: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The locked state of one model, recorded as held by this thread until
/// dropped, so a call on the same model from inside a token callback is
/// refused instead of waiting on its own lock. Derefs to the `State`.
struct Held<'a> {
    guard: MutexGuard<'a, State>,
    key: usize,
}

impl std::ops::Deref for Held<'_> {
    type Target = State;

    /// Returns the locked state, valid while the lock is held; never
    /// blocks.
    fn deref(&self) -> &State {
        &self.guard
    }
}

impl std::ops::DerefMut for Held<'_> {
    /// Returns the locked state mutably, valid while the lock is held;
    /// never blocks.
    fn deref_mut(&mut self) -> &mut State {
        &mut self.guard
    }
}

impl Drop for Held<'_> {
    /// Removes this model from the thread's held list before the lock is
    /// released; the entry must be there, since `lock` pushed it.
    fn drop(&mut self) {
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            let at = held
                .iter()
                .rposition(|k| *k == self.key)
                .expect("a held model is on this thread's list");
            held.remove(at);
        });
    }
}

/// A GGUF model run in-process by llama.cpp, with every input checked
/// before it reaches C.
///
/// Implements [`LocalModel`]; wrap it in an `Arc` and hand it to
/// [`LocalChat`](crate::LocalChat) to run an agent on device. It is `Send`
/// and `Sync`: the model pointer is read-only after load and the tokenizer
/// API is thread safe (`llama.h:1265`), while the one context is used only
/// under a mutex, which serialises generate, score and embed.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
/// use troupekit_local::llama::{LlamaModel, LlamaSettings};
/// use troupekit_local::{Flow, GenParams, LocalModel};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let settings = LlamaSettings::default().with_context(8_192);
/// let model = LlamaModel::load(Path::new("models/model.gguf"), settings)?;
///
/// let prompt = model.tokenize("The capital of France is", false)?;
/// let params = GenParams::default().with_max_tokens(16);
/// let generation = model.generate(&prompt, &params, &mut |_piece: &str| Flow::Continue)?;
/// println!("{}", generation.text());
/// # Ok(())
/// # }
/// ```
pub struct LlamaModel {
    model: NonNull<ffi::TkModel>,
    state: Mutex<State>,
    reset_pending: AtomicBool,
    info: LocalInfo,
    n_ctx: usize,
    n_batch: usize,
    embeddings: bool,
    pooling: Pooling,
}

// SAFETY: the model pointer is only read after load, and the context is only touched through the state mutex, so moving the owner to another thread is sound.
unsafe impl Send for LlamaModel {}
// SAFETY: shared calls only read the model, whose tokenizer API is thread safe (llama.h:1265), and every context call runs under the state mutex.
unsafe impl Sync for LlamaModel {}

impl std::fmt::Debug for LlamaModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlamaModel")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl Drop for LlamaModel {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|p| p.into_inner());
        // SAFETY: &mut self proves no call is running, both pointers came from load and are freed only here, and the context goes before its model as the shim requires.
        unsafe {
            ffi::tk_ctx_free(state.ctx.as_ptr());
            ffi::tk_model_free(self.model.as_ptr());
        }
    }
}

impl LlamaModel {
    /// Loads a GGUF file and creates its one inference context.
    ///
    /// The context is the smaller of the requested one and the model's
    /// trained context. The llama.cpp backends are initialized on the
    /// first load.
    ///
    /// # Errors
    ///
    /// Returns [`LocalError::Load`] naming the reason when the context is
    /// below 16 tokens or the threads are outside 1 to 256; when the path
    /// holds a NUL byte (or, off Unix, is not UTF-8), is not a regular
    /// file, is above 64 GiB, cannot be read or does not start with the
    /// GGUF magic; when llama.cpp refuses the file, reports a context,
    /// vocabulary or embedding size of 0 or less, or cannot create a
    /// context; and, with embeddings on, when the model's embedding and
    /// output widths differ or its pooling gives no vector (rank or
    /// unknown).
    pub fn load(path: &Path, settings: LlamaSettings) -> Result<Self, LocalError> {
        if settings.context < 16 {
            return Err(LocalError::Load(format!(
                "context {} is below 16 tokens",
                settings.context
            )));
        }
        if settings.threads == 0 || settings.threads > 256 {
            return Err(LocalError::Load(format!(
                "threads {} is outside 1 to 256",
                settings.threads
            )));
        }
        let c_path = path_to_cstring(path)?;
        check_gguf_file(path)?;
        super::init_backend();
        // SAFETY: the backends are initialized and c_path is a NUL-terminated CString that outlives the call.
        let raw = unsafe {
            ffi::tk_model_load(
                c_path.as_ptr(),
                settings.gpu_layers,
                i32::from(settings.mmap),
            )
        };
        let model = NonNull::new(raw)
            .ok_or_else(|| LocalError::Load(format!("llama.cpp refused {}", path.display())))?;
        // SAFETY: model is the non-null model tk_model_load just returned, and these getters only read it.
        let (train, vocab, embd, template) = unsafe {
            (
                ffi::tk_model_n_ctx_train(model.as_ptr()),
                ffi::tk_model_n_vocab(model.as_ptr()),
                ffi::tk_model_n_embd_out(model.as_ptr()),
                ffi::tk_model_has_template(model.as_ptr()),
            )
        };
        let free_model = |message: String| {
            // SAFETY: each caller returns right after, so the model is freed once, never used again, and any context of it was freed first.
            unsafe { ffi::tk_model_free(model.as_ptr()) };
            LocalError::Load(message)
        };
        if train <= 0 || vocab <= 0 || embd <= 0 {
            return Err(free_model(format!(
                "model reports context {train}, vocabulary {vocab}, embedding {embd}"
            )));
        }
        if settings.embeddings {
            // SAFETY: model is the live model loaded above, and the getter only reads it.
            let n_embd = unsafe { ffi::tk_model_n_embd(model.as_ptr()) };
            if let Err(m) = super::width::embedding_width(n_embd, embd) {
                return Err(free_model(m));
            }
        }
        let n_ctx = settings.context.min(train as usize);
        let n_batch = if settings.embeddings {
            n_ctx
        } else {
            n_ctx.min(BATCH_MAX)
        };
        let threads = i32::try_from(settings.threads).expect("threads checked at most 256");
        // SAFETY: model is the live model loaded above, and the sizes and thread count are checked to fit their C types.
        let ctx_raw = unsafe {
            ffi::tk_ctx_new(
                model.as_ptr(),
                u32::try_from(n_ctx).map_err(|_| free_model("context too large".into()))?,
                u32::try_from(n_batch).map_err(|_| free_model("batch too large".into()))?,
                threads,
                0,
                i32::from(settings.embeddings),
            )
        };
        let Some(ctx) = NonNull::new(ctx_raw) else {
            return Err(free_model("llama.cpp could not create a context".into()));
        };
        let pooling = if settings.embeddings {
            // SAFETY: ctx is the non-null context tk_ctx_new just returned, not yet shared with any other thread.
            let kind = unsafe { ffi::tk_pooling_type(ctx.as_ptr()) };
            match super::pooling::embedding_pooling(kind) {
                Ok(pooling) => pooling,
                Err(m) => {
                    // SAFETY: ctx is freed once here, before its model, and is never used again on this error path.
                    unsafe { ffi::tk_ctx_free(ctx.as_ptr()) };
                    return Err(free_model(m));
                }
            }
        } else {
            Pooling::TokenMean
        };
        // SAFETY: ctx is the live context created above, not yet shared, and the getter only reads it.
        let actual = unsafe { ffi::tk_ctx_n_ctx(ctx.as_ptr()) } as usize;
        let n_ctx = n_ctx.min(actual);
        let n_batch = n_batch.min(n_ctx);
        assert!(
            n_ctx > 0 && n_batch > 0,
            "context and batch hold at least one token"
        );
        let dims = if settings.embeddings {
            embd as usize
        } else {
            0
        };
        Ok(Self {
            model,
            state: Mutex::new(State {
                ctx,
                cached: Vec::new(),
            }),
            reset_pending: AtomicBool::new(false),
            info: LocalInfo::new(n_ctx, vocab as usize, dims, template == 1),
            n_ctx,
            n_batch,
            embeddings: settings.embeddings,
            pooling,
        })
    }

    fn lock(&self) -> Result<Held<'_>, LocalError> {
        let key = self as *const LlamaModel as usize;
        if HELD.with(|held| held.borrow().contains(&key)) {
            return Err(LocalError::Unsupported(
                "a call on the same model from inside its own token callback",
            ));
        }
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                clear(&mut guard);
                self.state.clear_poison();
                guard
            }
        };
        if self.reset_pending.swap(false, Ordering::SeqCst) {
            clear(&mut guard);
        }
        HELD.with(|held| held.borrow_mut().push(key));
        Ok(Held { guard, key })
    }

    fn check_tokens(&self, tokens: &[u32]) -> Result<Vec<i32>, LocalError> {
        let vocab = self.info.vocab_size();
        tokens
            .iter()
            .map(|t| {
                if (*t as usize) < vocab {
                    Ok(*t as i32)
                } else {
                    Err(LocalError::Tokenize(format!(
                        "token {t} is outside the vocabulary of {vocab}"
                    )))
                }
            })
            .collect()
    }

    fn piece(&self, token: i32) -> Vec<u8> {
        let mut buf = vec![0u8; 64];
        for _ in 0..2 {
            let cap = i32::try_from(buf.len()).expect("piece buffer is small");
            // SAFETY: the model is live for &self, its tokenizer API is thread safe, and buf has room for cap bytes the call may write.
            let n = unsafe {
                ffi::tk_token_piece(
                    self.model.as_ptr(),
                    token,
                    buf.as_mut_ptr().cast::<c_char>(),
                    cap,
                )
            };
            if n >= 0 {
                buf.truncate(n as usize);
                return buf;
            }
            buf.resize(n.unsigned_abs() as usize, 0);
        }
        Vec::new()
    }

    fn decode(
        &self,
        state: &mut State,
        tokens: &[i32],
        all_logits: bool,
    ) -> Result<(), LocalError> {
        for chunk in tokens.chunks(self.n_batch) {
            let pos = i32::try_from(state.cached.len()).expect("positions stay below the context");
            let n = i32::try_from(chunk.len()).expect("a chunk is at most one context");
            // SAFETY: &mut State proves the caller holds the state lock, and chunk holds n token ids, at most n_batch, all checked against the vocabulary.
            let rc = unsafe {
                ffi::tk_decode_batch(
                    state.ctx.as_ptr(),
                    chunk.as_ptr(),
                    n,
                    pos,
                    i32::from(all_logits),
                )
            };
            if rc != 0 {
                // SAFETY: the context is live and &mut State proves the caller holds the state lock.
                unsafe { ffi::tk_kv_clear(state.ctx.as_ptr()) };
                state.cached.clear();
                return Err(if rc == DECODE_NO_SLOT {
                    LocalError::ContextFull {
                        needed: pos as usize + chunk.len(),
                        limit: self.n_ctx,
                    }
                } else {
                    LocalError::Decode(format!("llama_process returned {rc}"))
                });
            }
            state.cached.extend_from_slice(chunk);
        }
        Ok(())
    }

    fn reuse_prefix(&self, state: &mut State, prompt: &[i32]) -> usize {
        let mut keep = state
            .cached
            .iter()
            .zip(prompt)
            .take_while(|(a, b)| a == b)
            .count();
        if keep == prompt.len() {
            keep -= 1;
        }
        if keep < state.cached.len() {
            // SAFETY: the context is live, &mut State proves the caller holds the state lock, and keep is below the cached length, which fits the context.
            let trimmed = unsafe { ffi::tk_kv_trim(state.ctx.as_ptr(), keep as i32) } == 1;
            if trimmed {
                state.cached.truncate(keep);
            } else {
                // SAFETY: the context is live and &mut State proves the caller holds the state lock.
                unsafe { ffi::tk_kv_clear(state.ctx.as_ptr()) };
                state.cached.clear();
                keep = 0;
            }
        }
        assert_eq!(
            state.cached.len(),
            keep,
            "cache holds exactly the reused prefix"
        );
        keep
    }

    fn logits_row(&self, ctx: NonNull<ffi::TkCtx>, idx: i32) -> Result<&[f32], LocalError> {
        // SAFETY: every caller passes its model's live context while holding the state lock, right after a decode that produced logits.
        let ptr = unsafe { ffi::tk_logits(ctx.as_ptr(), idx) };
        if ptr.is_null() {
            return Err(LocalError::Decode(format!("no logits for output {idx}")));
        }
        // SAFETY: ptr is non-null and points at n_vocab floats owned by the context, and every caller reads the row under the state lock before the next decode.
        Ok(unsafe { std::slice::from_raw_parts(ptr, self.info.vocab_size()) })
    }
}

impl LocalModel for LlamaModel {
    fn info(&self) -> &LocalInfo {
        &self.info
    }

    fn tokenize(&self, text: &str, special: bool) -> Result<Vec<u32>, LocalError> {
        if text.contains('\0') {
            return Err(LocalError::Tokenize("text holds a NUL byte".into()));
        }
        if text.len() > TEXT_MAX_BYTES {
            return Err(LocalError::Tokenize(format!(
                "text is {} bytes, limit {TEXT_MAX_BYTES}",
                text.len()
            )));
        }
        let len = i32::try_from(text.len()).expect("text at most 64 MiB");
        let mut out = vec![0i32; text.len() + 8];
        for _ in 0..2 {
            let cap = i32::try_from(out.len())
                .map_err(|_| LocalError::Tokenize("too many tokens".into()))?;
            // SAFETY: the model is live for &self with a thread-safe tokenizer, text is len bytes with no NUL, and out has room for cap ids.
            let n = unsafe {
                ffi::tk_tokenize(
                    self.model.as_ptr(),
                    text.as_ptr().cast::<c_char>(),
                    len,
                    out.as_mut_ptr(),
                    cap,
                    1,
                    i32::from(special),
                )
            };
            if n == i32::MIN {
                return Err(LocalError::Tokenize("token count overflows".into()));
            }
            if n >= 0 {
                out.truncate(n as usize);
                return out
                    .iter()
                    .map(|t| {
                        u32::try_from(*t).map_err(|_| LocalError::Tokenize("negative token".into()))
                    })
                    .collect();
            }
            out.resize(n.unsigned_abs() as usize, 0);
        }
        Err(LocalError::Tokenize(
            "token buffer size did not settle".into(),
        ))
    }

    fn detokenize(&self, tokens: &[u32]) -> Result<String, LocalError> {
        let ids = self.check_tokens(tokens)?;
        if ids.is_empty() {
            return Ok(String::new());
        }
        let n_tokens =
            i32::try_from(ids.len()).map_err(|_| LocalError::Tokenize("too many tokens".into()))?;
        let mut buf = vec![0u8; ids.len().saturating_mul(8).saturating_add(16)];
        for _ in 0..2 {
            let cap = i32::try_from(buf.len())
                .map_err(|_| LocalError::Tokenize("text too large".into()))?;
            // SAFETY: the model is live for &self with a thread-safe tokenizer, ids holds n_tokens ids checked against the vocabulary, and buf has room for cap bytes.
            let n = unsafe {
                ffi::tk_detokenize(
                    self.model.as_ptr(),
                    ids.as_ptr(),
                    n_tokens,
                    buf.as_mut_ptr().cast::<c_char>(),
                    cap,
                )
            };
            if n >= 0 {
                buf.truncate(n as usize);
                return Ok(String::from_utf8_lossy(&buf).into_owned());
            }
            let need = n.unsigned_abs() as usize;
            if need > TEXT_MAX_BYTES {
                return Err(LocalError::Tokenize(format!(
                    "text would be {need} bytes, limit {TEXT_MAX_BYTES}"
                )));
            }
            buf.resize(need, 0);
        }
        Err(LocalError::Tokenize(
            "text buffer size did not settle".into(),
        ))
    }

    fn render_chat(&self, msgs: &[ChatMessage], add_assistant: bool) -> Result<String, LocalError> {
        if !self.info.chat_template() {
            return Err(LocalError::Unsupported("chat template"));
        }
        if msgs.is_empty() {
            return Err(LocalError::Tokenize("no messages to render".into()));
        }
        let total: usize = msgs.iter().map(|m| m.content().len() + 16).sum();
        if total > TEXT_MAX_BYTES {
            return Err(LocalError::Tokenize(format!(
                "messages are {total} bytes, limit {TEXT_MAX_BYTES}"
            )));
        }
        let to_c = |s: &str| {
            CString::new(s).map_err(|_| LocalError::Tokenize("message holds a NUL byte".into()))
        };
        let roles = msgs
            .iter()
            .map(|m| to_c(m.role().as_str()))
            .collect::<Result<Vec<_>, _>>()?;
        let contents = msgs
            .iter()
            .map(|m| to_c(m.content()))
            .collect::<Result<Vec<_>, _>>()?;
        let role_ptrs: Vec<*const c_char> = roles.iter().map(|c| c.as_ptr()).collect();
        let content_ptrs: Vec<*const c_char> = contents.iter().map(|c| c.as_ptr()).collect();
        let mut buf = vec![0u8; total.saturating_mul(2).saturating_add(256)];
        for _ in 0..2 {
            let cap = i32::try_from(buf.len())
                .map_err(|_| LocalError::Tokenize("prompt too large".into()))?;
            // SAFETY: the model is live for &self and only read, both pointer arrays hold msgs.len() NUL-terminated strings owned by roles and contents, and buf has room for cap bytes.
            let n = unsafe {
                ffi::tk_chat_template_apply(
                    self.model.as_ptr(),
                    role_ptrs.as_ptr(),
                    content_ptrs.as_ptr(),
                    msgs.len(),
                    i32::from(add_assistant),
                    buf.as_mut_ptr().cast::<c_char>(),
                    cap,
                )
            };
            if n < 0 {
                return Err(LocalError::Unsupported("chat template"));
            }
            let n = n as usize;
            if n > TEXT_MAX_BYTES {
                return Err(LocalError::Tokenize(format!(
                    "prompt would be {n} bytes, limit {TEXT_MAX_BYTES}"
                )));
            }
            if n <= buf.len() {
                buf.truncate(n);
                return String::from_utf8(buf)
                    .map_err(|_| LocalError::Tokenize("template output is not UTF-8".into()));
            }
            buf.resize(n, 0);
        }
        Err(LocalError::Tokenize(
            "prompt buffer size did not settle".into(),
        ))
    }

    fn generate(
        &self,
        prompt: &[u32],
        params: &GenParams,
        on_token: &mut dyn FnMut(&str) -> Flow,
    ) -> Result<Generation, LocalError> {
        let mut span = troupekit_trace::trace_span!(
            Trace::Models,
            "model.local",
            op = "generate",
            prompt_tokens = prompt.len() as u64,
            max_tokens = params.max_tokens() as u64
        );
        let result = self.generate_inner(prompt, params, on_token);
        match &result {
            Ok(g) => {
                let m = g.metrics();
                span.record("tokens", g.tokens() as u64);
                span.record("stop", format!("{:?}", g.stop()));
                span.record("prefill_tps", m.prefill_tokens_per_second());
                span.record("decode_tps", m.decode_tokens_per_second());
                span.record("ttft_ms", m.time_to_first_token_ms());
                span.record("reused_tokens", m.reused_prefix_tokens() as u64);
                if let Some(b) = m.peak_ram_bytes() {
                    span.record("peak_ram_bytes", b);
                }
            }
            Err(e) => {
                span.fail("local generate failed");
                span.record("error", troupekit_trace::content(e.to_string()));
            }
        }
        result
    }

    fn score(&self, tokens: &[u32]) -> Result<f64, LocalError> {
        let mut span = troupekit_trace::trace_span!(
            Trace::Models,
            "model.local",
            op = "score",
            tokens = tokens.len() as u64
        );
        let result = self.score_inner(tokens);
        match &result {
            Ok(sum) => span.record("logprob_sum", *sum),
            Err(e) => {
                span.fail("local score failed");
                span.record("error", troupekit_trace::content(e.to_string()));
            }
        }
        result
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, LocalError> {
        if !self.embeddings {
            return Err(LocalError::Unsupported("embeddings"));
        }
        let token_lists = texts
            .iter()
            .map(|t| self.tokenize(t, false))
            .collect::<Result<Vec<_>, _>>()?;
        // SAFETY: the model is live for &self, and the getter only reads it.
        let dims = unsafe { ffi::tk_model_n_embd_out(self.model.as_ptr()) } as usize;
        assert_eq!(
            dims,
            self.info.embedding_dims(),
            "rows are read at the width checked at load"
        );
        let mut state = self.lock()?;
        let ctx = state.ctx;
        // SAFETY: ctx is this model's live context and the state lock is held for the rest of the call.
        unsafe { ffi::tk_set_embeddings(ctx.as_ptr(), 1) };
        let result = token_lists
            .iter()
            .map(|tokens| self.embed_one(&mut state, tokens, dims))
            .collect();
        // SAFETY: ctx is this model's live context and the state lock is still held.
        unsafe {
            ffi::tk_set_embeddings(ctx.as_ptr(), 0);
            ffi::tk_kv_clear(ctx.as_ptr());
        }
        state.cached.clear();
        result
    }

    fn reset(&self) {
        self.reset_pending.store(true, Ordering::SeqCst);
        if let Ok(mut state) = self.state.try_lock() {
            if self.reset_pending.swap(false, Ordering::SeqCst) {
                clear(&mut state);
            }
        }
    }
}

impl LlamaModel {
    fn generate_inner(
        &self,
        prompt: &[u32],
        params: &GenParams,
        on_token: &mut dyn FnMut(&str) -> Flow,
    ) -> Result<Generation, LocalError> {
        let started = Instant::now();
        let prompt = self.check_tokens(prompt)?;
        if prompt.is_empty() {
            return Err(LocalError::Tokenize("prompt is empty".into()));
        }
        if prompt.len() >= self.n_ctx {
            return Err(LocalError::ContextFull {
                needed: prompt.len() + 1,
                limit: self.n_ctx,
            });
        }
        let fixed_end = prompt.len().saturating_add(params.max_tokens());
        if params.ban_eos() && fixed_end > self.n_ctx {
            return Err(LocalError::ContextFull {
                needed: fixed_end,
                limit: self.n_ctx,
            });
        }
        let mut sampler = Sampler::new(self.model, params)?;
        let mut state = self.lock()?;
        let ctx = state.ctx;
        let reused = self.reuse_prefix(&mut state, &prompt);
        // SAFETY: ctx is this model's live context and the state lock is held for the rest of the call.
        unsafe { ffi::tk_perf_reset(ctx.as_ptr()) };
        let cancelled = || params.cancel().is_some_and(|c| c.load(Ordering::SeqCst));
        for chunk in prompt[reused..].chunks(self.n_batch) {
            if cancelled() {
                let metrics = metrics::collect(ctx, 0.0, reused);
                return Ok(Generation::new(
                    String::new(),
                    0,
                    GenStop::Cancelled,
                    None,
                    metrics,
                ));
            }
            self.decode(&mut state, chunk, false)?;
        }
        let mut text = Gen::new(params.stop());
        let mut generated = 0usize;
        let mut logprob_sum = 0.0f64;
        let mut ttft_ms = 0.0f64;
        let mut stop = GenStop::MaxTokens;
        while generated < params.max_tokens() {
            if cancelled() {
                stop = GenStop::Cancelled;
                break;
            }
            if state.cached.len() >= self.n_ctx {
                return Err(LocalError::ContextFull {
                    needed: state.cached.len() + 1,
                    limit: self.n_ctx,
                });
            }
            let token = sampler.sample(ctx);
            if generated == 0 {
                ttft_ms = started.elapsed().as_secs_f64() * 1_000.0;
            }
            if token < 0 || token as usize >= self.info.vocab_size() {
                return Err(LocalError::Decode(format!(
                    "sampler returned token {token}"
                )));
            }
            // SAFETY: the model is live for &self and only read, and token was checked to be inside the vocabulary just above.
            if !params.ban_eos() && unsafe { ffi::tk_is_eog(self.model.as_ptr(), token) } == 1 {
                stop = GenStop::EndOfText;
                break;
            }
            if params.confidence() {
                logprob_sum += log_softmax_at(self.logits_row(ctx, -1)?, token as usize);
            }
            generated += 1;
            let step = text.push(&self.piece(token), on_token);
            if step != Flow::Continue {
                stop = GenStop::Stop;
                break;
            }
            self.decode(&mut state, &[token], false)?;
        }
        if stop != GenStop::Stop
            && text.finish(on_token) == Flow::Stop
            && stop != GenStop::Cancelled
        {
            stop = GenStop::Stop;
        }
        let mean = (params.confidence() && generated > 0)
            .then(|| (logprob_sum / generated as f64).min(0.0))
            .filter(|m| m.is_finite());
        let metrics = metrics::collect(ctx, ttft_ms, reused);
        Ok(Generation::new(
            text.into_text(),
            generated,
            stop,
            mean,
            metrics,
        ))
    }

    fn score_inner(&self, tokens: &[u32]) -> Result<f64, LocalError> {
        let ids = self.check_tokens(tokens)?;
        if ids.len() < 2 {
            return Ok(0.0);
        }
        if ids.len() > self.n_ctx {
            return Err(LocalError::ContextFull {
                needed: ids.len(),
                limit: self.n_ctx,
            });
        }
        let mut state = self.lock()?;
        let ctx = state.ctx;
        // SAFETY: ctx is this model's live context and the state lock is held for the rest of the call.
        unsafe { ffi::tk_kv_clear(ctx.as_ptr()) };
        state.cached.clear();
        let mut sum = 0.0f64;
        let mut scored = 0usize;
        for chunk in ids.chunks(self.n_batch) {
            let base = state.cached.len();
            self.decode(&mut state, chunk, true)?;
            for i in 0..chunk.len() {
                let target = base + i + 1;
                if target < ids.len() {
                    let row = i32::try_from(i).expect("row inside a batch");
                    sum += log_softmax_at(self.logits_row(ctx, row)?, ids[target] as usize);
                    scored += 1;
                }
            }
        }
        assert_eq!(
            scored,
            ids.len() - 1,
            "every token after the first is scored"
        );
        Ok(sum.min(0.0))
    }

    fn embed_one(
        &self,
        state: &mut State,
        tokens: &[u32],
        dims: usize,
    ) -> Result<Vec<f32>, LocalError> {
        let ids = self.check_tokens(tokens)?;
        if ids.len() > self.n_ctx {
            return Err(LocalError::ContextFull {
                needed: ids.len(),
                limit: self.n_ctx,
            });
        }
        // SAFETY: the context is live and &mut State proves the caller holds the state lock.
        unsafe { ffi::tk_kv_clear(state.ctx.as_ptr()) };
        state.cached.clear();
        let mut sum = vec![0.0f32; dims];
        if ids.is_empty() {
            return Ok(sum);
        }
        assert!(
            ids.len() <= self.n_batch,
            "an embedding model decodes a whole context in one batch"
        );
        self.decode(state, &ids, true)?;
        if self.pooling == Pooling::Sequence {
            // SAFETY: the context is live, the caller holds the state lock, and the decode above ran with embeddings on.
            let ptr = unsafe { ffi::tk_embeddings_seq(state.ctx.as_ptr()) };
            if ptr.is_null() {
                return Err(LocalError::Decode("no pooled embedding".into()));
            }
            // SAFETY: ptr is non-null and points at n_embd floats owned by the context, and load checked n_embd equals dims; the slice is copied before the next decode.
            let pooled = unsafe { std::slice::from_raw_parts(ptr, dims) };
            sum.copy_from_slice(pooled);
        } else {
            for i in 0..ids.len() {
                // SAFETY: the context is live, the caller holds the state lock, and the decode above output all ids.len() rows, so i is a valid row.
                let ptr = unsafe { ffi::tk_embeddings(state.ctx.as_ptr(), i as i32) };
                if ptr.is_null() {
                    return Err(LocalError::Decode(format!("no embedding for output {i}")));
                }
                // SAFETY: ptr is non-null and points at n_embd_out floats owned by the context, which equals dims; the row is read before the next decode.
                let row = unsafe { std::slice::from_raw_parts(ptr, dims) };
                sum.iter_mut().zip(row).for_each(|(s, v)| *s += v);
            }
        }
        let norm = sum.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 && norm.is_finite() {
            sum.iter_mut().for_each(|x| *x /= norm);
        }
        Ok(sum)
    }
}

fn log_softmax_at(logits: &[f32], token: usize) -> f64 {
    assert!(token < logits.len(), "token inside the logits row");
    let max = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max) as f64;
    let sum: f64 = logits.iter().map(|l| (*l as f64 - max).exp()).sum();
    (logits[token] as f64 - max) - sum.ln()
}

fn path_to_cstring(path: &Path) -> Result<CString, LocalError> {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes = path
        .to_str()
        .ok_or_else(|| LocalError::Load(format!("path {} is not UTF-8", path.display())))?
        .as_bytes()
        .to_vec();
    CString::new(bytes).map_err(|_| LocalError::Load("model path holds a NUL byte".into()))
}

fn check_gguf_file(path: &Path) -> Result<(), LocalError> {
    let meta = std::fs::metadata(path)
        .map_err(|e| LocalError::Load(format!("{}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(LocalError::Load(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if meta.len() > FILE_MAX_BYTES {
        return Err(LocalError::Load(format!(
            "{} is {} bytes, limit {FILE_MAX_BYTES}",
            path.display(),
            meta.len()
        )));
    }
    let mut magic = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .map_err(|e| LocalError::Load(format!("{}: {e}", path.display())))?;
    if &magic != GGUF_MAGIC {
        return Err(LocalError::Load(format!(
            "{} is not a GGUF file",
            path.display()
        )));
    }
    Ok(())
}

fn clear(state: &mut State) {
    // SAFETY: the context is live and &mut State proves the caller holds the state lock or owns it alone.
    unsafe { ffi::tk_kv_clear(state.ctx.as_ptr()) };
    state.cached.clear();
}

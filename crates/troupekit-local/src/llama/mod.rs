//! llama.cpp behind the `llama` feature, through the `tk_llama` C shim.
//!
//! [`LlamaModel`] loads a GGUF file and implements
//! [`LocalModel`](crate::LocalModel). Every `unsafe` block of the crate
//! lives in this module, and Rust input is checked before it crosses into
//! C.

#[allow(dead_code)]
pub(crate) mod ffi;
mod metrics;
mod model;
mod pooling;
mod sampler;
mod text;
mod width;

pub use model::{LlamaModel, LlamaSettings};

use crate::model::Flow;

use std::ffi::CStr;
use std::sync::{Mutex, Once};

static BACKEND: Once = Once::new();

/// Initializes the llama.cpp backends once per process and silences
/// llama.cpp logging; every entry point that touches llama.cpp calls it
/// first.
pub(crate) fn init_backend() {
    // SAFETY: tk_backend_init takes no arguments and the Once runs it exactly once per process, before any other llama.cpp call.
    BACKEND.call_once(|| unsafe { ffi::tk_backend_init() });
}

/// Returns llama.cpp's backend and CPU feature summary, or an empty
/// string when llama.cpp returns none.
///
/// The backends are initialized first. Calls are serialized, since
/// llama.cpp rewrites one static buffer per call.
pub fn system_info() -> String {
    static NATIVE: Mutex<()> = Mutex::new(());
    init_backend();
    let _held = NATIVE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // SAFETY: the backends are initialized above and NATIVE serializes callers of the static buffer tk_system_info returns.
    let ptr = unsafe { ffi::tk_system_info() };
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: ptr is non-null and points at llama.cpp's static NUL-terminated buffer, which stays unchanged while NATIVE is held.
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

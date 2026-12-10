pub use crate::agent::Agent;
pub use crate::output::IntoToolOutput;
pub use crate::team_agent::TeamMode;
pub use crate::tool::{AsTool, spec};
pub use async_trait::async_trait;
pub use serde;
pub use serde_json;
pub use troupekit_providers::CacheMode;
pub use troupekit_tools as tools;
pub use troupekit_tools::JsonSchema;
pub use troupekit_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};

/// Returns the catalog vendor `agent`'s model selector names, for the
/// neutral layer's host transport allow-list; `None` for an alias or an
/// unlisted vendor. Not public API.
pub fn vendor_of(agent: &Agent) -> Option<troupekit_providers::catalog::VendorSpec> {
    agent.vendor_spec()
}

/// Returns `agent`'s model selector, from `.model(..)` or a TOML
/// persona's `model`, for neutral-layer error messages; `None` when no
/// model is set. Not public API.
pub fn selector_of(agent: &Agent) -> Option<String> {
    agent.selector()
}
pub use troupekit_trace as trace;

thread_local! {
    static BUILDING: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Pops one `#[agent]` fn off the thread's build stack when dropped.
/// Not public API.
pub struct CycleGuard;

impl Drop for CycleGuard {
    fn drop(&mut self) {
        BUILDING.with(|b| {
            b.borrow_mut().pop();
        });
    }
}

/// Marks `key`, an `#[agent]` fn, as being built on this thread. Panics
/// with the cycle when `key` is already being built, so a cycle of agent
/// fns fails with a catchable panic instead of a stack overflow abort.
/// Not public API.
///
/// # Panics
///
/// When `key` is already on this thread's build stack.
pub fn cycle_guard(key: &'static str) -> CycleGuard {
    BUILDING.with(|b| {
        let mut stack = b.borrow_mut();
        if let Some(at) = stack.iter().position(|k| *k == key) {
            let mut path: Vec<&str> = stack[at..].to_vec();
            path.push(key);
            let text = path.join(" -> ");
            drop(stack);
            panic!("agent cycle: {text}");
        }
        stack.push(key);
    });
    CycleGuard
}

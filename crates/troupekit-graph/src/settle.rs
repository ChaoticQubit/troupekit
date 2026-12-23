use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::store::UsageLedger;
use troupekit_tools::OwedEntry;
use troupekit_trace::{Level, Trace, content, trace};

/// An owed entry of a lost run that `settle_lost` could not record, and
/// why: the ledger's error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsettled {
    pub entry: OwedEntry,
    pub reason: String,
}

/// How an owed entry is recorded: by its hold on a ledger that records
/// holds once, or when it has no op; else by its op with `record_once`;
/// else, for a legacy entry with neither, plainly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Held(u64),
    Once,
    Plain,
}

impl Method {
    /// Picks how to record an entry with `hold` and `op` on a ledger that
    /// does or does not record holds once (`held_once`). Output: the method.
    pub fn pick(held_once: bool, hold: Option<u64>, op: Option<&str>) -> Method {
        match (hold.filter(|_| held_once || op.is_none()), op) {
            (Some(hold), _) => Method::Held(hold),
            (None, Some(_)) => Method::Once,
            (None, None) => Method::Plain,
        }
    }
}

/// Records `usage` owed under `key` on `ledger` by the method `Method::pick`
/// gives for `hold` and `op`, the rule every settle of owed spend uses, so
/// an entry whose write already landed under its hold or op counts once.
/// Output: the method and the ledger's result.
pub async fn record_owed(
    ledger: &dyn UsageLedger,
    key: &str,
    usage: Usage,
    hold: Option<u64>,
    op: Option<&str>,
) -> (Method, Result<(), CoreError>) {
    let method = Method::pick(ledger.records_held_once(), hold, op);
    let recorded = match (method, op) {
        (Method::Held(hold), _) => ledger.record_held(key, usage, hold).await,
        (Method::Once, Some(op)) => ledger.record_once(key, usage, op).await,
        (Method::Once, None) => unreachable!("Method::pick gives Once only with an op"),
        (Method::Plain, _) => ledger.record(key, usage).await,
    };
    (method, recorded)
}

/// Traces, at level error, the entry of run `run_id` the ledger refused,
/// with the refusal's code `reason`. The key, op and error text are content.
fn trace_unsettled(run_id: RunId, u: &Unsettled, reason: &'static str) {
    trace!(
        level: Level::Error,
        Trace::Budget,
        "budget.unsettled",
        run = run_id.to_string(),
        key = content(u.entry.key.as_str()),
        usd_micros = u.entry.usage.cost_usd_micros,
        op = content(u.entry.op.as_deref().unwrap_or("")),
        reason = reason,
        error = content(u.reason.clone())
    );
}

/// Records each entry `run_id` owed when another holder took the run
/// before its step was saved: by its hold on a ledger that records holds
/// once, else by its op with `record_once`, else by its hold, else, for
/// a legacy entry with neither, plainly. One trace lists each entry and
/// how it was recorded. Output: the entries the ledger refused, in order.
pub async fn settle_lost(
    run_id: RunId,
    ledger: &dyn UsageLedger,
    entries: Vec<OwedEntry>,
) -> Vec<Unsettled> {
    let mut unsettled = Vec::new();
    let mut settled = Vec::new();
    let mut settled_usd_micros = 0u64;
    for entry in entries {
        let (key, usage) = (entry.key.as_str(), entry.usage);
        let op = entry.op.as_deref();
        let (method, recorded) = record_owed(ledger, key, usage, entry.hold, op).await;
        let (method, id) = match (method, op) {
            (Method::Held(hold), _) => ("record_held", format!("hold {hold}")),
            (Method::Once, Some(op)) => ("record_once", format!("op {op}")),
            (Method::Once, None) => unreachable!("Method::pick gives Once only with an op"),
            (Method::Plain, _) => ("record", "with no op or hold".to_string()),
        };
        match recorded {
            Ok(()) => {
                settled_usd_micros = settled_usd_micros.saturating_add(usage.cost_usd_micros);
                settled.push(format!(
                    "{method} {key} {} micro-USD {id}",
                    usage.cost_usd_micros
                ));
            }
            Err(e) => {
                let refused = Unsettled {
                    entry,
                    reason: e.to_string(),
                };
                trace_unsettled(run_id, &refused, e.code());
                unsettled.push(refused);
            }
        }
    }
    if !settled.is_empty() {
        trace!(
            Trace::Budget,
            "budget.settled",
            run = run_id.to_string(),
            count = settled.len(),
            usd_micros = settled_usd_micros,
            entries = content(settled.join("; "))
        );
    }
    unsettled
}

/// Names what run `run_id` did with its spend after it lost its lease:
/// what it owed is in the ledger, not in the run's cap, apart from each
/// entry in `unsettled`, named with its key, cost, op and reason.
/// Output: the text.
pub fn lost_text(run_id: RunId, unsettled: &[Unsettled]) -> String {
    let head = format!(
        "run {run_id} lost its lease to another holder before its step was saved; \
         its spend is in the ledger, not in the run's cap"
    );
    if unsettled.is_empty() {
        return head;
    }
    let listed: Vec<String> = unsettled
        .iter()
        .map(|u| {
            format!(
                "{} {} micro-USD op {}: {}",
                u.entry.key,
                u.entry.usage.cost_usd_micros,
                u.entry.op.as_deref().unwrap_or("none"),
                u.reason
            )
        })
        .collect();
    format!(
        "{head}, except what the ledger did not record: {}",
        listed.join("; ")
    )
}

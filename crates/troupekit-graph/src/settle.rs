use troupekit_core::ids::RunId;
use troupekit_core::store::UsageLedger;
use troupekit_tools::OwedEntry;
use troupekit_trace::{content, trace, Trace};

/// An owed entry of a lost run that `settle_lost` could not record, and
/// why: the ledger's error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsettled {
    pub entry: OwedEntry,
    pub reason: String,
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
    let held_once = ledger.records_held_once();
    let mut unsettled = Vec::new();
    let mut settled = Vec::new();
    for entry in entries {
        let (key, usage) = (entry.key.as_str(), entry.usage);
        let by_hold = entry.hold.filter(|_| held_once || entry.op.is_none());
        let (method, id, recorded) = match (by_hold, entry.op.as_deref()) {
            (Some(hold), _) => (
                "record_held",
                format!("hold {hold}"),
                ledger.record_held(key, usage, hold).await,
            ),
            (_, Some(op)) => (
                "record_once",
                format!("op {op}"),
                ledger.record_once(key, usage, op).await,
            ),
            (None, None) => (
                "record",
                "with no op or hold".to_string(),
                ledger.record(key, usage).await,
            ),
        };
        match recorded {
            Ok(()) => settled.push(format!(
                "{method} {key} {} micro-USD {id}",
                usage.cost_usd_micros
            )),
            Err(e) => unsettled.push(Unsettled {
                entry,
                reason: e.to_string(),
            }),
        }
    }
    if !settled.is_empty() {
        trace!(
            Trace::Budget,
            "budget.settled",
            run = run_id.to_string(),
            entries = settled.join("; ")
        );
    }
    for u in &unsettled {
        trace!(
            Trace::Budget,
            "budget.unsettled",
            run = run_id.to_string(),
            key = u.entry.key.as_str(),
            usd_micros = u.entry.usage.cost_usd_micros,
            op = u.entry.op.as_deref().unwrap_or(""),
            error = content(u.reason.clone())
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

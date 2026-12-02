use troupekit_core::ids::RunId;
use troupekit_core::store::UsageLedger;
use troupekit_tools::OwedEntry;
use troupekit_trace::{content, trace, Trace};

/// An owed entry of a lost run that `settle_lost` could not record, and
/// why: the ledger's error, or that it has neither a hold nor an op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsettled {
    pub entry: OwedEntry,
    pub reason: String,
}

/// Settles once each entry `run_id` owed when another holder took the run
/// before its step was saved: a hold with `record_held` on a ledger that
/// records holds once, else an op with `record_once`, so the holder that
/// settles the same entry counts it once. Any other entry is never
/// recorded plainly. Each unsettled one is traced once. Output: the
/// unsettled entries, in order.
pub async fn settle_lost(
    run_id: RunId,
    ledger: &dyn UsageLedger,
    entries: Vec<OwedEntry>,
) -> Vec<Unsettled> {
    let mut unsettled = Vec::new();
    for entry in entries {
        let held_once = ledger.records_held_once();
        let recorded = match (entry.hold, entry.op.as_deref()) {
            (Some(hold), _) if held_once => ledger.record_held(&entry.key, entry.usage, hold).await,
            (_, Some(op)) => ledger.record_once(&entry.key, entry.usage, op).await,
            (hold, None) => {
                let reason = match hold {
                    Some(_) => "the ledger cannot record a held entry once",
                    None => "it has no hold or op to record it once",
                };
                unsettled.push(Unsettled {
                    entry,
                    reason: reason.into(),
                });
                continue;
            }
        };
        if let Err(e) = recorded {
            unsettled.push(Unsettled {
                entry,
                reason: e.to_string(),
            });
        }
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

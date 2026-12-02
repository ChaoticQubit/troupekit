//! Cases across processes: peers each open their own handle in another
//! process, as separate hosts would, and race on the ledger and the queue.

use crate::{ensure, ok, slot, Cap, Case, CaseFuture, Opened, Stores};
use std::collections::BTreeSet;
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;

/// The role that records `PEER_RECORDS` spends of one micro-dollar each.
pub const ROLE_RECORD: &str = "record";

/// The role that claims due jobs until none is left, one line per lease.
pub const ROLE_CLAIM: &str = "claim";

/// Peer processes each case starts.
const PEERS: usize = 4;

/// Spends each recording peer records.
const PEER_RECORDS: u64 = 200;

/// Due jobs the claiming peers share.
const PEER_JOBS: usize = 100;

/// The ledger key the recording peers share.
const PEER_KEY: &str = "user:processes";

/// A lease long enough that no peer's claim expires during the case.
const PEER_LEASE_MS: i64 = 600_000;

/// The cases across processes. Output: the cases in run order.
pub(crate) fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "processes_record_spend_without_loss",
            needs: &[Cap::Processes, Cap::Ledger],
            body: record_across,
        },
        Case {
            name: "processes_lease_each_job_once",
            needs: &[Cap::Processes, Cap::Queue],
            body: claim_across,
        },
    ]
}

/// Runs one peer's share of a case in this process, against `stores`
/// opened by the peer. Input: `ROLE_RECORD` or `ROLE_CLAIM` and the
/// peer's stores. Output: the lines to hand back to the case, or the
/// store's error; an unknown role is `CoreError::Store`.
pub async fn serve_peer(role: &str, stores: Stores) -> Result<Vec<String>, CoreError> {
    let missing = |what: &str| CoreError::Store(format!("peer has no {what} store"));
    match role {
        ROLE_RECORD => {
            let ledger = stores.ledger.ok_or_else(|| missing("ledger"))?;
            for _ in 0..PEER_RECORDS {
                let one = Usage {
                    input_tokens: 0,
                    output_tokens: 0,
                    cost_usd_micros: 1,
                    ..Default::default()
                };
                ledger.record(PEER_KEY, one).await?;
            }
            Ok(Vec::new())
        }
        ROLE_CLAIM => {
            let queue = stores.queue.ok_or_else(|| missing("queue"))?;
            let mut lines = Vec::new();
            loop {
                let got = queue.claim_due(7, PEER_LEASE_MS).await?;
                if got.is_empty() {
                    return Ok(lines);
                }
                lines.extend(got.iter().map(|l| format!("{} {}", l.run_id, l.token)));
            }
        }
        other => Err(CoreError::Store(format!("unknown peer role {other}"))),
    }
}

fn record_across(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let peers = ok(opened.run_peers(ROLE_RECORD, PEERS).await, "run_peers")?;
        ensure!(
            peers.len() == PEERS,
            "{} peers answered, not {PEERS}",
            peers.len()
        );
        let stores = ok(opened.handle().await, "handle")?;
        let ledger = slot(&stores.ledger, "Ledger")?;
        let total = ok(ledger.period_total(PEER_KEY).await, "period_total")?;
        let want = PEER_RECORDS * PEERS as u64;
        ensure!(
            total == want,
            "{PEERS} processes recorded {total}, not {want}"
        );
        Ok(())
    })
}

fn claim_across(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let stores = ok(opened.handle().await, "handle")?;
        let queue = slot(&stores.queue, "Queue")?;
        let now = opened.now_ms();
        let mut runs = BTreeSet::new();
        for _ in 0..PEER_JOBS {
            let run = RunId::new();
            ok(queue.enqueue(run, now).await, "enqueue")?;
            runs.insert(run.to_string());
        }
        let peers = ok(opened.run_peers(ROLE_CLAIM, PEERS).await, "run_peers")?;
        ensure!(
            peers.len() == PEERS,
            "{} peers answered, not {PEERS}",
            peers.len()
        );
        let mut claimed = Vec::new();
        for line in peers.iter().flatten() {
            let (run, token) = line
                .split_once(' ')
                .ok_or(format!("bad peer line {line}"))?;
            claimed.push((run.to_string(), token.to_string()));
        }
        ensure!(
            claimed.len() == PEER_JOBS,
            "{} leases across processes for {PEER_JOBS} jobs",
            claimed.len()
        );
        let ids: BTreeSet<String> = claimed.iter().map(|c| c.0.clone()).collect();
        ensure!(ids == runs, "the claimed jobs are not the enqueued ones");
        let tokens: BTreeSet<&String> = claimed.iter().map(|c| &c.1).collect();
        ensure!(tokens.len() == PEER_JOBS, "two leases share a token");
        Ok(())
    })
}

//! Memory log cases: compare-and-append on length and racing appenders.

use crate::{ensure, ok, slot, Cap, Case, CaseFuture, Opened};
use std::sync::Arc;
use troupekit_core::error::CoreError;
use troupekit_core::message::{Message, Role};
use troupekit_core::store::MemoryLog;

/// Appenders racing on one log in `eight_appenders_one_wins_per_length`.
const APPENDERS: usize = 8;

/// Lengths the racing appenders advance through.
const RACE_ROUNDS: u64 = 5;

/// The memory log cases. Output: the cases in run order.
pub(crate) fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "append_checks_the_expected_length",
            needs: &[Cap::Memory],
            body: compare_and_append,
        },
        Case {
            name: "eight_appenders_one_wins_per_length",
            needs: &[Cap::Memory],
            body: eight_appenders,
        },
    ]
}

fn said(text: &str) -> Message {
    Message::text(Role::User, text)
}

async fn log(opened: &dyn Opened) -> Result<Arc<dyn MemoryLog>, String> {
    let stores = ok(opened.handle().await, "handle")?;
    slot(&stores.memory, "Memory")
}

fn compare_and_append(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let m = log(opened).await?;
        ensure!(
            ok(m.read("notes").await, "read")?.is_empty(),
            "an unknown log is not empty"
        );
        let len = ok(
            m.append("notes", 0, vec![said("a"), said("b")]).await,
            "append",
        )?;
        ensure!(len == 2, "append returned length {len}, not 2");
        ensure!(
            matches!(
                m.append("notes", 0, vec![said("x")]).await,
                Err(CoreError::Conflict { .. })
            ),
            "an append at a stale length was accepted"
        );
        ensure!(
            matches!(
                m.append("notes", 5, vec![said("x")]).await,
                Err(CoreError::Conflict { .. })
            ),
            "an append past the end was accepted"
        );
        let len = ok(m.append("notes", 2, vec![said("c")]).await, "append")?;
        ensure!(len == 3, "append returned length {len}, not 3");
        let read = ok(m.read("notes").await, "read")?;
        ensure!(
            read == [said("a"), said("b"), said("c")],
            "the log reads {read:?}"
        );
        ensure!(
            ok(m.read("other").await, "read")?.is_empty(),
            "one log leaked into another"
        );
        Ok(())
    })
}

fn eight_appenders(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let mut appenders = Vec::with_capacity(APPENDERS);
        for _ in 0..APPENDERS {
            appenders.push(log(opened).await?);
        }
        for round in 0..RACE_ROUNDS {
            let tasks: Vec<_> = appenders
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    let m = m.clone();
                    tokio::spawn(async move {
                        m.append("race", round, vec![said(&format!("{round}:{i}"))])
                            .await
                    })
                })
                .collect();
            let mut won = 0;
            for task in tasks {
                match task.await.map_err(|e| format!("appender task: {e}"))? {
                    Ok(len) if len == round + 1 => won += 1,
                    Ok(len) => return Err(format!("round {round}: append returned length {len}")),
                    Err(CoreError::Conflict { .. }) => {}
                    Err(e) => return Err(format!("round {round}: an appender failed: {e}")),
                }
            }
            ensure!(
                won == 1,
                "round {round}: {won} of {APPENDERS} appenders won, not 1"
            );
        }
        let read = ok(appenders[0].read("race").await, "read")?;
        ensure!(
            read.len() as u64 == RACE_ROUNDS,
            "the log holds {} entries",
            read.len()
        );
        Ok(())
    })
}

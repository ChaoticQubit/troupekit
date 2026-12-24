//! Usage ledger cases: totals per key, racing recorders, record-once
//! ops, and store holds that a record ends at most once per key, live,
//! expired or released.

use crate::{Cap, Case, CaseFuture, HOLD_MS, Opened, ensure, ok, slot};
use std::sync::Arc;
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::store::{Hold, UsageLedger, random_hold_id};

/// How long an ended hold's row stays before an admission sweeps it, in
/// milliseconds: 30 days, the retention every hold-keeping store uses.
const HOLD_RETENTION_MS: i64 = 30 * 24 * 3_600_000;

/// Recorders racing on one key in `eight_recorders_lose_no_spend`.
const RECORDERS: u64 = 8;

/// Records each racing recorder adds.
const RECORDS_EACH: u64 = 25;

/// The ledger cases. Output: the cases in run order.
pub(crate) fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "ledger_sums_spend_per_key",
            needs: &[Cap::Ledger],
            body: sums_per_key,
        },
        Case {
            name: "ledger_refuses_a_total_above_i64_max",
            needs: &[Cap::Ledger],
            body: refuses_overflow,
        },
        Case {
            name: "eight_recorders_lose_no_spend",
            needs: &[Cap::Ledger],
            body: eight_recorders,
        },
        Case {
            name: "ledger_record_against_a_live_hold_counts_once",
            needs: &[Cap::Ledger, Cap::Holds],
            body: live_hold,
        },
        Case {
            name: "ledger_record_retried_after_its_hold_was_released_counts_once",
            needs: &[Cap::Ledger, Cap::Holds],
            body: released_hold,
        },
        Case {
            name: "ledger_record_retried_after_its_hold_expired_counts_once",
            needs: &[Cap::Ledger, Cap::Holds],
            body: expired_hold,
        },
        Case {
            name: "ledger_keeps_a_released_hold_30_days_from_its_first_release",
            needs: &[Cap::Ledger, Cap::Holds],
            body: retained_hold,
        },
        Case {
            name: "ledger_release_within_ends_a_hold_whose_keys_are_all_in_scope",
            needs: &[Cap::Ledger, Cap::Holds],
            body: release_within_in_scope,
        },
        Case {
            name: "ledger_release_within_leaves_a_hold_with_a_key_outside_scope",
            needs: &[Cap::Ledger, Cap::Holds],
            body: release_within_out_of_scope,
        },
        Case {
            name: "ledger_release_within_ignores_an_unknown_expired_or_released_hold",
            needs: &[Cap::Ledger, Cap::Holds],
            body: release_within_dead,
        },
        Case {
            name: "ledger_release_within_checks_only_the_keys_a_hold_still_holds",
            needs: &[Cap::Ledger, Cap::Holds],
            body: release_within_keys_left,
        },
        Case {
            name: "ledger_release_within_never_ends_a_debt_hold",
            needs: &[Cap::Ledger, Cap::Holds],
            body: release_within_debt,
        },
        Case {
            name: "ledger_hold_ids_are_not_sequential",
            needs: &[Cap::Ledger, Cap::Holds],
            body: hold_ids_unguessable,
        },
        Case {
            name: "ledger_that_records_held_once_counts_a_key_once_per_hold",
            needs: &[Cap::Ledger],
            body: records_held_once,
        },
        Case {
            name: "ledger_records_an_op_once_per_key",
            needs: &[Cap::Ledger],
            body: records_once,
        },
        Case {
            name: "ledger_refuses_a_record_once_op_outside_1_to_512_characters",
            needs: &[Cap::Ledger],
            body: refuses_bad_ops,
        },
        Case {
            name: "ledger_keeps_an_op_for_thirty_days",
            needs: &[Cap::Ledger],
            body: keeps_ops,
        },
    ]
}

/// Holds `amount` on `goal` and `user`, each capped at 1,000. Output: the
/// hold id, or a failure when the ledger refuses or keeps no holds.
async fn hold_both(l: &dyn UsageLedger, goal: &str, user: &str) -> Result<u64, String> {
    match ok(l.hold(&[(goal, 1_000), (user, 1_000)], 100).await, "hold")? {
        Hold::Held(id) => Ok(id),
        other => Err(format!(
            "the factory declares Holds but hold returned {other:?}"
        )),
    }
}

/// Runs one admission on an unrelated key, which sweeps the store's old
/// hold rows. Output: `Ok`, or a failure when it is refused.
async fn admit_other(l: &dyn UsageLedger, key: &str) -> Result<(), String> {
    ensure!(
        matches!(ok(l.hold(&[(key, 1_000)], 1).await, "hold")?, Hold::Held(_)),
        "an admission on {key} was refused"
    );
    Ok(())
}

/// Returns `key`'s total. Output: the total, or a failure.
async fn total(l: &dyn UsageLedger, key: &str) -> Result<u64, String> {
    ok(l.period_total(key).await, "period_total")
}

fn live_hold(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let a = ledger(opened).await?;
        let b = ledger(opened).await?;
        let id = hold_both(a.as_ref(), "goal:3", "user:3").await?;
        ok(a.record_held("goal:3", spend(40), id).await, "record_held")?;
        ensure!(
            total(b.as_ref(), "goal:3").await? == 40,
            "the record did not count"
        );
        ensure!(
            ok(b.held("goal:3").await, "held")? == 0,
            "the record did not end the key's hold"
        );
        ensure!(
            ok(b.held("user:3").await, "held")? == 100,
            "the other key lost its hold"
        );
        ok(b.record_held("goal:3", spend(40), id).await, "record_held")?;
        ensure!(
            total(a.as_ref(), "goal:3").await? == 40,
            "a record repeated after a cancelled settle counted twice"
        );
        ok(b.record_held("user:3", spend(40), id).await, "record_held")?;
        ensure!(
            total(a.as_ref(), "user:3").await? == 40,
            "user:3 does not total 40"
        );
        ok(
            a.record_held("goal:3", spend(40), id + 1_000).await,
            "record_held",
        )?;
        ensure!(
            total(b.as_ref(), "goal:3").await? == 80,
            "a hold the ledger never knew dropped a cost"
        );
        Ok(())
    })
}

fn released_hold(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        let id = hold_both(l.as_ref(), "goal:6", "user:6").await?;
        ok(l.record_held("goal:6", spend(40), id).await, "record_held")?;
        ok(l.release(id).await, "release")?;
        ensure!(
            ok(l.held("user:6").await, "held")? == 0,
            "a released hold still holds"
        );
        admit_other(l.as_ref(), "other:6").await?;
        ok(l.record_held("goal:6", spend(40), id).await, "record_held")?;
        ensure!(
            total(l.as_ref(), "goal:6").await? == 40,
            "a settle restored from before the release counted twice"
        );
        ok(l.record_held("user:6", spend(40), id).await, "record_held")?;
        ensure!(
            total(l.as_ref(), "user:6").await? == 40,
            "a key the released hold still names dropped its cost"
        );
        ok(l.record_held("user:6", spend(40), id).await, "record_held")?;
        ensure!(
            total(l.as_ref(), "user:6").await? == 40,
            "user:6 counted twice"
        );
        Ok(())
    })
}

fn expired_hold(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        let id = hold_both(l.as_ref(), "goal:5", "user:5").await?;
        ok(l.record_held("goal:5", spend(40), id).await, "record_held")?;
        opened.advance(HOLD_MS + 1);
        ensure!(
            ok(l.held("user:5").await, "held")? == 0,
            "an expired hold still holds"
        );
        admit_other(l.as_ref(), "other:5").await?;
        ok(l.record_held("goal:5", spend(40), id).await, "record_held")?;
        ensure!(
            total(l.as_ref(), "goal:5").await? == 40,
            "a settle retried after its hold expired counted twice"
        );
        ok(l.record_held("user:5", spend(40), id).await, "record_held")?;
        ensure!(
            total(l.as_ref(), "user:5").await? == 40,
            "a key the expired hold still names did not record once"
        );
        Ok(())
    })
}

/// A scope of the keys that start with `prefix`.
fn within(prefix: &'static str) -> impl Fn(&str) -> bool + Send + Sync {
    move |key| key.starts_with(prefix)
}

fn release_within_in_scope(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        let id = hold_both(l.as_ref(), "t1:goal", "t1:user").await?;
        ensure!(
            ok(l.held("t1:goal").await, "held")? == 100,
            "the hold does not count"
        );
        let ended = ok(l.release_within(id, &within("t1:")).await, "release_within")?;
        ensure!(ended, "a hold with every key in scope was not ended");
        for key in ["t1:goal", "t1:user"] {
            ensure!(
                ok(l.held(key).await, "held")? == 0,
                "an ended hold still counts on {key}"
            );
        }
        let again = ok(l.release_within(id, &within("t1:")).await, "release_within")?;
        ensure!(!again, "an ended hold ended twice");
        Ok(())
    })
}

fn release_within_out_of_scope(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        let id = hold_both(l.as_ref(), "t1:goal", "t2:user").await?;
        let ended = ok(l.release_within(id, &within("t1:")).await, "release_within")?;
        ensure!(!ended, "a hold with a key outside scope was ended");
        for key in ["t1:goal", "t2:user"] {
            ensure!(
                ok(l.held(key).await, "held")? == 100,
                "a hold outside scope stopped counting on {key}"
            );
        }
        let ended = ok(
            l.release_within(id, &|_: &str| false).await,
            "release_within",
        )?;
        ensure!(!ended, "an empty scope ended a hold");
        Ok(())
    })
}

fn release_within_dead(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        let any = |_: &str| true;
        let unknown = ok(l.release_within(987_654, &any).await, "release_within")?;
        ensure!(!unknown, "an unknown hold was ended");
        let released = hold_both(l.as_ref(), "t3:goal", "t3:user").await?;
        ok(l.release(released).await, "release")?;
        let again = ok(l.release_within(released, &any).await, "release_within")?;
        ensure!(!again, "a released hold was ended");
        let expiring = hold_both(l.as_ref(), "t4:goal", "t4:user").await?;
        opened.advance(HOLD_MS + 1);
        let expired = ok(l.release_within(expiring, &any).await, "release_within")?;
        ensure!(!expired, "an expired hold was ended");
        Ok(())
    })
}

fn release_within_keys_left(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        let id = hold_both(l.as_ref(), "t5:goal", "t6:user").await?;
        ok(l.record_held("t5:goal", spend(40), id).await, "record_held")?;
        ensure!(
            ok(l.held("t6:user").await, "held")? == 100,
            "the hold stopped counting on its key left"
        );
        let wrong = ok(l.release_within(id, &within("t5:")).await, "release_within")?;
        ensure!(!wrong, "a hold was ended on a key it no longer holds");
        ensure!(
            ok(l.held("t6:user").await, "held")? == 100,
            "a refused end stopped the hold counting"
        );
        let right = ok(l.release_within(id, &within("t6:")).await, "release_within")?;
        ensure!(right, "a hold whose keys left are in scope was not ended");
        ensure!(
            ok(l.held("t6:user").await, "held")? == 0,
            "an ended hold still counts"
        );
        Ok(())
    })
}

fn release_within_debt(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        let Some(id) = ok(l.hold_debt(&["t7:goal"], 70).await, "hold_debt")? else {
            return Err("the factory declares Holds but hold_debt kept no hold".into());
        };
        let ended = ok(
            l.release_within(id, &|_: &str| true).await,
            "release_within",
        )?;
        ensure!(!ended, "release_within ended a debt hold");
        ensure!(
            ok(l.held("t7:goal").await, "held")? == 70,
            "a refused release_within stopped the debt counting"
        );
        ok(l.record_held("t7:goal", spend(70), id).await, "record_held")?;
        ensure!(
            total(l.as_ref(), "t7:goal").await? == 70,
            "record_held did not record the debt"
        );
        ensure!(
            ok(l.held("t7:goal").await, "held")? == 0,
            "the debt still counts after it was recorded"
        );
        debt_held_once(l.as_ref()).await
    })
}

/// A debt repeated under one id is held once, and an id taken by anything
/// else is refused and changes nothing.
async fn debt_held_once(l: &dyn UsageLedger) -> Result<(), String> {
    let id = random_hold_id();
    let keys = ["t9:goal", "t9:user"];
    for keys in [keys, ["t9:user", "t9:goal"]] {
        let got = ok(l.hold_debt_once(id, &keys, 70).await, "hold_debt_once")?;
        ensure!(got == Some(id), "hold_debt_once returned {got:?}, not {id}");
    }
    let call = match ok(l.hold(&[("t9:goal", 1_000)], 5).await, "hold")? {
        Hold::Held(call) => call,
        other => return Err(format!("hold returned {other:?}")),
    };
    let more = ["t9:goal", "t9:user", "t9:other"];
    for (what, id, keys, amount) in [
        ("another amount", id, &keys[..], 71),
        ("other keys", id, &["t9:goal", "t9:other"][..], 70),
        ("fewer keys", id, &keys[..1], 70),
        ("more keys", id, &more[..], 70),
        ("a call hold's id", call, &keys[..1], 5),
    ] {
        let got = l.hold_debt_once(id, keys, amount).await;
        ensure!(got.is_err(), "{what} was accepted: {got:?}");
    }
    for (key, held) in [("t9:goal", 75), ("t9:user", 70), ("t9:other", 0)] {
        let got = ok(l.held(key).await, "held")?;
        ensure!(got == held, "{key} holds {got}, not {held}");
    }
    ok(l.release(call).await, "release")?;
    for key in keys {
        ok(l.record_held(key, spend(70), id).await, "record_held")?;
    }
    ended_debt_refused(l, id, &keys).await
}

/// The id of an ended debt is refused and holds nothing: one recorded on
/// every key, and one `release` ended. A wrapper whose `release` leaves a
/// debt live must hold nothing more on a repeat.
async fn ended_debt_refused(
    l: &dyn UsageLedger,
    recorded: u64,
    keys: &[&str],
) -> Result<(), String> {
    let got = l.hold_debt_once(recorded, keys, 70).await;
    ensure!(got.is_err(), "a recorded debt's id was accepted: {got:?}");
    let released = random_hold_id();
    ok(l.hold_debt_once(released, keys, 70).await, "hold_debt_once")?;
    ok(l.release(released).await, "release")?;
    let left = ok(l.held(keys[0]).await, "held")?;
    let got = l.hold_debt_once(released, keys, 70).await;
    ensure!(
        got.is_err() == (left == 0),
        "a repeat of a released debt that left {left} held returned {got:?}"
    );
    for key in keys {
        let held = ok(l.held(key).await, "held")?;
        ensure!(held == left, "{key} holds {held}, not {left}");
        let spent = total(l, key).await?;
        ensure!(spent == 70, "{key} records {spent}, not 70");
    }
    Ok(())
}

/// Eight holds taken in a row must carry distinct ids that are not all
/// one apart, so a caller cannot name the hold of another run by counting
/// from its own. A sequential store fails; a random one passes unless
/// eight draws land in a row, which has a negligible chance.
fn hold_ids_unguessable(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        let mut ids = Vec::new();
        for n in 0..8 {
            let key = format!("t8:{n}");
            match ok(l.hold(&[(key.as_str(), 1_000)], 1).await, "hold")? {
                Hold::Held(id) => ids.push(id),
                other => return Err(format!("hold returned {other:?}")),
            }
        }
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        ensure!(sorted.len() == ids.len(), "two holds share an id: {ids:?}");
        ensure!(
            ids.windows(2).any(|w| w[1] != w[0] + 1),
            "eight holds in a row took consecutive ids: {ids:?}"
        );
        Ok(())
    })
}

/// A ledger that says `records_held_once` must keep holds and count each
/// key once per hold id while the hold is live, after its release, and
/// for 30 days after it ended, sweeps included. A ledger that says false
/// passes: its caller records handed debt alone.
fn records_held_once(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        if !l.records_held_once() {
            return Ok(());
        }
        let id = match ok(l.hold(&[("goal:9", 1_000)], 100).await, "hold")? {
            Hold::Held(id) => id,
            other => {
                return Err(format!(
                    "records_held_once is true but hold returned {other:?}"
                ));
            }
        };
        for _ in 0..2 {
            ok(l.record_held("goal:9", spend(40), id).await, "record_held")?;
        }
        ensure!(
            total(l.as_ref(), "goal:9").await? == 40,
            "a key counted twice under one live hold"
        );
        ok(l.release(id).await, "release")?;
        opened.advance(HOLD_RETENTION_MS - 1);
        admit_other(l.as_ref(), "other:9").await?;
        ok(l.record_held("goal:9", spend(40), id).await, "record_held")?;
        ensure!(
            total(l.as_ref(), "goal:9").await? == 40,
            "a key counted again within 30 days of its hold's end"
        );
        Ok(())
    })
}

fn retained_hold(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        let id = hold_both(l.as_ref(), "goal:8", "user:8").await?;
        ok(l.record_held("goal:8", spend(40), id).await, "record_held")?;
        ok(l.release(id).await, "release")?;
        opened.advance(10 * 24 * 3_600_000);
        ok(l.release(id).await, "release")?;
        opened.advance(HOLD_RETENTION_MS - 10 * 24 * 3_600_000 - 1);
        admit_other(l.as_ref(), "other:8").await?;
        ok(l.record_held("goal:8", spend(40), id).await, "record_held")?;
        ensure!(
            total(l.as_ref(), "goal:8").await? == 40,
            "a released hold was swept before 30 days"
        );
        opened.advance(2);
        admit_other(l.as_ref(), "other:8").await?;
        ok(l.record_held("goal:8", spend(40), id).await, "record_held")?;
        ensure!(
            total(l.as_ref(), "goal:8").await? == 80,
            "a released hold outlived 30 days from its first release"
        );
        Ok(())
    })
}

/// The shortest time a ledger keeps a record-once op: 30 days.
const OP_HORIZON_MS: i64 = 30 * 24 * 3_600_000;

fn spend(micros: u64) -> Usage {
    Usage {
        input_tokens: 10,
        output_tokens: 2,
        cost_usd_micros: micros,
        ..Default::default()
    }
}

async fn ledger(opened: &dyn Opened) -> Result<Arc<dyn UsageLedger>, String> {
    let stores = ok(opened.handle().await, "handle")?;
    slot(&stores.ledger, "Ledger")
}

fn sums_per_key(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        ensure!(
            ok(l.period_total("user:ada").await, "period_total")? == 0,
            "an unknown key has spend"
        );
        ok(l.record("user:ada", spend(300)).await, "record")?;
        ok(l.record("user:ada", spend(45)).await, "record")?;
        ok(l.record("scope:team", spend(7)).await, "record")?;
        ensure!(
            ok(l.period_total("user:ada").await, "period_total")? == 345,
            "user:ada does not total 345"
        );
        ensure!(
            ok(l.period_total("scope:team").await, "period_total")? == 7,
            "scope:team does not total 7"
        );
        let other = ledger(opened).await?;
        ensure!(
            ok(other.period_total("user:ada").await, "period_total")? == 345,
            "another handle reads another total"
        );
        Ok(())
    })
}

fn refuses_overflow(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        let most = u64::try_from(i64::MAX).map_err(|e| e.to_string())?;
        ok(
            l.record("user:big", spend(most)).await,
            "record up to i64::MAX",
        )?;
        ensure!(
            matches!(
                l.record("user:big", spend(1)).await,
                Err(CoreError::Store(_))
            ),
            "a spend past i64::MAX was accepted"
        );
        let total = ok(l.period_total("user:big").await, "period_total")?;
        ensure!(
            total == most,
            "a refused spend changed the total to {total}"
        );
        let huge = Usage {
            input_tokens: u64::MAX,
            output_tokens: 0,
            cost_usd_micros: 5,
            ..Default::default()
        };
        ensure!(
            matches!(l.record("user:other", huge).await, Err(CoreError::Store(_))),
            "a token count past i64::MAX was accepted"
        );
        let other = ok(l.period_total("user:other").await, "period_total")?;
        ensure!(other == 0, "a refused record kept spend {other}");
        Ok(())
    })
}

fn eight_recorders(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let mut tasks = Vec::new();
        for i in 0..RECORDERS {
            let l = ledger(opened).await?;
            tasks.push(tokio::spawn(async move {
                for _ in 0..RECORDS_EACH {
                    l.record("user:race", spend(i + 1)).await?;
                }
                Ok::<_, troupekit_core::error::CoreError>(())
            }));
        }
        for task in tasks {
            ok(
                task.await.map_err(|e| format!("recorder task: {e}"))?,
                "record",
            )?;
        }
        let expected: u64 = (1..=RECORDERS).sum::<u64>() * RECORDS_EACH;
        let total = ok(
            ledger(opened).await?.period_total("user:race").await,
            "period_total",
        )?;
        ensure!(
            total == expected,
            "racing recorders total {total}, not {expected}"
        );
        Ok(())
    })
}

fn records_once(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        ok(
            l.record_once("user:ada", spend(700), "run:1:0@7").await,
            "record_once",
        )?;
        ok(
            l.record_once("user:ada", spend(700), "run:1:0@7").await,
            "record_once",
        )?;
        ok(
            l.record_once("scope:team", spend(700), "run:1:0@7").await,
            "record_once",
        )?;
        ok(
            l.record_once("user:ada", spend(50), "run:1:0@8").await,
            "record_once",
        )?;
        ensure!(
            ok(l.period_total("user:ada").await, "period_total")? == 750,
            "a repeated op added again on user:ada"
        );
        ensure!(
            ok(l.period_total("scope:team").await, "period_total")? == 700,
            "one op on another key was not recorded"
        );
        let other = ledger(opened).await?;
        ok(
            other.record_once("user:ada", spend(700), "run:1:0@7").await,
            "record_once",
        )?;
        ensure!(
            ok(l.period_total("user:ada").await, "period_total")? == 750,
            "another handle recorded a kept op again"
        );
        Ok(())
    })
}

/// Refuses an empty op and one over 512 characters, multi-byte too, and
/// records nothing for them; takes an op of 512 characters, even when it
/// is over 512 bytes, once per key.
fn refuses_bad_ops(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        for op in [String::new(), "x".repeat(513), "é".repeat(513)] {
            let chars = op.chars().count();
            ensure!(
                l.record_once("user:ada", spend(700), &op).await.is_err(),
                "a record-once op of {chars} characters was taken"
            );
        }
        ensure!(
            ok(l.period_total("user:ada").await, "period_total")? == 0,
            "a refused op recorded spend"
        );
        for op in ["x".repeat(512), "é".repeat(512)] {
            for _ in 0..2 {
                ok(
                    l.record_once("user:ada", spend(700), &op).await,
                    "record_once",
                )?;
            }
        }
        ensure!(
            ok(l.period_total("user:ada").await, "period_total")? == 1_400,
            "a 512-character op was not recorded exactly once"
        );
        Ok(())
    })
}

fn keeps_ops(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        ok(
            l.record_once("user:ada", spend(700), "run:1:0@7").await,
            "record_once",
        )?;
        opened.advance(OP_HORIZON_MS - 1);
        ok(
            l.record_once("user:bea", spend(1), "run:2:0@7").await,
            "record_once",
        )?;
        ok(
            l.record_once("user:ada", spend(700), "run:1:0@7").await,
            "record_once",
        )?;
        ensure!(
            ok(l.period_total("user:ada").await, "period_total")? == 700,
            "an op younger than 30 days was dropped and recorded again"
        );
        Ok(())
    })
}

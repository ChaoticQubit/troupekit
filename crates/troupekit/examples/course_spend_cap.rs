use troupekit::agent::Limits;
use troupekit::core::event::PauseReason;
use troupekit::prelude::*;

const MODEL: &str = "anthropic/claude-haiku-5-5";

/// Builds an agent whose every model call may cost at most 1 000
/// millionths of a dollar, with room for `max_tokens` output tokens.
/// Input: the output token budget. Output: the built agent.
async fn capped(max_tokens: u32) -> Result<BuiltAgent, KitError> {
    Agent::new("capped")
        .model(MODEL)
        .instructions("Answer in one sentence.")
        .max_tokens(max_tokens)
        .max_turns(2)
        .limits(Limits {
            call: Some(1_000),
            run: Some(5_000),
            ..Limits::default()
        })
        .build()
        .await
}

/// Runs the same question twice. With 4 096 output tokens the worst case
/// of one call is over the cap, so the run stops before calling the model.
/// With 256 it fits, so the run answers. Input: ANTHROPIC_API_KEY.
/// Output: what happened to each run; an error exit when either run did
/// not do what this lesson claims.
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let call_limit = PauseReason::Budget {
        limit: "call".to_string(),
    };
    let mut answered = Vec::new();
    for max_tokens in [4_096, 256] {
        let agent = capped(max_tokens).await?;
        match agent.run_with("Why do agents need spend limits?").await {
            Err(KitError::Paused { reason, .. }) if reason != call_limit => {
                return Err(format!(
                    "max_tokens {max_tokens}: paused on {reason:?}, expected the call limit"
                )
                .into());
            }
            Ok(outcome) => {
                let cost = outcome.usage().cost_usd_micros;
                println!(
                    "max_tokens {max_tokens}: answered for {cost} millionths of a dollar: {}",
                    outcome.text()
                );
                if cost == 0 || cost > 1_000 {
                    return Err(format!("max_tokens {max_tokens}: a real call cost {cost}, expected 1 to 1000 millionths").into());
                }
                answered.push(max_tokens);
            }
            Err(KitError::Paused { run_id, reason }) => {
                println!(
                    "max_tokens {max_tokens}: run {run_id} paused before any model call: {reason:?}"
                )
            }
            Err(other) => return Err(other.into()),
        }
    }
    if answered != [256] {
        return Err(format!("expected only the 256-token run to answer, got {answered:?}").into());
    }
    Ok(())
}

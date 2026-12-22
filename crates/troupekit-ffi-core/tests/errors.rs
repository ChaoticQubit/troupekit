use troupekit_agent::{AgentError, PersonaError};
use troupekit_core::error::CoreError;
use troupekit_core::event::PauseReason;
use troupekit_core::ids::RunId;
use troupekit_ffi_core::{AgentBuilder, ErrorCode, FfiError};
use troupekit_graph::{GraphError, WorkflowError};
use troupekit_kit::KitError;
use troupekit_providers::CatalogError;
use troupekit_tools::ToolError;

fn kit_errors(run_id: RunId) -> Vec<(KitError, ErrorCode)> {
    let all = vec![
        (
            KitError::Config {
                agent: "a".into(),
                message: "bad".into(),
            },
            ErrorCode::Config,
        ),
        (
            KitError::MissingKey {
                vendor: "openai".into(),
                env: "OPENAI_API_KEY".into(),
            },
            ErrorCode::MissingKey,
        ),
        (
            KitError::Catalog {
                agent: "a".into(),
                source: CatalogError::Parse("x".into()),
                hint: "fix it".into(),
            },
            ErrorCode::Catalog,
        ),
        (
            KitError::Persona(PersonaError::new("a.toml", "name", "blank")),
            ErrorCode::Persona,
        ),
        (
            KitError::Agent(AgentError::Checkpoint("torn".into())),
            ErrorCode::Agent,
        ),
        (
            KitError::Tool(ToolError::UnknownTool("t".into())),
            ErrorCode::Tool,
        ),
        (
            KitError::Workflow(WorkflowError::new("w.toml", "nodes", "empty")),
            ErrorCode::Workflow,
        ),
        (
            KitError::Graph(GraphError::Setup("no node".into())),
            ErrorCode::Graph,
        ),
        (
            KitError::Store(CoreError::InvalidMessage("bad".into())),
            ErrorCode::Store,
        ),
        (
            KitError::Failed {
                run_id,
                reason: "boom".into(),
            },
            ErrorCode::Failed,
        ),
        (
            KitError::Failed {
                run_id,
                reason: "Auth: vendor said host model callback failed: offline".into(),
            },
            ErrorCode::Failed,
        ),
        (
            KitError::HostFailed {
                run_id,
                reason: "Host: host model callback failed: offline".into(),
            },
            ErrorCode::HostCallback,
        ),
        (
            KitError::Paused {
                run_id,
                reason: PauseReason::Budget {
                    limit: "run".into(),
                },
            },
            ErrorCode::Paused,
        ),
        (KitError::Cancelled { run_id }, ErrorCode::Cancelled),
        (
            KitError::InRun {
                run_id,
                source: Box::new(KitError::Store(CoreError::InvalidMessage("full".into()))),
            },
            ErrorCode::Store,
        ),
        (
            KitError::InRun {
                run_id,
                source: Box::new(KitError::Agent(AgentError::Checkpoint("torn".into()))),
            },
            ErrorCode::Agent,
        ),
        (
            KitError::Retries {
                run_id,
                attempts: 3,
                last_error: "slow down".into(),
            },
            ErrorCode::Retries,
        ),
    ];
    #[cfg(feature = "knowledge")]
    let all = {
        let mut all = all;
        all.push((
            KitError::Context(troupekit_context::ContextError::Invalid("x".into())),
            ErrorCode::Context,
        ));
        all
    };
    all
}

#[test]
fn every_kit_error_has_its_code() {
    let run_id = RunId::new();
    for (kit, code) in kit_errors(run_id) {
        let message = kit.to_string();
        let carries_run = matches!(
            kit,
            KitError::Failed { .. }
                | KitError::HostFailed { .. }
                | KitError::Paused { .. }
                | KitError::Retries { .. }
                | KitError::Cancelled { .. }
                | KitError::InRun { .. }
        );
        let err = FfiError::from(kit);
        assert_eq!(err.code, code, "{message}");
        assert_eq!(err.message, message);
        let expected = carries_run.then(|| run_id.to_string());
        assert_eq!(err.run_id, expected, "{message}");
    }
}

#[test]
fn fallback_code_is_internal() {
    assert_eq!(ErrorCode::Internal as u32, 99);
}

#[test]
fn codes_are_stable_numbers() {
    let codes = [
        (ErrorCode::Config, 1),
        (ErrorCode::MissingKey, 2),
        (ErrorCode::Catalog, 3),
        (ErrorCode::Persona, 4),
        (ErrorCode::Agent, 5),
        (ErrorCode::Tool, 6),
        (ErrorCode::Workflow, 7),
        (ErrorCode::Graph, 8),
        (ErrorCode::Store, 9),
        (ErrorCode::Context, 10),
        (ErrorCode::Failed, 11),
        (ErrorCode::Paused, 12),
        (ErrorCode::Retries, 13),
        (ErrorCode::Cancelled, 14),
        (ErrorCode::HostCallback, 15),
        (ErrorCode::InvalidArgument, 16),
        (ErrorCode::Unsupported, 17),
        (ErrorCode::Panic, 18),
        (ErrorCode::Internal, 99),
    ];
    for (code, number) in codes {
        assert_eq!(code as u32, number, "{code:?}");
    }
}

#[tokio::test]
async fn error_message_never_holds_the_key() {
    let secret = "sk-test-very-secret-value";
    let err = AgentBuilder::new("calc".into())
        .instructions("Add numbers.".into())
        .model("nobody/x".into())
        .api_key(secret.into())
        .build()
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Catalog, "{err}");
    assert!(!err.message.contains(secret), "{err}");
    assert!(!format!("{err:?}").contains(secret));
}

#[test]
fn lease_lost_maps_to_store_with_its_run() {
    let run_id = RunId::new();
    let entry = troupekit_tools::OwedEntry::new(
        "user-1",
        troupekit_core::event::Usage {
            cost_usd_micros: 700,
            ..Default::default()
        },
        None,
        None,
    );
    let unsettled = vec![troupekit_graph::settle::Unsettled {
        entry,
        reason: "ledger full".into(),
    }];
    let err = FfiError::from(KitError::LeaseLost {
        run_id,
        unsettled,
        source: CoreError::Store("saved by another holder".into()),
    });
    assert_eq!(err.code, ErrorCode::Store, "{err}");
    assert_eq!(err.run_id, Some(run_id.to_string()));
    assert!(err.message.contains("lost its lease"), "{err}");
    assert!(err.message.contains("user-1 700 micro-USD"), "{err}");
    assert!(err.message.contains("ledger full"), "{err}");
}

#[cfg(not(feature = "sqlite"))]
#[tokio::test]
async fn sqlite_without_the_feature_is_unsupported() {
    let text = "sqlite needs troupekit built with the sqlite feature";
    let agent = AgentBuilder::new("calc".into()).sqlite("runs.db".into());
    let err = agent.build().await.unwrap_err();
    assert_eq!(
        (err.code, err.message.as_str()),
        (ErrorCode::Unsupported, text)
    );
    let graph = troupekit_ffi_core::GraphBuilder::new("flow".into()).sqlite("runs.db".into());
    let err = graph.build().await.unwrap_err();
    assert_eq!(
        (err.code, err.message.as_str()),
        (ErrorCode::Unsupported, text)
    );
}

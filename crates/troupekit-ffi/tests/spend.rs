use troupekit_ffi::{AgentBuilder, ErrorCode, TroupekitError};

/// A zero `hold_ms` given through the UniFFI adapter is refused at build.
/// Input: `spend_ledger` with `Some(0)`. Output: passes when build fails with
/// `InvalidArgument` naming `hold_ms`, so an adapter that drops it fails.
#[tokio::test]
async fn a_zero_hold_is_refused_through_the_adapter() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("spend.db").to_string_lossy().into_owned();
    let Err(err) = AgentBuilder::new("spender".into())
        .instructions("Answer.".into())
        .spend_ledger(db, "k".into(), 5, Some(0))
        .build()
        .await
    else {
        panic!("a zero hold must fail the build");
    };
    let TroupekitError::Failure { code, detail, .. } = err;
    assert_eq!(code, ErrorCode::InvalidArgument as u32, "{detail}");
    assert!(detail.contains("hold_ms"), "{detail}");
}

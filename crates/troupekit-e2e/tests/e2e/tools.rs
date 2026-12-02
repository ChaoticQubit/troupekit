use crate::harness::{ANTHROPIC, Mode, Spend};
use crate::row;
use std::sync::Arc;
use troupekit::prelude::*;
use troupekit::tools::{EnvSecrets, GuardedHttp, HttpLimits, http_toolkit_from_toml, web_fetch};

const PAGE: &str = r#"
[[tool]]
name = "example_page"
description = "Returns the text of the example.com home page."
method = "GET"
url = "https://example.com/"
headers = { Accept = "text/html" }
schema = { type = "object", properties = {} }
"#;

/// Returns the guarded transport a user hands to web tools.
/// Input: none. Output: the transport.
fn guarded() -> Arc<GuardedHttp> {
    Arc::new(GuardedHttp::new(HttpLimits::default()))
}

#[tokio::test]
async fn web_fetch_reads_a_public_page() {
    let row = row!(
        "tools.web_fetch",
        "tools::web_fetch_reads_a_public_page",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let reader = Agent::new("reader")
        .instructions("Use web_fetch to read pages. Reply with the page's main heading only.")
        .tool_arc(web_fetch(guarded(), 4_000));
    let outcome = ANTHROPIC
        .agent(reader, &spend)
        .run_with("What is the main heading of https://example.com/ ?")
        .await
        .expect("answer");
    row.spent(outcome.usage().cost_usd_micros);
    assert!(
        outcome.text().contains("Example Domain"),
        "{}",
        outcome.text()
    );
}

#[tokio::test]
async fn declarative_http_tool_calls_the_endpoint() {
    let row = row!(
        "tools.http",
        "tools::declarative_http_tool_calls_the_endpoint",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let kit = http_toolkit_from_toml("site", PAGE, &EnvSecrets, guarded()).expect("load the tools");
    let reader = Agent::new("reader")
        .instructions("Use example_page to read the page. Reply with its main heading only.")
        .toolkit(kit);
    let outcome = ANTHROPIC
        .agent(reader, &spend)
        .run_with("What is the main heading of the example page?")
        .await
        .expect("answer");
    row.spent(outcome.usage().cost_usd_micros);
    assert!(
        outcome.text().contains("Example Domain"),
        "{}",
        outcome.text()
    );
}

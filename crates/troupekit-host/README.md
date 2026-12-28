# troupekit-host

Process queued graph runs from a request handler with `Runner::tick`. This handler limits each invocation to two jobs and stops starting new claims after 250 milliseconds.

```sh
cargo add troupekit-host
```

```rust
use troupekit_host::{HostError, Runner, TickOptions};

pub async fn process(runner: &Runner) -> Result<usize, HostError> {
    let options = TickOptions { max_jobs: 2, budget_ms: 250 };
    let report = runner.tick(options).await?;
    Ok(report.processed)
}
```

A step already in progress can outlast the budget. Allow time for it to finish and save a checkpoint. Use `Runner::work` for a continuous worker.

`InMemQueue` is local to the process. For restart recovery, configure a durable queue and checkpoint store.

[API reference](https://docs.rs/troupekit-host) · [Workflows](https://troupekit.org/concepts/workflows.html)

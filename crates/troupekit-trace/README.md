# troupekit-trace

Capture selected trace events in memory for a test. This scope records a rule check and inspects the emitted JSON lines.

```sh
cargo add troupekit-trace
```

```rust
use std::sync::Arc;
use troupekit_trace::{MemorySink, Trace, TraceSet, Tracer, trace};

let sink = Arc::new(MemorySink::default());
let tracer = Tracer::builder()
    .categories(TraceSet::none().with(Trace::Laws))
    .sink(sink.clone())
    .build()
    .unwrap();
tracer.enter(|| trace!(Trace::Laws, "law.check", held = true));
drop(tracer);

assert!(sink.lines().iter().any(|line| line.contains("law.check")));
```

`MemorySink` keeps records in the current process. For a trace file, supply a `JsonlSink` instead. Keep credentials and personal data out of event fields. The `view` module can read and render saved traces.

[API reference](https://docs.rs/troupekit-trace) · [Tracing](https://troupekit.org/concepts/tracing.html)

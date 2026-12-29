# troupekit-cli

Install the `troupekit` executable to index documents, inspect a trace or follow the process log. Run the indexing example in an empty directory.

```sh
cargo install troupekit-cli
```

```sh
mkdir notes
printf 'Returns are accepted within 30 days.\n' > notes/returns.md
troupekit ingest notes --db notes.db --embedder hashing:256
```

This creates a SQLite index with a local hashing embedder. Search it with the same embedder. To switch to a semantic embedding model, build a separate index.

For an existing trace, `troupekit trace run.jsonl --html report.html` writes a report. From the application directory, `troupekit logs --level warn --follow` streams warnings and errors.

[Reading traces](https://troupekit.org/concepts/tracing.html) · [Knowledge guide](https://troupekit.org/concepts/knowledge.html)

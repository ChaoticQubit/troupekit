use crate::harness::Mode;
use crate::row;
use std::collections::BTreeMap;
use troupekit::context::chunk::ChunkConfig;
use troupekit::context::embed::HashingEmbedder;
use troupekit::context::hybrid::{hybrid_search, HybridConfig};
use troupekit::context::ingest::{ingest, Document, Origin, META_SOURCE};
use troupekit::core::store::Filter;
use troupekit::{SqliteStore, VectorSettings};

const DIMS: usize = 256;

const DOCS: [(&str, &str); 3] = [
    (
        "refunds.md",
        "Refunds go back to the original card within 47 days of the request.",
    ),
    (
        "shipping.md",
        "Parcels ship from the north warehouse and arrive in three working days.",
    ),
    (
        "accounts.md",
        "Reset a forgotten password from the sign-in page with the email link.",
    ),
];

#[tokio::test]
async fn hybrid_search_finds_the_ingested_doc() {
    let _row = row!(
        "context.retrieval",
        "retrieval::hybrid_search_finds_the_ingested_doc",
        Mode::Offline
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let store = SqliteStore::open(dir.path().join("kb.db"))
        .await
        .expect("open the store");
    let vectors = store
        .vectors("help", VectorSettings::new(DIMS))
        .await
        .expect("vector index");
    let embedder = HashingEmbedder::new(DIMS);
    let chunks = ChunkConfig {
        max_tokens: 200,
        overlap_tokens: 20,
    };
    for (source, text) in DOCS {
        let doc = Document {
            scope: "help".into(),
            source: source.into(),
            text: text.into(),
            at_ms: 0,
            origin: Origin::Internal,
            meta: BTreeMap::new(),
        };
        let n = ingest(&vectors, &embedder, &doc, &chunks)
            .await
            .expect("ingest");
        assert!(n >= 1, "{source} gave no chunk");
    }
    let cfg = HybridConfig::default().with_top_k(3);
    for (query, want) in [
        ("how long does a card refund take", "refunds.md"),
        ("forgotten password", "accounts.md"),
    ] {
        let hits = hybrid_search(
            &vectors,
            &vectors,
            &embedder,
            query,
            &["help"],
            &Filter::default(),
            &cfg,
        )
        .await
        .expect("search");
        let top = hits.first().expect("a hit");
        assert_eq!(
            top.record.meta.get(META_SOURCE).map(String::as_str),
            Some(want),
            "{query}: {hits:?}"
        );
    }
}

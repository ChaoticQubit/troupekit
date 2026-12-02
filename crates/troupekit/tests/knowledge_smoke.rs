use troupekit::context::embed::HashingEmbedder;
use troupekit::context::hybrid::{HybridConfig, HybridMode, hybrid_search};
use troupekit::core::store::Filter;
use troupekit::knowledge::{IngestSettings, ingest_dir};
use troupekit::{HnswParams, IndexKind, SqliteStore, VectorSettings};

const DIMS: usize = 64;

#[tokio::test]
async fn knowledge_smoke_open_ingest_search() {
    for kind in [
        IndexKind::BruteForce,
        IndexKind::Hnsw(HnswParams::default()),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        std::fs::write(
            docs.join("returns.md"),
            "# Returns\n\nUnused items can be returned within 30 days of delivery.",
        )
        .unwrap();
        let store = SqliteStore::open(dir.path().join("smoke.db"))
            .await
            .unwrap();
        let vectors = store
            .vectors("docs", VectorSettings::new(DIMS).with_kind(kind.clone()))
            .await
            .unwrap();
        let embedder = HashingEmbedder::new(DIMS);
        let report = ingest_dir(&vectors, &embedder, &docs, &IngestSettings::default())
            .await
            .unwrap();
        assert_eq!((report.added, report.failed.len()), (1, 0), "{kind:?}");
        assert!(report.chunks >= 1);
        for mode in [HybridMode::Keyword, HybridMode::Vector, HybridMode::Hybrid] {
            let cfg = HybridConfig::default().with_mode(mode);
            let hits = hybrid_search(
                &vectors,
                &vectors,
                &embedder,
                "returned within 30 days",
                &["docs"],
                &Filter::default(),
                &cfg,
            )
            .await
            .unwrap();
            assert_eq!(
                hits.first().map(|h| h.record.meta["source"].as_str()),
                Some("returns.md"),
                "{kind:?} {mode:?}"
            );
        }
    }
}

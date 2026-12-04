//! Vector and keyword cases: dims, cosine order against a brute-force
//! scan, the metadata filter, `k`, replace by id and BM25 order.

use crate::{Cap, Case, CaseFuture, DIMS, Opened, ensure, ok, slot};
use std::collections::BTreeMap;
use std::sync::Arc;
use troupekit_core::error::CoreError;
use troupekit_core::store::{Filter, KeywordStore, Scored, VectorRecord, VectorStore};

/// Records in the brute-force comparison.
const CORPUS: usize = 60;

/// Hits compared in the brute-force comparison.
const TOP_K: usize = 10;

/// Score difference allowed between a backend and the reference cosine.
const SCORE_TOLERANCE: f32 = 1e-4;

/// The vector and keyword cases. Output: the cases in run order.
pub(crate) fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "vectors_refuse_other_dims",
            needs: &[Cap::Vectors],
            body: other_dims,
        },
        Case {
            name: "vector_search_matches_a_brute_force_scan",
            needs: &[Cap::Vectors],
            body: brute_force,
        },
        Case {
            name: "vector_filter_and_k_bound_the_hits",
            needs: &[Cap::Vectors],
            body: filter_and_k,
        },
        Case {
            name: "keyword_search_ranks_by_bm25",
            needs: &[Cap::Vectors, Cap::Keyword],
            body: keyword,
        },
    ]
}

fn meta(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

fn rec(id: &str, vector: Vec<f32>, text: &str, pairs: &[(&str, &str)]) -> VectorRecord {
    VectorRecord {
        id: id.to_string(),
        vector,
        text: text.to_string(),
        meta: meta(pairs),
    }
}

/// A fixed pseudo-random vector for `seed`, so every backend sees the
/// same corpus. Input: the seed. Output: `DIMS` floats in [-1, 1).
fn vector(seed: u64) -> Vec<f32> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..DIMS)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let unit = (state >> 40) as f32 / (1u64 << 24) as f32;
            unit * 2.0 - 1.0
        })
        .collect()
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    dot / (na * nb)
}

fn ids(hits: &[Scored]) -> Vec<&str> {
    hits.iter().map(|h| h.id.as_str()).collect()
}

async fn vectors(opened: &dyn Opened) -> Result<Arc<dyn VectorStore>, String> {
    let stores = ok(opened.handle().await, "handle")?;
    slot(&stores.vectors, "Vectors")
}

fn other_dims(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let v = vectors(opened).await?;
        ensure!(v.dims() == DIMS, "dims is {}, not {DIMS}", v.dims());
        let long = rec("long", vec![0.5; DIMS + 1], "too long", &[]);
        ensure!(
            matches!(
                v.upsert(vec![long]).await,
                Err(CoreError::DimensionMismatch { .. })
            ),
            "a vector of other dims was stored"
        );
        ensure!(
            matches!(
                v.search(&[0.5; 3], 5, &Filter::default()).await,
                Err(CoreError::DimensionMismatch { .. })
            ),
            "a query of other dims was searched"
        );
        Ok(())
    })
}

fn brute_force(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let v = vectors(opened).await?;
        let corpus: Vec<VectorRecord> = (0..CORPUS)
            .map(|i| {
                rec(
                    &format!("r{i:02}"),
                    vector(i as u64 + 1),
                    &format!("record {i}"),
                    &[],
                )
            })
            .collect();
        ok(v.upsert(corpus.clone()).await, "upsert")?;
        let query = vector(9_999);
        let mut want: Vec<(f32, &str)> = corpus
            .iter()
            .map(|r| (cosine(&query, &r.vector), r.id.as_str()))
            .collect();
        want.sort_by(|a, b| b.0.total_cmp(&a.0));
        want.truncate(TOP_K);
        let hits = ok(v.search(&query, TOP_K, &Filter::default()).await, "search")?;
        ensure!(hits.len() == TOP_K, "{} hits, not {TOP_K}", hits.len());
        for (hit, (score, id)) in hits.iter().zip(&want) {
            ensure!(
                hit.id == *id,
                "hits are {:?}, the scan ranks {:?}",
                ids(&hits),
                want.iter().map(|w| w.1).collect::<Vec<_>>()
            );
            ensure!(
                (hit.score - score).abs() < SCORE_TOLERANCE,
                "{id} scores {} against {score}",
                hit.score
            );
        }
        let other = vectors(opened).await?;
        let again = ok(
            other.search(&query, TOP_K, &Filter::default()).await,
            "search",
        )?;
        ensure!(ids(&again) == ids(&hits), "another handle ranks other hits");
        Ok(())
    })
}

fn filter_and_k(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let v = vectors(opened).await?;
        let records = vec![
            rec("en1", vector(1), "hello", &[("lang", "en"), ("team", "a")]),
            rec("en2", vector(2), "hi", &[("lang", "en"), ("team", "b")]),
            rec(
                "fr1",
                vector(3),
                "bonjour",
                &[("lang", "fr"), ("team", "a")],
            ),
        ];
        ok(v.upsert(records).await, "upsert")?;
        let query = vector(1);
        let en = Filter(meta(&[("lang", "en")]));
        let mut got = ids(&ok(v.search(&query, 10, &en).await, "search")?)
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>();
        got.sort();
        ensure!(got == ["en1", "en2"], "lang=en matched {got:?}");
        let both = Filter(meta(&[("lang", "en"), ("team", "a")]));
        let hits = ok(v.search(&query, 10, &both).await, "search")?;
        ensure!(
            ids(&hits) == ["en1"],
            "lang=en and team=a matched {:?}",
            ids(&hits)
        );
        let none = Filter(meta(&[("lang", "de")]));
        ensure!(
            ok(v.search(&query, 10, &none).await, "search")?.is_empty(),
            "lang=de matched records"
        );
        let all = ok(v.search(&query, 10, &Filter::default()).await, "search")?;
        ensure!(all.len() == 3, "k above the count gave {} hits", all.len());
        ensure!(
            all[0].id == "en1",
            "the identical vector does not rank first"
        );
        ensure!(
            ok(v.search(&query, 1, &Filter::default()).await, "search")?.len() == 1,
            "k = 1 gave other than 1 hit"
        );
        ensure!(
            ok(v.search(&query, 0, &Filter::default()).await, "search")?.is_empty(),
            "k = 0 gave hits"
        );
        ok(
            v.upsert(vec![rec("en1", vector(1), "replaced", &[("lang", "en")])])
                .await,
            "upsert again",
        )?;
        let hits = ok(v.search(&query, 10, &Filter::default()).await, "search")?;
        ensure!(hits.len() == 3, "an upsert of a known id added a record");
        let first = &hits[0];
        ensure!(
            first.id == "en1" && first.text == "replaced",
            "the upsert did not replace en1: {first:?}"
        );
        ensure!(
            first.meta == meta(&[("lang", "en")]),
            "the upsert kept the old metadata"
        );
        Ok(())
    })
}

fn keyword(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let stores = ok(opened.handle().await, "handle")?;
        let v = slot(&stores.vectors, "Vectors")?;
        let k: Arc<dyn KeywordStore> = slot(&stores.keyword, "Keyword")?;
        let flat = vec![1.0; DIMS];
        let mut records = vec![
            rec(
                "once",
                flat.clone(),
                "a refund is paid once the parcel is back at the warehouse",
                &[("team", "a")],
            ),
            rec(
                "twice",
                flat.clone(),
                "refund policy: refund in 14 days",
                &[("team", "a")],
            ),
            rec(
                "none",
                flat.clone(),
                "shipping takes two days",
                &[("team", "a")],
            ),
            rec("other", flat.clone(), "refund for team b", &[("team", "b")]),
        ];
        records.extend((0..8).map(|i| {
            rec(
                &format!("filler{i}"),
                flat.clone(),
                &format!("shipping note number {i}"),
                &[],
            )
        }));
        ok(v.upsert(records).await, "upsert")?;
        let team_a = Filter(meta(&[("team", "a")]));
        let hits = ok(k.search_text("Refund", 10, &team_a).await, "search_text")?;
        ensure!(
            ids(&hits) == ["twice", "once"],
            "refund in team a ranks {:?}",
            ids(&hits)
        );
        ensure!(
            hits.iter().all(|h| h.score > 0.0),
            "a keyword hit scores at or below zero"
        );
        ensure!(
            hits[0].score > hits[1].score,
            "two refunds do not outrank one"
        );
        let all = ok(
            k.search_text("refund", 10, &Filter::default()).await,
            "search_text",
        )?;
        ensure!(
            all.len() == 3,
            "refund without a filter matched {:?}",
            ids(&all)
        );
        let one = ok(
            k.search_text("refund", 1, &Filter::default()).await,
            "search_text",
        )?;
        ensure!(ids(&one) == ["twice"], "k = 1 ranks {:?}", ids(&one));
        ensure!(
            ok(
                k.search_text("absent", 10, &Filter::default()).await,
                "search_text"
            )?
            .is_empty(),
            "an absent word matched"
        );
        Ok(())
    })
}

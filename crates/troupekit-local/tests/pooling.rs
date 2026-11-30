use crate::pooling_src::{embedding_pooling, Pooling};

#[test]
fn embeddings_read_the_pooling_the_model_declares() {
    assert_eq!(embedding_pooling(0), Ok(Pooling::TokenMean));
    for pooled in [1, 2, 3] {
        assert_eq!(embedding_pooling(pooled), Ok(Pooling::Sequence), "{pooled}");
    }
    let rank = embedding_pooling(4).unwrap_err();
    assert!(rank.contains('4'), "{rank}");
    assert!(embedding_pooling(-1).is_err());
}

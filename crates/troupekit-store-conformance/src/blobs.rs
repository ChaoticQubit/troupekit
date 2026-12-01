//! Blob cases: round trip, replace, unknown path and the size cap.

use crate::{ensure, ok, slot, Cap, Case, CaseFuture, Opened, BLOB_CAP};
use std::sync::Arc;
use troupekit_core::error::CoreError;
use troupekit_core::store::BlobStore;

/// The blob cases. Output: the cases in run order.
pub(crate) fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "blobs_round_trip_and_replace",
            needs: &[Cap::Blobs],
            body: round_trip,
        },
        Case {
            name: "unknown_blob_is_not_found",
            needs: &[Cap::Blobs],
            body: unknown,
        },
        Case {
            name: "blob_above_the_cap_is_too_large",
            needs: &[Cap::Blobs, Cap::BlobCap],
            body: above_cap,
        },
    ]
}

async fn blobs(opened: &dyn Opened) -> Result<Arc<dyn BlobStore>, String> {
    let stores = ok(opened.handle().await, "handle")?;
    slot(&stores.blobs, "Blobs")
}

fn round_trip(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let b = blobs(opened).await?;
        ok(b.put("runs/a.bin", vec![0, 1, 255]).await, "put")?;
        ensure!(
            ok(b.get("runs/a.bin").await, "get")? == [0, 1, 255],
            "the bytes changed"
        );
        ok(b.put("runs/a.bin", vec![7]).await, "put again")?;
        ensure!(
            ok(b.get("runs/a.bin").await, "get")? == [7],
            "put did not replace the bytes"
        );
        ok(b.put("empty", Vec::new()).await, "put empty")?;
        ensure!(
            ok(b.get("empty").await, "get")?.is_empty(),
            "an empty blob came back with bytes"
        );
        let other = blobs(opened).await?;
        ensure!(
            ok(other.get("runs/a.bin").await, "get")? == [7],
            "another handle reads other bytes"
        );
        Ok(())
    })
}

fn unknown(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let b = blobs(opened).await?;
        ensure!(
            matches!(b.get("never/put").await, Err(CoreError::NotFound(_))),
            "an unknown path is not NotFound"
        );
        Ok(())
    })
}

fn above_cap(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let b = blobs(opened).await?;
        let cap = usize::try_from(BLOB_CAP).map_err(|e| e.to_string())?;
        ok(b.put("at", vec![1; cap]).await, "put at the cap")?;
        ensure!(
            matches!(
                b.put("over", vec![1; cap + 1]).await,
                Err(CoreError::TooLarge(_))
            ),
            "a blob one byte over the cap was accepted"
        );
        ensure!(
            matches!(b.get("over").await, Err(CoreError::NotFound(_))),
            "a refused blob was kept"
        );
        Ok(())
    })
}

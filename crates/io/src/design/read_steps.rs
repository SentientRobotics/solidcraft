//! Container read driven by the browser's frame budget, including large compressed STEP sources
//! and the optional model cache. A stopped open drops the reader and the data it holds.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use super::{
    CacheStanding, DesignContainerReader, DesignFile, FileSource, Result, extract_container_refs, imports_of, is_container_source, max_design,
    native_cache, open_regular_file, read_plain_design,
};

/// A design being read by a single-threaded caller. Poll this once per frame until it finishes.
pub struct DesignReadSteps {
    reading: Option<Pin<Box<dyn Future<Output = Result<DesignFile>>>>>,
}

impl DesignReadSteps {
    /// Open and check the source within the regular design read limits.
    pub fn start(path: &str, verify: bool) -> Result<Self> {
        let source = open_regular_file(path)?;
        Ok(Self { reading: Some(Box::pin(read(source, verify))) })
    }

    /// Advance the read while the caller has budget. Pending reads need the next frame's poll.
    pub fn step(&mut self, in_budget: &dyn Fn() -> bool) -> Option<Result<DesignFile>> {
        let read = self.reading.as_mut()?;
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            match read.as_mut().poll(&mut cx) {
                Poll::Ready(result) => {
                    self.reading = None;
                    return Some(result);
                }
                Poll::Pending if !in_budget() => return None,
                Poll::Pending => {}
            }
        }
    }
}

pub(super) async fn yield_once() {
    let mut yielded = false;
    std::future::poll_fn(|_| if std::mem::replace(&mut yielded, true) { Poll::Ready(()) } else { Poll::Pending }).await;
}

async fn read(mut source: FileSource, verify: bool) -> Result<DesignFile> {
    #[cfg(not(target_arch = "wasm32"))]
    let disk = crate::design_lock::FileStamp::from_file(&source);
    #[cfg(target_arch = "wasm32")]
    let disk = None;
    if !is_container_source(&mut source)? {
        return read_plain_design(source, disk);
    }
    let mut reader = DesignContainerReader::new(&mut source)?;
    let signed = reader.has_provenance();
    let metadata = reader.reader.document(max_design())?;
    let cache =
        if !signed && reader.has_model_cache() { native_cache::read_geometry_in_steps(&mut reader.reader, &metadata).await.ok() } else { None };
    let (model, stale) = match cache {
        Some((model, CacheStanding::Current)) => (Some(model), None),
        Some((model, CacheStanding::Stale)) => (None, Some(model)),
        None => (None, None),
    };
    let chain = reader.provenance_chain();
    let report = if verify { reader.provenance() } else { None };
    if let Ok(refs) = extract_container_refs(&metadata) {
        for name in refs.features.values().filter_map(|f| f.step_blob.as_deref()) {
            // The document reader decides whether a reference is required, including fields from
            // later formats that can be kept without using them. Its refusals stay authoritative.
            let _ = reader.reader.preload_blob_in_steps(name, "step", yield_once).await;
        }
    }
    yield_once().await;
    let doc = reader.read_document()?;
    let model = model.or_else(|| stale.as_ref().and_then(|stale| imports_of(&doc, stale)));
    #[cfg(not(target_arch = "wasm32"))]
    let disk = disk.map(|stamp| stamp.with_file_digest(&mut source));
    Ok(DesignFile { doc, disk, model, signed, chain, report, stale })
}

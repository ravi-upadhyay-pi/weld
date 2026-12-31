use std::collections::BTreeMap;
use std::fs;
use std::mem;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;

use anyhow::Error;
use anyhow::Result;
use parking_lot::Mutex;

use crate::cache::local::LocalCache;
use crate::cache::reapi::ReapiClient;
use crate::cache::reapi_codec::encode_reapi_tree;
use crate::model::ActionResultValue;
use crate::model::ArtifactValue;
use crate::model::Digest;

const BATCH_ENTRY_OVERHEAD_BYTES: u64 = 128;
const MAX_CONCURRENT_TRANSFERS: usize = 6;

enum UploadTask {
    Batch(Vec<(Digest, UploadSource)>),
    Stream(Digest, UploadSource),
}

enum UploadSource {
    Memory(Vec<u8>),
    File(PathBuf),
}

enum DownloadTask {
    Batch(Vec<Digest>),
    Stream(Digest),
}

struct UploadCandidates {
    tree_digests: BTreeMap<String, Digest>,
    tree_by_hash: BTreeMap<String, Vec<u8>>,
    all_digests: Vec<Digest>,
}

/// Uploads missing file blobs and serialized REAPI `Tree` blobs concurrently before publishing `ActionResult`.
pub(crate) fn upload_action_result(
    client: &ReapiClient,
    action_digest: &Digest,
    result: &ActionResultValue,
    local: &LocalCache,
) -> Result<()> {
    client.ensure_capabilities()?;
    let candidates = collect_upload_candidates(result)?;
    let unverified: Vec<Digest> = candidates
        .all_digests
        .iter()
        .filter(|digest| !client.is_known_remote(&digest.sha256))
        .cloned()
        .collect();
    let missing = if unverified.is_empty() {
        Vec::new()
    } else {
        client.find_missing_blobs(&unverified)?
    };
    let Some(tasks) = plan_upload_tasks(
        missing,
        &candidates.tree_by_hash,
        local,
        client.stream_threshold(),
        client.max_batch_limit(),
    )?
    else {
        return Ok(());
    };
    run_bounded_parallel(&tasks, |task| match task {
        UploadTask::Stream(digest, UploadSource::Memory(bytes)) => {
            client.put_blob_stream(digest, bytes)
        }
        UploadTask::Stream(digest, UploadSource::File(path)) => {
            client.put_blob_from_file(digest, path)
        }
        UploadTask::Batch(items) => {
            let mut payload = Vec::with_capacity(items.len());
            for (digest, source) in items {
                let bytes = match source {
                    UploadSource::Memory(raw) => raw.clone(),
                    UploadSource::File(path) => fs::read(path)?,
                };
                payload.push((digest.clone(), bytes));
            }
            client.batch_update_blobs(&payload)
        }
    })?;
    client.update_action_result(action_digest, result, &candidates.tree_digests)
}

/// Fetches blobs concurrently via `BatchReadBlobs` and `ByteStream/Read`.
pub(crate) fn batch_get_blobs(
    client: &ReapiClient,
    digests: &[Digest],
) -> Result<BTreeMap<String, Vec<u8>>> {
    if digests.is_empty() {
        return Ok(BTreeMap::new());
    }
    client.ensure_capabilities()?;
    let tasks = plan_download_tasks(digests, client.stream_threshold(), client.max_batch_limit());
    let results = Mutex::new(BTreeMap::new());
    run_bounded_parallel(&tasks, |task| match task {
        DownloadTask::Stream(digest) => {
            if let Some(bytes) = client.get_blob_stream(digest)? {
                results.lock().insert(digest.sha256.clone(), bytes);
            }
            Ok(())
        }
        DownloadTask::Batch(batch) => {
            let mut local_map = BTreeMap::new();
            client.read_small_batch(batch, &mut local_map)?;
            results.lock().extend(local_map);
            Ok(())
        }
    })?;
    Ok(results.into_inner())
}

/// Downloads missing blobs concurrently into `local`, streaming large blobs directly to disk.
pub(crate) fn batch_download_to_local(
    client: &ReapiClient,
    digests: &[Digest],
    local: &LocalCache,
) -> Result<bool> {
    if digests.is_empty() {
        return Ok(true);
    }
    client.ensure_capabilities()?;
    let tasks = plan_download_tasks(digests, client.stream_threshold(), client.max_batch_limit());
    let all_found = AtomicBool::new(true);
    run_bounded_parallel(&tasks, |task| match task {
        DownloadTask::Stream(digest) => {
            if !client.get_blob_stream_to_local(digest, local)? {
                all_found.store(false, Ordering::Release);
            }
            Ok(())
        }
        DownloadTask::Batch(batch) => {
            let mut local_map = BTreeMap::new();
            client.read_small_batch(batch, &mut local_map)?;
            for digest in batch {
                let Some(bytes) = local_map.get(&digest.sha256) else {
                    all_found.store(false, Ordering::Release);
                    continue;
                };
                local.put_bytes(bytes)?;
            }
            Ok(())
        }
    })?;
    Ok(all_found.load(Ordering::Acquire))
}

fn plan_upload_tasks(
    missing: Vec<Digest>,
    tree_by_hash: &BTreeMap<String, Vec<u8>>,
    local: &LocalCache,
    threshold: u64,
    max_batch: u64,
) -> Result<Option<Vec<UploadTask>>> {
    let mut tasks = Vec::new();
    let mut small_batch: Vec<(Digest, UploadSource)> = Vec::new();
    let mut batch_bytes = 0u64;
    for digest in missing {
        let entry_cost = batch_entry_cost(&digest);
        let source = match tree_by_hash.get(&digest.sha256) {
            Some(bytes) => UploadSource::Memory(bytes.clone()),
            None => {
                let Some(blob_path) = local.verified_blob_path(&digest.sha256)? else {
                    // Skip remote AC upload for metadata-only outputs evicted remotely and absent locally.
                    return Ok(None);
                };
                UploadSource::File(blob_path)
            }
        };
        if digest.size_bytes >= threshold || entry_cost > max_batch {
            tasks.push(UploadTask::Stream(digest, source));
            continue;
        }
        if !small_batch.is_empty() && batch_bytes.saturating_add(entry_cost) > max_batch {
            tasks.push(UploadTask::Batch(mem::take(&mut small_batch)));
            batch_bytes = 0;
        }
        batch_bytes = batch_bytes.saturating_add(entry_cost);
        small_batch.push((digest, source));
    }
    if !small_batch.is_empty() {
        tasks.push(UploadTask::Batch(small_batch));
    }
    Ok(Some(tasks))
}

fn plan_download_tasks(digests: &[Digest], threshold: u64, max_batch: u64) -> Vec<DownloadTask> {
    let mut tasks = Vec::new();
    let mut small = Vec::new();
    let mut small_bytes = 0u64;
    for digest in digests {
        let entry_cost = batch_entry_cost(digest);
        if digest.size_bytes >= threshold || entry_cost > max_batch {
            tasks.push(DownloadTask::Stream(digest.clone()));
            continue;
        }
        if !small.is_empty() && small_bytes.saturating_add(entry_cost) > max_batch {
            tasks.push(DownloadTask::Batch(mem::take(&mut small)));
            small_bytes = 0;
        }
        small_bytes = small_bytes.saturating_add(entry_cost);
        small.push(digest.clone());
    }
    if !small.is_empty() {
        tasks.push(DownloadTask::Batch(small));
    }
    tasks
}

fn collect_upload_candidates(result: &ActionResultValue) -> Result<UploadCandidates> {
    let mut tree_digests = BTreeMap::new();
    let mut tree_by_hash = BTreeMap::new();
    let mut candidates: BTreeMap<String, Digest> = BTreeMap::new();
    for (path, value) in &result.outputs {
        match value {
            ArtifactValue::File { digest, .. } => {
                candidates.insert(digest.sha256.clone(), digest.clone());
            }
            ArtifactValue::Directory { manifest } => {
                let (tree_bytes, tree_digest) = encode_reapi_tree(manifest)?;
                candidates.insert(tree_digest.sha256.clone(), tree_digest.clone());
                tree_digests.insert(path.clone(), tree_digest.clone());
                tree_by_hash.insert(tree_digest.sha256, tree_bytes);
                for entry in manifest.entries.iter() {
                    if entry.symlink_target.is_none() {
                        candidates.insert(entry.digest.sha256.clone(), entry.digest.clone());
                    }
                }
            }
        }
    }
    Ok(UploadCandidates {
        tree_digests,
        tree_by_hash,
        all_digests: candidates.into_values().collect(),
    })
}

pub(super) fn batch_entry_cost(digest: &Digest) -> u64 {
    digest.size_bytes.saturating_add(BATCH_ENTRY_OVERHEAD_BYTES)
}

fn run_bounded_parallel<T: Sync>(
    tasks: &[T],
    worker: impl Fn(&T) -> Result<()> + Sync,
) -> Result<()> {
    if tasks.len() <= 1 {
        for task in tasks {
            worker(task)?;
        }
        return Ok(());
    }
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let first_err: Mutex<Option<Error>> = Mutex::new(None);
    let worker_count = MAX_CONCURRENT_TRANSFERS.min(tasks.len());
    thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                while !failed.load(Ordering::Acquire) {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    let Some(task) = tasks.get(idx) else {
                        break;
                    };
                    if let Err(err) = worker(task) {
                        failed.store(true, Ordering::Release);
                        let mut guard = first_err.lock();
                        if guard.is_none() {
                            *guard = Some(err);
                        }
                        break;
                    }
                }
            });
        }
    });
    if let Some(err) = first_err.into_inner() {
        return Err(err);
    }
    Ok(())
}

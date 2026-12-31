use std::collections::BTreeMap;
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use parking_lot::Mutex;
use tempfile::tempdir;

use super::ProtoReader;
use super::ReapiClient;
use super::WireValue;
use super::decode_digest;
use super::encode_bool_field;
use super::encode_bytes_field;
use super::encode_digest_field;
use super::encode_message_field;
use super::encode_string_field;
use super::encode_varint_field;
use crate::cache::ActionCache;
use crate::cache::LayeredCache;
use crate::cache::local::LocalCache;
use crate::fs_util::sha256_bytes;
use crate::model::ActionResultValue;
use crate::model::ArtifactValue;
use crate::model::Digest;
use crate::model::TreeEntry;
use crate::model::TreeManifest;

const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

#[derive(Default)]
struct MockReapiState {
    blobs: BTreeMap<String, Vec<u8>>,
    action_results: BTreeMap<String, Vec<u8>>,
    bytestream_write_chunks: usize,
    bytestream_read_chunks: usize,
    saw_dangling_action_upload: bool,
}

struct MockServer {
    addr: String,
    state: Arc<Mutex<MockReapiState>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(MockReapiState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let server_state = Arc::clone(&state);
        let server_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !server_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let conn_state = Arc::clone(&server_state);
                        thread::spawn(move || {
                            let _ = handle_h2c_connection(stream, conn_state);
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            state,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn write_frame(stream: &mut TcpStream, frame_type: u8, flags: u8, stream_id: u32, payload: &[u8]) {
    let len = payload.len();
    let header = [
        ((len >> 16) & 0xff) as u8,
        ((len >> 8) & 0xff) as u8,
        (len & 0xff) as u8,
        frame_type,
        flags,
        ((stream_id >> 24) & 0x7f) as u8,
        ((stream_id >> 16) & 0xff) as u8,
        ((stream_id >> 8) & 0xff) as u8,
        (stream_id & 0xff) as u8,
    ];
    let _ = stream.write_all(&header);
    let _ = stream.write_all(payload);
    let _ = stream.flush();
}

fn read_frame(stream: &mut TcpStream) -> Option<(u8, u8, u32, Vec<u8>)> {
    let mut header = [0u8; 9];
    stream.read_exact(&mut header).ok()?;
    let len = ((header[0] as usize) << 16) | ((header[1] as usize) << 8) | header[2] as usize;
    let frame_type = header[3];
    let flags = header[4];
    let stream_id = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & 0x7fff_ffff;
    let mut payload = vec![0u8; len];
    if len > 0 {
        stream.read_exact(&mut payload).ok()?;
    }
    Some((frame_type, flags, stream_id, payload))
}

fn decode_literal_headers(block: &[u8]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut pos = 0usize;
    while pos < block.len() {
        pos += 1;
        let name_len = block[pos] as usize;
        pos += 1;
        let name = String::from_utf8_lossy(&block[pos..pos + name_len]).to_string();
        pos += name_len;
        let val_len = block[pos] as usize;
        pos += 1;
        let val = String::from_utf8_lossy(&block[pos..pos + val_len]).to_string();
        pos += val_len;
        out.insert(name, val);
    }
    out
}

fn encode_literal_headers(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, val) in pairs {
        out.push(0x00);
        out.push(name.len() as u8);
        out.extend_from_slice(name.as_bytes());
        out.push(val.len() as u8);
        out.extend_from_slice(val.as_bytes());
    }
    out
}

fn frame_grpc(msg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + msg.len());
    out.push(0);
    out.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    out.extend_from_slice(msg);
    out
}

fn drain_grpc(buf: &[u8]) -> Vec<Vec<u8>> {
    let mut msgs = Vec::new();
    let mut pos = 0usize;
    while pos + 5 <= buf.len() {
        let len =
            u32::from_be_bytes([buf[pos + 1], buf[pos + 2], buf[pos + 3], buf[pos + 4]]) as usize;
        if pos + 5 + len > buf.len() {
            break;
        }
        msgs.push(buf[pos + 5..pos + 5 + len].to_vec());
        pos += 5 + len;
    }
    msgs
}

fn handle_h2c_connection(
    mut stream: TcpStream,
    state: Arc<Mutex<MockReapiState>>,
) -> Result<(), ()> {
    stream.set_nodelay(true).map_err(|_| ())?;
    stream.set_nonblocking(false).map_err(|_| ())?;
    let mut preface = [0u8; 24];
    stream.read_exact(&mut preface).map_err(|_| ())?;
    if preface != H2_PREFACE {
        return Err(());
    }
    write_frame(&mut stream, 4, 0, 0, &[]);
    let mut paths: BTreeMap<u32, String> = BTreeMap::new();
    let mut buffers: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    while let Some((frame_type, flags, stream_id, payload)) = read_frame(&mut stream) {
        match frame_type {
            4 if (flags & 1) == 0 => write_frame(&mut stream, 4, 1, 0, &[]),
            6 if (flags & 1) == 0 => write_frame(&mut stream, 6, 1, 0, &payload),
            1 => {
                let headers = decode_literal_headers(&payload);
                if let Some(path) = headers.get(":path") {
                    paths.insert(stream_id, path.clone());
                    buffers.insert(stream_id, Vec::new());
                }
            }
            0 => {
                let len = payload.len() as u32;
                if len > 0 {
                    write_frame(&mut stream, 8, 0, 0, &len.to_be_bytes());
                    write_frame(&mut stream, 8, 0, stream_id, &len.to_be_bytes());
                }
                if let Some(buf) = buffers.get_mut(&stream_id) {
                    buf.extend_from_slice(&payload);
                }
                if (flags & 1) != 0 {
                    let path = paths.remove(&stream_id).unwrap_or_default();
                    let raw = buffers.remove(&stream_id).unwrap_or_default();
                    dispatch_rpc(&mut stream, stream_id, &path, &drain_grpc(&raw), &state);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn dispatch_rpc(
    stream: &mut TcpStream,
    stream_id: u32,
    path: &str,
    msgs: &[Vec<u8>],
    state: &Arc<Mutex<MockReapiState>>,
) {
    let mut status = "0";
    let mut message = "";
    let mut resp_msgs: Vec<Vec<u8>> = Vec::new();
    match path {
        "/build.bazel.remote.execution.v2.Capabilities/GetCapabilities" => {
            let mut caps = Vec::new();
            encode_varint_field(&mut caps, 1, 1);
            encode_varint_field(&mut caps, 3, 2 * 1024 * 1024);
            let mut resp = Vec::new();
            encode_message_field(&mut resp, 1, &caps);
            resp_msgs.push(resp);
        }
        "/build.bazel.remote.execution.v2.ContentAddressableStorage/FindMissingBlobs" => {
            let guard = state.lock();
            let mut reader = ProtoReader::new(&msgs[0]);
            let mut resp = Vec::new();
            while let Ok(Some((field, val))) = reader.next_field() {
                if field == 2
                    && let WireValue::Bytes(raw) = val
                    && let Ok(digest) = decode_digest(raw)
                    && !guard.blobs.contains_key(&digest.sha256)
                {
                    encode_digest_field(&mut resp, 2, &digest);
                }
            }
            resp_msgs.push(resp);
        }
        "/build.bazel.remote.execution.v2.ContentAddressableStorage/BatchUpdateBlobs" => {
            let mut guard = state.lock();
            let mut reader = ProtoReader::new(&msgs[0]);
            let mut resp = Vec::new();
            while let Ok(Some((field, val))) = reader.next_field() {
                if field == 2
                    && let WireValue::Bytes(raw) = val
                {
                    let mut item = ProtoReader::new(raw);
                    let mut digest = None;
                    let mut data = Vec::new();
                    while let Ok(Some((f, v))) = item.next_field() {
                        match (f, v) {
                            (1, WireValue::Bytes(d)) => digest = decode_digest(d).ok(),
                            (2, WireValue::Bytes(b)) => data = b.to_vec(),
                            _ => {}
                        }
                    }
                    if let Some(d) = digest {
                        guard.blobs.insert(d.sha256.clone(), data);
                        let mut item_resp = Vec::new();
                        encode_digest_field(&mut item_resp, 1, &d);
                        encode_message_field(&mut resp, 1, &item_resp);
                    }
                }
            }
            resp_msgs.push(resp);
        }
        "/build.bazel.remote.execution.v2.ContentAddressableStorage/BatchReadBlobs" => {
            let guard = state.lock();
            let mut reader = ProtoReader::new(&msgs[0]);
            let mut resp = Vec::new();
            while let Ok(Some((field, val))) = reader.next_field() {
                if field == 2
                    && let WireValue::Bytes(raw) = val
                    && let Ok(d) = decode_digest(raw)
                {
                    let mut item_resp = Vec::new();
                    encode_digest_field(&mut item_resp, 1, &d);
                    if let Some(data) = guard.blobs.get(&d.sha256) {
                        encode_bytes_field(&mut item_resp, 2, data);
                    } else {
                        let mut st = Vec::new();
                        encode_varint_field(&mut st, 1, 5);
                        encode_message_field(&mut item_resp, 3, &st);
                    }
                    encode_message_field(&mut resp, 1, &item_resp);
                }
            }
            resp_msgs.push(resp);
        }
        "/google.bytestream.ByteStream/Write" => {
            let mut guard = state.lock();
            let mut data = Vec::new();
            let mut target_hash = String::new();
            for msg in msgs {
                guard.bytestream_write_chunks += 1;
                let mut reader = ProtoReader::new(msg);
                while let Ok(Some((field, val))) = reader.next_field() {
                    match (field, val) {
                        (1, WireValue::Bytes(raw)) => {
                            let resource = String::from_utf8_lossy(raw);
                            let parts: Vec<&str> = resource.split('/').collect();
                            if parts.len() >= 2 {
                                target_hash = parts[parts.len() - 2].to_string();
                            }
                        }
                        (10, WireValue::Bytes(chunk)) => data.extend_from_slice(chunk),
                        _ => {}
                    }
                }
            }
            let committed = data.len() as u64;
            guard.blobs.insert(target_hash, data);
            let mut resp = Vec::new();
            encode_varint_field(&mut resp, 1, committed);
            resp_msgs.push(resp);
        }
        "/google.bytestream.ByteStream/Read" => {
            let mut guard = state.lock();
            let mut reader = ProtoReader::new(&msgs[0]);
            let mut hash = String::new();
            while let Ok(Some((field, val))) = reader.next_field() {
                if field == 1
                    && let WireValue::Bytes(raw) = val
                {
                    let resource = String::from_utf8_lossy(raw);
                    let parts: Vec<&str> = resource.split('/').collect();
                    if parts.len() >= 2 {
                        hash = parts[parts.len() - 2].to_string();
                    }
                }
            }
            if let Some(bytes) = guard.blobs.get(&hash).cloned() {
                for chunk in bytes.chunks(256 * 1024) {
                    guard.bytestream_read_chunks += 1;
                    let mut resp = Vec::new();
                    encode_bytes_field(&mut resp, 10, chunk);
                    encode_bool_field(&mut resp, 99, false);
                    resp_msgs.push(resp);
                }
            } else {
                status = "5";
                message = "missing blob";
            }
        }
        "/build.bazel.remote.execution.v2.ActionCache/UpdateActionResult" => {
            let mut guard = state.lock();
            let mut reader = ProtoReader::new(&msgs[0]);
            let mut action_digest = None;
            let mut result_bytes = Vec::new();
            while let Ok(Some((field, val))) = reader.next_field() {
                match (field, val) {
                    (2, WireValue::Bytes(raw)) => action_digest = decode_digest(raw).ok(),
                    (3, WireValue::Bytes(raw)) => result_bytes = raw.to_vec(),
                    _ => {}
                }
            }
            let mut check = ProtoReader::new(&result_bytes);
            while let Ok(Some((field, val))) = check.next_field() {
                if let WireValue::Bytes(raw) = val {
                    if field == 2 {
                        let mut file_r = ProtoReader::new(raw);
                        while let Ok(Some((ff, fv))) = file_r.next_field() {
                            if ff == 2
                                && let WireValue::Bytes(d) = fv
                                && let Ok(dig) = decode_digest(d)
                                && !guard.blobs.contains_key(&dig.sha256)
                            {
                                guard.saw_dangling_action_upload = true;
                            }
                        }
                    } else if field == 4 {
                        let mut dir_r = ProtoReader::new(raw);
                        while let Ok(Some((df, dv))) = dir_r.next_field() {
                            if df == 3
                                && let WireValue::Bytes(d) = dv
                                && let Ok(dig) = decode_digest(d)
                                && !guard.blobs.contains_key(&dig.sha256)
                            {
                                guard.saw_dangling_action_upload = true;
                            }
                        }
                    }
                }
            }
            if let Some(d) = action_digest {
                guard.action_results.insert(d.sha256, result_bytes);
            }
            resp_msgs.push(Vec::new());
        }
        "/build.bazel.remote.execution.v2.ActionCache/GetActionResult" => {
            let guard = state.lock();
            let mut reader = ProtoReader::new(&msgs[0]);
            let mut key = String::new();
            while let Ok(Some((field, val))) = reader.next_field() {
                if field == 2
                    && let WireValue::Bytes(raw) = val
                    && let Ok(d) = decode_digest(raw)
                {
                    key = d.sha256;
                }
            }
            if let Some(bytes) = guard.action_results.get(&key) {
                resp_msgs.push(bytes.clone());
            } else {
                status = "5";
                message = "not found";
            }
        }
        _ => {
            status = "12";
            message = "unimplemented";
        }
    }
    let resp_headers =
        encode_literal_headers(&[(":status", "200"), ("content-type", "application/grpc")]);
    write_frame(stream, 1, 4, stream_id, &resp_headers);
    for msg in resp_msgs {
        let framed = frame_grpc(&msg);
        for chunk in framed.chunks(16_384) {
            write_frame(stream, 0, 0, stream_id, chunk);
        }
    }
    let trailers = encode_literal_headers(&[("grpc-status", status), ("grpc-message", message)]);
    write_frame(stream, 1, 5, stream_id, &trailers);
    let mut dummy = Vec::new();
    encode_string_field(&mut dummy, 1, "");
}

#[test]
fn reapi_get_capabilities_returns_sha256_and_batch_limit() {
    // Arrange: start an in-process h2c mock server and connect ReapiClient.
    let server = MockServer::start();
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();

    // Act: query server capabilities.
    let caps = client.get_capabilities().unwrap();

    // Assert: client parses SHA-256 support and max batch size.
    assert!(caps.supports_sha256);
    assert_eq!(caps.max_batch_total_size_bytes, 2 * 1024 * 1024);
}

#[test]
fn reapi_get_action_result_missing_returns_none() {
    // Arrange: start mock server with an empty action cache.
    let server = MockServer::start();
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();
    let digest = Digest {
        sha256: sha256_bytes(b"missing"),
        size_bytes: 0,
    };

    // Act: fetch a nonexistent action result.
    let result = client.get_action_result(&digest).unwrap();

    // Assert: gRPC NOT_FOUND (5) maps cleanly to Ok(None).
    assert!(result.is_none());
}

#[test]
fn reapi_upload_and_fetch_action_result_preserves_files_and_tree_digest() {
    // Arrange: populate local cache with a regular file and directory tree containing nested file + symlink.
    let server = MockServer::start();
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let file_digest = local.put_bytes(b"out-file").unwrap();
    let nested_digest = local.put_bytes(b"nested-exec").unwrap();
    let manifest = TreeManifest::from_entries(vec![
        TreeEntry {
            rel_path: "sub/tool".to_string(),
            digest: nested_digest,
            executable: true,
            symlink_target: None,
        },
        TreeEntry {
            rel_path: "sub/link".to_string(),
            digest: Digest {
                sha256: sha256_bytes(b"tool"),
                size_bytes: 4,
            },
            executable: false,
            symlink_target: Some("tool".to_string()),
        },
    ])
    .unwrap();
    let mut outputs = BTreeMap::new();
    outputs.insert(
        "out.txt".to_string(),
        ArtifactValue::File {
            digest: file_digest,
            executable: false,
        },
    );
    outputs.insert("pkg".to_string(), ArtifactValue::Directory { manifest });
    let action_digest = Digest {
        sha256: sha256_bytes(b"action-1"),
        size_bytes: 0,
    };
    let value = ActionResultValue {
        action_digest: action_digest.sha256.clone(),
        outputs,
    };

    // Act: upload action result (must upload blobs + Tree first), then fetch it back.
    client
        .upload_action_result(&action_digest, &value, &local)
        .unwrap();
    let fetched = client.get_action_result(&action_digest).unwrap();

    // Assert: zero dangling uploads and exact round-trip of file + nested directory manifest.
    assert!(!server.state.lock().saw_dangling_action_upload);
    assert_eq!(fetched, Some(value));
}

#[test]
fn reapi_bytestream_large_blob_round_trips_in_chunks() {
    // Arrange: write a 2.3 MiB file (> 2 MiB ByteStream threshold).
    let server = MockServer::start();
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();
    let dir = tempdir().unwrap();
    let payload: Vec<u8> = (0..2_300_000usize).map(|i| (i % 251) as u8).collect();
    let file_path = dir.path().join("large.bin");
    std::fs::write(&file_path, &payload).unwrap();
    let digest = Digest {
        sha256: sha256_bytes(&payload),
        size_bytes: payload.len() as u64,
    };

    // Act: stream upload via ByteStream/Write and stream download via ByteStream/Read.
    client.put_blob_from_file(&digest, &file_path).unwrap();
    let fetched = client.get_blob(&digest).unwrap();

    // Assert: payload matches byte-for-byte across multiple 256 KiB chunks.
    assert_eq!(fetched.as_deref(), Some(payload.as_slice()));
    let state = server.state.lock();
    assert!(state.bytestream_write_chunks >= 9);
    assert!(state.bytestream_read_chunks >= 9);
}

#[test]
fn layered_cache_action_cache_fetches_remote_and_writes_through() {
    // Arrange: seed remote cache via writer client, then open an empty reader LayeredCache.
    let server = MockServer::start();
    let writer_dir = tempdir().unwrap();
    let writer_local = LocalCache::open(writer_dir.path()).unwrap();
    let writer_cache = LayeredCache::with_remote(
        writer_local,
        ReapiClient::connect(&server.addr, "", false).unwrap(),
        true,
    );
    let blob = writer_cache.local().put_bytes(b"shared-remote").unwrap();
    let mut outputs = BTreeMap::new();
    outputs.insert(
        "artifact.txt".to_string(),
        ArtifactValue::File {
            digest: blob.clone(),
            executable: false,
        },
    );
    let action_digest = Digest {
        sha256: sha256_bytes(b"shared-action"),
        size_bytes: 0,
    };
    let result = ActionResultValue {
        action_digest: action_digest.sha256.clone(),
        outputs,
    };
    writer_cache
        .put_action_result(&action_digest, &result)
        .unwrap();
    let reader_dir = tempdir().unwrap();
    let reader_local = LocalCache::open(reader_dir.path())
        .unwrap()
        .with_download_cache_dir(None);
    let reader_cache = LayeredCache::with_remote(
        reader_local,
        ReapiClient::connect(&server.addr, "", false).unwrap(),
        false,
    );

    // Act: fetch action result and resolve download through the empty reader cache.
    let hit = reader_cache.get_action_result(&action_digest).unwrap();
    let dl = reader_cache
        .resolve_download(&blob.sha256, Some(blob.size_bytes))
        .unwrap();

    // Assert: remote hit materializes blob into local CAS and resolves download cleanly.
    assert_eq!(hit, Some(result));
    assert!(reader_cache.local().contains_blob(&blob).unwrap());
    assert_eq!(dl, Some(blob));
}

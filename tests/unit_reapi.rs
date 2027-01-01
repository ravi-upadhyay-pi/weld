use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::net::TcpStream;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use clap::Parser;
use flate2::Compression;
use flate2::write::GzEncoder;
use parking_lot::Mutex;
use tar::Builder as TarBuilder;
use tar::Header as TarHeader;
use tempfile::tempdir;
use url::Url;

use super::PATH_GET_CAPABILITIES;
use super::ReapiClient;
use super::normalize_endpoint;
use crate::cache::ActionCache;
use crate::cache::CacheHitSource;
use crate::cache::LayeredCache;
use crate::cache::h2c::H2cPool;
use crate::cache::h2c::percent_decode;
use crate::cache::hpack::HpackDecoder;
use crate::cache::hpack::decode_hpack_int;
use crate::cache::hpack::decode_huffman;
use crate::cache::local::LocalCache;
use crate::cache::proto::ProtoReader;
use crate::cache::proto::WireValue;
use crate::cache::proto::encode_bool_field;
use crate::cache::proto::encode_bytes_field;
use crate::cache::proto::encode_message_field;
use crate::cache::proto::encode_string_field;
use crate::cache::proto::encode_varint_field;
use crate::cache::reapi_codec::decode_action_result;
use crate::cache::reapi_codec::decode_batch_read_response;
use crate::cache::reapi_codec::decode_digest;
use crate::cache::reapi_codec::decode_reapi_tree;
use crate::cache::reapi_codec::decode_server_capabilities;
use crate::cache::reapi_codec::encode_action_result;
use crate::cache::reapi_codec::encode_digest_field;
use crate::cli::CliArgs;
use crate::config::Arch;
use crate::config::ConfigId;
use crate::config::Os;
use crate::config::PlatformSpec;
use crate::engine::execute;
use crate::exec::ActionContext;
use crate::exec::ActionExecutor;
use crate::exec::LocalExecutor;
use crate::exec::staging::materialize_outputs;
use crate::fs_util::sha256_bytes;
use crate::model::ActionKind;
use crate::model::ActionResultValue;
use crate::model::ActionSpec;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::CanonicalLabel;
use crate::model::CommandOutput;
use crate::model::ConfiguredLabel;
use crate::model::DeclaredOutput;
use crate::model::Digest;
use crate::model::RepoId;
use crate::model::SandboxMode;
use crate::model::Stats;
use crate::model::TreeEntry;
use crate::model::TreeManifest;

const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const FRAME_DATA: u8 = 0;
const FRAME_HEADERS: u8 = 1;
const FRAME_RST_STREAM: u8 = 3;
const FRAME_SETTINGS: u8 = 4;
const FRAME_PING: u8 = 6;
const FRAME_WINDOW_UPDATE: u8 = 8;
const FLAG_END_STREAM: u8 = 1;
const FLAG_ACK: u8 = 1;
const FLAG_END_HEADERS: u8 = 4;
const SETTINGS_INITIAL_WINDOW_SIZE: u16 = 4;
const SERVER_INITIAL_WINDOW: u32 = 32_768;

#[derive(Default)]
struct MockReapiState {
    blobs: BTreeMap<String, Vec<u8>>,
    action_results: BTreeMap<String, Vec<u8>>,
    bytestream_write_chunks: usize,
    bytestream_read_chunks: usize,
    batch_read_calls: usize,
    fetched_blobs: Vec<String>,
    batch_update_calls: usize,
    find_missing_calls: usize,
    get_capabilities_calls: usize,
    unavailable_remaining: usize,
    capabilities_delay_ms: u64,
    active_connections: usize,
    max_active_connections: usize,
    saw_dangling_action_upload: bool,
    saw_rst_stream: bool,
    saw_output_dir_field_3: bool,
    max_batch_cap: u64,
    drop_next_reused_stream: bool,
    early_upload_error: bool,
    omit_grpc_status: bool,
    truncate_response: bool,
    batch_read_error_code: Option<i32>,
    corrupt_batch_read_len: bool,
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
        let state = Arc::new(Mutex::new(MockReapiState {
            max_batch_cap: 2 * 1024 * 1024,
            ..MockReapiState::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let server_state = Arc::clone(&state);
        let server_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !server_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let conn_state = Arc::clone(&server_state);
                        thread::spawn(move || {
                            {
                                let mut guard = conn_state.lock();
                                guard.active_connections += 1;
                                guard.max_active_connections =
                                    guard.max_active_connections.max(guard.active_connections);
                            }
                            let _ = handle_h2c_connection(stream, Arc::clone(&conn_state));
                            conn_state.lock().active_connections -= 1;
                        });
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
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

struct ServerConn {
    stream: TcpStream,
    conn_send_window: i64,
    peer_initial_window: i64,
    stream_send_windows: BTreeMap<u32, i64>,
    paths: BTreeMap<u32, String>,
    buffers: BTreeMap<u32, Vec<u8>>,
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

fn apply_server_settings(conn: &mut ServerConn, payload: &[u8]) {
    let mut cursor = 0usize;
    while cursor + 6 <= payload.len() {
        let id = u16::from_be_bytes([payload[cursor], payload[cursor + 1]]);
        let val = u32::from_be_bytes([
            payload[cursor + 2],
            payload[cursor + 3],
            payload[cursor + 4],
            payload[cursor + 5],
        ]);
        cursor += 6;
        if id == SETTINGS_INITIAL_WINDOW_SIZE {
            conn.peer_initial_window = val as i64;
        }
    }
    write_frame(&mut conn.stream, FRAME_SETTINGS, FLAG_ACK, 0, &[]);
}

fn apply_server_window_update(conn: &mut ServerConn, stream_id: u32, payload: &[u8]) {
    if payload.len() != 4 {
        return;
    }
    let inc =
        (u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) & 0x7fff_ffff) as i64;
    if stream_id == 0 {
        conn.conn_send_window += inc;
    } else if let Some(win) = conn.stream_send_windows.get_mut(&stream_id) {
        *win += inc;
    }
}

fn send_flow_controlled_data(
    conn: &mut ServerConn,
    stream_id: u32,
    data: &[u8],
    state: &Arc<Mutex<MockReapiState>>,
) -> Result<(), ()> {
    let mut offset = 0usize;
    while offset < data.len() {
        while conn.conn_send_window <= 0
            || conn
                .stream_send_windows
                .get(&stream_id)
                .copied()
                .unwrap_or(0)
                <= 0
        {
            let Some((ft, flags, sid, payload)) = read_frame(&mut conn.stream) else {
                return Err(());
            };
            match ft {
                FRAME_WINDOW_UPDATE => apply_server_window_update(conn, sid, &payload),
                FRAME_SETTINGS if (flags & FLAG_ACK) == 0 => apply_server_settings(conn, &payload),
                FRAME_PING if (flags & FLAG_ACK) == 0 => {
                    write_frame(&mut conn.stream, FRAME_PING, FLAG_ACK, 0, &payload);
                }
                FRAME_RST_STREAM => {
                    state.lock().saw_rst_stream = true;
                    return Err(());
                }
                _ => {}
            }
        }
        let stream_win = conn
            .stream_send_windows
            .get(&stream_id)
            .copied()
            .unwrap_or(0);
        let budget = 16_384usize
            .min(conn.conn_send_window as usize)
            .min(stream_win as usize);
        let end = (offset + budget).min(data.len());
        write_frame(
            &mut conn.stream,
            FRAME_DATA,
            0,
            stream_id,
            &data[offset..end],
        );
        let sent = (end - offset) as i64;
        conn.conn_send_window -= sent;
        if let Some(win) = conn.stream_send_windows.get_mut(&stream_id) {
            *win -= sent;
        }
        offset = end;
    }
    Ok(())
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
    let mut settings = [0u8; 6];
    settings[..2].copy_from_slice(&SETTINGS_INITIAL_WINDOW_SIZE.to_be_bytes());
    settings[2..6].copy_from_slice(&SERVER_INITIAL_WINDOW.to_be_bytes());
    write_frame(&mut stream, FRAME_SETTINGS, 0, 0, &settings);
    let mut conn = ServerConn {
        stream,
        conn_send_window: 65_535,
        peer_initial_window: 65_535,
        stream_send_windows: BTreeMap::new(),
        paths: BTreeMap::new(),
        buffers: BTreeMap::new(),
    };
    while let Some((frame_type, flags, stream_id, payload)) = read_frame(&mut conn.stream) {
        match frame_type {
            FRAME_SETTINGS if (flags & FLAG_ACK) == 0 => apply_server_settings(&mut conn, &payload),
            FRAME_PING if (flags & FLAG_ACK) == 0 => {
                write_frame(&mut conn.stream, FRAME_PING, FLAG_ACK, 0, &payload);
            }
            FRAME_WINDOW_UPDATE => apply_server_window_update(&mut conn, stream_id, &payload),
            FRAME_RST_STREAM => state.lock().saw_rst_stream = true,
            FRAME_HEADERS => {
                let headers = decode_literal_headers(&payload);
                if let Some(path) = headers.get(":path") {
                    if stream_id > 1 {
                        let mut guard = state.lock();
                        if guard.drop_next_reused_stream {
                            guard.drop_next_reused_stream = false;
                            return Err(());
                        }
                    }
                    conn.paths.insert(stream_id, path.clone());
                    conn.buffers.insert(stream_id, Vec::new());
                    conn.stream_send_windows
                        .insert(stream_id, conn.peer_initial_window);
                    if path == "/google.bytestream.ByteStream/Write"
                        && state.lock().early_upload_error
                    {
                        let trailers = encode_literal_headers(&[
                            (":status", "200"),
                            ("grpc-status", "3"),
                            ("grpc-message", "invalid%20upload"),
                        ]);
                        write_frame(
                            &mut conn.stream,
                            FRAME_HEADERS,
                            FLAG_END_HEADERS | FLAG_END_STREAM,
                            stream_id,
                            &trailers,
                        );
                        conn.paths.remove(&stream_id);
                        conn.buffers.remove(&stream_id);
                    }
                }
            }
            FRAME_DATA => {
                let len = payload.len() as u32;
                if len > 0 {
                    write_frame(
                        &mut conn.stream,
                        FRAME_WINDOW_UPDATE,
                        0,
                        0,
                        &len.to_be_bytes(),
                    );
                    write_frame(
                        &mut conn.stream,
                        FRAME_WINDOW_UPDATE,
                        0,
                        stream_id,
                        &len.to_be_bytes(),
                    );
                }
                if let Some(buf) = conn.buffers.get_mut(&stream_id) {
                    buf.extend_from_slice(&payload);
                }
                if (flags & FLAG_END_STREAM) != 0 {
                    let path = conn.paths.remove(&stream_id).unwrap_or_default();
                    let raw = conn.buffers.remove(&stream_id).unwrap_or_default();
                    if !path.is_empty() {
                        dispatch_rpc(&mut conn, stream_id, &path, &drain_grpc(&raw), &state)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn dispatch_rpc(
    conn: &mut ServerConn,
    stream_id: u32,
    path: &str,
    msgs: &[Vec<u8>],
    state: &Arc<Mutex<MockReapiState>>,
) -> Result<(), ()> {
    let mut status = "0";
    let mut message = "";
    let mut resp_msgs: Vec<Vec<u8>> = Vec::new();
    match path {
        "/build.bazel.remote.execution.v2.Capabilities/GetCapabilities" => {
            let (max_batch, delay_ms, return_unavailable) = {
                let mut guard = state.lock();
                guard.get_capabilities_calls += 1;
                if guard.unavailable_remaining > 0 {
                    guard.unavailable_remaining -= 1;
                    (guard.max_batch_cap, guard.capabilities_delay_ms, true)
                } else {
                    (guard.max_batch_cap, guard.capabilities_delay_ms, false)
                }
            };
            if delay_ms > 0 {
                thread::sleep(Duration::from_millis(delay_ms));
            }
            if return_unavailable {
                status = "14";
                message = "temporarily unavailable";
            } else {
                let mut caps = Vec::new();
                encode_varint_field(&mut caps, 1, 1);
                encode_varint_field(&mut caps, 4, max_batch);
                let mut resp = Vec::new();
                encode_message_field(&mut resp, 1, &caps);
                resp_msgs.push(resp);
            }
        }
        "/build.bazel.remote.execution.v2.ContentAddressableStorage/FindMissingBlobs" => {
            let mut guard = state.lock();
            guard.find_missing_calls += 1;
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
            guard.batch_update_calls += 1;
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
            let mut guard = state.lock();
            guard.batch_read_calls += 1;
            let err_code = guard.batch_read_error_code;
            let corrupt_len = guard.corrupt_batch_read_len;
            let mut reader = ProtoReader::new(&msgs[0]);
            let mut resp = Vec::new();
            while let Ok(Some((field, val))) = reader.next_field() {
                if field == 2
                    && let WireValue::Bytes(raw) = val
                    && let Ok(d) = decode_digest(raw)
                {
                    let mut item_resp = Vec::new();
                    guard.fetched_blobs.push(d.sha256.clone());
                    encode_digest_field(&mut item_resp, 1, &d);
                    if let Some(code) = err_code {
                        let mut st = Vec::new();
                        encode_varint_field(&mut st, 1, code as u64);
                        encode_message_field(&mut item_resp, 3, &st);
                    } else if let Some(data) = guard.blobs.get(&d.sha256) {
                        let out = if corrupt_len {
                            &data[..data.len().saturating_sub(1)]
                        } else {
                            data.as_slice()
                        };
                        encode_bytes_field(&mut item_resp, 2, out);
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
            guard.fetched_blobs.push(hash.clone());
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
                    } else if field == 3 {
                        guard.saw_output_dir_field_3 = true;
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
    write_frame(
        &mut conn.stream,
        FRAME_HEADERS,
        FLAG_END_HEADERS,
        stream_id,
        &resp_headers,
    );
    let (omit_status, truncate) = {
        let guard = state.lock();
        (guard.omit_grpc_status, guard.truncate_response)
    };
    for msg in resp_msgs {
        let mut framed = frame_grpc(&msg);
        if truncate {
            framed.truncate(framed.len().saturating_sub(1));
        }
        send_flow_controlled_data(conn, stream_id, &framed, state)?;
    }
    if omit_status {
        write_frame(
            &mut conn.stream,
            FRAME_DATA,
            FLAG_END_STREAM,
            stream_id,
            &[],
        );
        return Ok(());
    }
    let trailers = encode_literal_headers(&[("grpc-status", status), ("grpc-message", message)]);
    write_frame(
        &mut conn.stream,
        FRAME_HEADERS,
        FLAG_END_HEADERS | FLAG_END_STREAM,
        stream_id,
        &trailers,
    );
    Ok(())
}

#[test]
fn reapi_get_capabilities_parses_field_four_and_applies_batch_limit() {
    // Arrange: configure mock server with a small 1024-byte batch limit on field 4.
    let server = MockServer::start();
    server.state.lock().max_batch_cap = 1024;
    let payload_a = vec![b'a'; 600];
    let payload_b = vec![b'b'; 600];
    let digest_a = Digest {
        sha256: sha256_bytes(&payload_a),
        size_bytes: payload_a.len() as u64,
    };
    let digest_b = Digest {
        sha256: sha256_bytes(&payload_b),
        size_bytes: payload_b.len() as u64,
    };
    {
        let mut guard = server.state.lock();
        guard.blobs.insert(digest_a.sha256.clone(), payload_a);
        guard.blobs.insert(digest_b.sha256.clone(), payload_b);
    }
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();

    // Act: fetch capabilities and batch-read two 600-byte blobs.
    let caps = client.get_capabilities().unwrap();
    let blobs = client.batch_get_blobs(&[digest_a, digest_b]).unwrap();

    // Assert: field 4 limit is applied so two 600B+128B entries split across two BatchReadBlobs RPCs.
    assert!(caps.supports_sha256);
    assert_eq!(caps.max_batch_total_size_bytes, 1024);
    assert_eq!(blobs.len(), 2);
    assert_eq!(server.state.lock().batch_read_calls, 2);
}

#[test]
fn reapi_decode_capabilities_ignores_field_three_priority_caps() {
    // Arrange: encode CacheCapabilities with field 3 set (not field 4).
    let mut caps = Vec::new();
    encode_varint_field(&mut caps, 1, 1);
    encode_varint_field(&mut caps, 3, 512);
    let mut resp = Vec::new();
    encode_message_field(&mut resp, 1, &caps);

    // Act: decode server capabilities.
    let decoded = decode_server_capabilities(&resp).unwrap();

    // Assert: field 3 is ignored and default 2 MiB batch limit remains active.
    assert!(decoded.supports_sha256);
    assert_eq!(decoded.max_batch_total_size_bytes, 2 * 1024 * 1024);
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
fn reapi_upload_and_fetch_action_result_uses_field_three_for_output_directories() {
    // Arrange: populate local cache with a file and nested directory tree containing a symlink.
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
        duration_ms: 0,
    };

    // Act: upload and fetch the action result, and encode/decode directly.
    client
        .upload_action_result(&action_digest, &value, &local)
        .unwrap();
    let fetched = client.get_action_result(&action_digest).unwrap();
    let raw_encoded = encode_action_result(
        &value,
        &BTreeMap::from([("pkg".to_string(), action_digest.clone())]),
    )
    .unwrap();
    let decoded = decode_action_result(&raw_encoded).unwrap();

    // Assert: output_directories uses wire field 3 with zero dangling uploads.
    let guard = server.state.lock();
    assert!(guard.saw_output_dir_field_3);
    assert!(!guard.saw_dangling_action_upload);
    assert_eq!(fetched, Some(value));
    assert_eq!(decoded.directories.len(), 1);
}

#[test]
fn reapi_bytestream_large_blob_round_trips_under_flow_control_without_rst() {
    // Arrange: write a 4.5 MiB file (> 4 MiB initial receive window) to exercise WINDOW_UPDATE.
    let server = MockServer::start();
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();
    let dir = tempdir().unwrap();
    let payload: Vec<u8> = (0..4_700_000usize).map(|i| (i % 251) as u8).collect();
    let file_path = dir.path().join("large.bin");
    fs::write(&file_path, &payload).unwrap();
    let digest = Digest {
        sha256: sha256_bytes(&payload),
        size_bytes: payload.len() as u64,
    };

    // Act: stream upload via ByteStream/Write and download via ByteStream/Read.
    client.put_blob_from_file(&digest, &file_path).unwrap();
    let fetched = client.get_blob(&digest).unwrap();

    // Assert: full payload matches with zero RST_STREAM frames across flow-control windows.
    assert_eq!(fetched.as_deref(), Some(payload.as_slice()));
    let state = server.state.lock();
    assert!(!state.saw_rst_stream);
    assert!(state.bytestream_write_chunks >= 18);
    assert!(state.bytestream_read_chunks >= 18);
}

#[test]
fn reapi_bytestream_write_early_trailers_only_error_returns_grpc_error() {
    // Arrange: configure mock server to answer ByteStream/Write immediately with trailers-only error.
    let server = MockServer::start();
    server.state.lock().early_upload_error = true;
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();
    let payload = vec![b'z'; 2_200_000];
    let digest = Digest {
        sha256: sha256_bytes(&payload),
        size_bytes: payload.len() as u64,
    };

    // Act: attempt streaming upload while server rejects before reading DATA.
    let err = client.put_blob(&digest, &payload).unwrap_err();

    // Assert: client exits promptly with decoded gRPC status and message.
    let msg = format!("{err:#}");
    assert!(msg.contains("grpc-status 3"));
    assert!(msg.contains("invalid upload"));
}

#[test]
fn reapi_pool_retry_resets_file_cursor_and_succeeds() {
    // Arrange: warm pooled connection, arm drop on next reused stream, and write a >2 MiB file.
    let server = MockServer::start();
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();
    let _ = client.get_capabilities().unwrap();
    server.state.lock().drop_next_reused_stream = true;
    let dir = tempdir().unwrap();
    let payload: Vec<u8> = (0..2_200_000usize).map(|i| (i % 199) as u8).collect();
    let file_path = dir.path().join("retry.bin");
    fs::write(&file_path, &payload).unwrap();
    let digest = Digest {
        sha256: sha256_bytes(&payload),
        size_bytes: payload.len() as u64,
    };

    // Act: stream upload (triggers retry on fresh connection) and read back.
    client.put_blob_from_file(&digest, &file_path).unwrap();
    let fetched = client.get_blob(&digest).unwrap();

    // Assert: retry rewound file cursor to offset 0 and uploaded complete intact bytes.
    assert_eq!(fetched.as_deref(), Some(payload.as_slice()));
}

#[test]
fn reapi_response_missing_grpc_status_or_truncated_frame_returns_error() {
    // Arrange: configure mock server with missing grpc-status trailer.
    let server = MockServer::start();
    server.state.lock().omit_grpc_status = true;
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();

    // Act: execute unary RPC missing grpc-status.
    let missing_err = client.get_capabilities().unwrap_err();
    server.state.lock().omit_grpc_status = false;
    server.state.lock().truncate_response = true;
    let trunc_err = client.get_capabilities().unwrap_err();

    // Assert: both malformed stream endings are rejected explicitly.
    assert!(format!("{missing_err:#}").contains("grpc-status"));
    assert!(format!("{trunc_err:#}").contains("truncated"));
}

#[test]
fn reapi_batch_read_propagates_item_error_and_rejects_wrong_length() {
    // Arrange: seed blob and configure item-level INTERNAL error and then truncated data.
    let server = MockServer::start();
    let payload = b"hello-batch".to_vec();
    let digest = Digest {
        sha256: sha256_bytes(&payload),
        size_bytes: payload.len() as u64,
    };
    server
        .state
        .lock()
        .blobs
        .insert(digest.sha256.clone(), payload);
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();

    // Act: fetch with item error 13, then with wrong payload length.
    server.state.lock().batch_read_error_code = Some(13);
    let item_err = client.get_blob(&digest).unwrap_err();
    server.state.lock().batch_read_error_code = None;
    server.state.lock().corrupt_batch_read_len = true;
    let len_err = client.get_blob(&digest).unwrap_err();

    // Assert: non-NOT_FOUND item errors and digest/length mismatches fail explicitly.
    assert!(format!("{item_err:#}").contains("grpc-status 13"));
    assert!(format!("{len_err:#}").contains("integrity mismatch"));
}

#[test]
fn reapi_extract_archive_fetches_missing_archive_from_remote_cas() {
    // Arrange: upload a .tar.gz archive only to the remote mock server, leaving reader local CAS empty.
    let server = MockServer::start();
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = TarBuilder::new(&mut encoder);
        let data = b"remote-archive-content";
        let mut header = TarHeader::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "pkg/hello.txt", &data[..])
            .unwrap();
        builder.finish().unwrap();
    }
    let tgz_bytes = encoder.finish().unwrap();
    let archive_digest = Digest {
        sha256: sha256_bytes(&tgz_bytes),
        size_bytes: tgz_bytes.len() as u64,
    };
    server
        .state
        .lock()
        .blobs
        .insert(archive_digest.sha256.clone(), tgz_bytes);
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let cache = LayeredCache::with_remote(
        local,
        ReapiClient::connect(&server.addr, "", false).unwrap(),
        false,
    );
    let archive_id = ArtifactId::Source {
        repo: RepoId::root(),
        path: "remote.tar.gz".to_string(),
        package: String::new(),
    };
    let action = ActionSpec {
        idx: 0,
        category: "extract".to_string(),
        identifier: "remote-tgz".to_string(),
        outputs: vec![DeclaredOutput {
            short_path: "out".to_string(),
            is_dir: true,
        }],
        kind: ActionKind::ExtractArchive {
            archive: archive_id.clone(),
            strip_prefix: "pkg".to_string(),
            format: None,
            output_idx: 0,
        },
    };
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(RepoId::root(), "pkg", "extract").unwrap(),
        config: ConfigId("cfg-1".to_string()),
    };
    let platform = PlatformSpec {
        os: Os::Linux,
        arch: Arch::X86_64,
        constraints: BTreeSet::new(),
    };
    let inputs = BTreeMap::from([(
        archive_id,
        ArtifactValue::File {
            digest: archive_digest,
            executable: false,
        },
    )]);

    // Act: execute ExtractArchive on a cache whose local CAS does not yet contain the archive.
    let result = LocalExecutor
        .execute(&ActionContext {
            owner: &owner,
            action: &action,
            inputs: &inputs,
            exec_root: &dir.path().join("exec"),
            tmp_dir: &dir.path().join("tmp"),
            cache: &cache,
            platform: &platform,
            offline: false,
            sandbox_mode: SandboxMode::Auto,
            workspace_roots: &[],
        })
        .unwrap();

    // Assert: archive was fetched from remote CAS and extracted cleanly.
    let ArtifactValue::Directory { manifest } = result.outputs.get("out").unwrap() else {
        panic!("expected directory output");
    };
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(manifest.entries[0].rel_path, "hello.txt");
}

#[test]
fn hpack_decodes_rfc7541_huffman_static_index_and_rejects_overflow() {
    // Arrange: RFC 7541 C.4.1 Huffman bytes for "www.example.com" plus static indices 16 and 61.
    let huff_bytes = [
        0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90, 0xf4, 0xff,
    ];
    let block = [0x90, 0xbd];
    let overflow_int = [0xff; 16];
    let mut decoder = HpackDecoder::default();
    let mut pos = 0usize;

    // Act: decode Huffman vector, indexed headers, and overflowing integer.
    let decoded_huff = decode_huffman(&huff_bytes).unwrap();
    let headers = decoder.decode_headers(&block).unwrap();
    let overflow_err = decode_hpack_int(&overflow_int, &mut pos, 7);

    // Assert: RFC 7541 values match verbatim and integer overflow errors cleanly.
    assert_eq!(decoded_huff, b"www.example.com");
    assert_eq!(
        headers,
        vec![
            ("accept-encoding".to_string(), "gzip, deflate".to_string()),
            ("www-authenticate".to_string(), String::new()),
        ]
    );
    assert!(overflow_err.is_err());
}

#[test]
fn reapi_decode_tree_rejects_depth_limit_and_invalid_node_names() {
    // Arrange: build a Tree containing a file node named "../bad" and a 130-level deep tree.
    let digest = Digest {
        sha256: sha256_bytes(b"x"),
        size_bytes: 1,
    };
    let mut bad_file = Vec::new();
    encode_string_field(&mut bad_file, 1, "a/b");
    encode_digest_field(&mut bad_file, 2, &digest);
    encode_bool_field(&mut bad_file, 4, false);
    let mut bad_root = Vec::new();
    encode_message_field(&mut bad_root, 1, &bad_file);
    let mut bad_tree = Vec::new();
    encode_message_field(&mut bad_tree, 1, &bad_root);
    let mut deep_tree = Vec::new();
    let mut child_bytes = Vec::new();
    for depth in 0..130 {
        let mut dir_bytes = Vec::new();
        if depth > 0 {
            let child_digest = Digest {
                sha256: sha256_bytes(&child_bytes),
                size_bytes: child_bytes.len() as u64,
            };
            encode_message_field(&mut deep_tree, 2, &child_bytes);
            let mut dir_node = Vec::new();
            encode_string_field(&mut dir_node, 1, "d");
            encode_digest_field(&mut dir_node, 2, &child_digest);
            encode_message_field(&mut dir_bytes, 2, &dir_node);
        }
        child_bytes = dir_bytes;
    }
    encode_message_field(&mut deep_tree, 1, &child_bytes);

    // Act: attempt to decode both invalid trees.
    let slash_err = decode_reapi_tree(&bad_tree);
    let depth_err = decode_reapi_tree(&deep_tree);

    // Assert: invalid node name and excessive recursion depth are both rejected.
    assert!(slash_err.is_err());
    assert!(depth_err.is_err());
}

#[test]
fn percent_decode_plus_prefixed_sequence_remains_literal() {
    // Arrange: build a grpc-message containing literal %+a and %+1 sequences.
    let raw = "err %+a and %+1";

    // Act: percent-decode the trailer string.
    let decoded = percent_decode(raw);

    // Assert: plus-prefixed sequences are not parsed as hex escapes.
    assert_eq!(decoded, raw);
}

#[test]
fn percent_decode_valid_hex_and_plain_text_decodes_cleanly() {
    // Arrange: prepare one plain ASCII string and one percent-encoded UTF-8 message.
    let plain = "plain status";
    let encoded = "bad%20path%2F%C3%A9";

    // Act: percent-decode both inputs.
    let plain_out = percent_decode(plain);
    let encoded_out = percent_decode(encoded);

    // Assert: plain text passes through and valid hex sequences decode as UTF-8.
    assert_eq!(plain_out, plain);
    assert_eq!(encoded_out, "bad path/é");
}

#[test]
fn normalize_endpoint_unsupported_scheme_without_port_returns_error() {
    // Arrange: prepare unsupported schemes, missing ports, and valid endpoints.
    let bad_inputs = [
        "https://cache.example.com",
        "grpcs://cache.example.com",
        "http://cache.example.com/path:8080",
        "localhost:99999",
    ];
    let good_inputs = [
        "localhost:8080",
        "http://cache.example.com:8080/",
        "grpc://[::1]:9090",
    ];

    // Act: validate every candidate endpoint.
    let bad_results: Vec<_> = bad_inputs
        .iter()
        .map(|raw| normalize_endpoint(raw))
        .collect();
    let good_results: Vec<_> = good_inputs
        .iter()
        .map(|raw| normalize_endpoint(raw))
        .collect();

    // Assert: unsupported schemes and malformed ports fail while valid h2c endpoints succeed.
    assert!(bad_results.iter().all(Result::is_err));
    assert_eq!(
        good_results
            .into_iter()
            .map(Result::unwrap)
            .collect::<Vec<_>>(),
        vec!["localhost:8080", "cache.example.com:8080", "[::1]:9090"]
    );
}

#[test]
fn decode_digest_invalid_sha256_returns_error() {
    // Arrange: encode digests with an empty hash and an uppercase hash.
    let mut empty_digest = Vec::new();
    encode_varint_field(&mut empty_digest, 2, 10);
    let mut upper_digest = Vec::new();
    encode_string_field(&mut upper_digest, 1, &"A".repeat(64));
    encode_varint_field(&mut upper_digest, 2, 10);

    // Act: decode both invalid digest messages.
    let empty_err = decode_digest(&empty_digest);
    let upper_err = decode_digest(&upper_digest);

    // Assert: malformed digests are rejected at the codec boundary.
    assert!(empty_err.is_err());
    assert!(upper_err.is_err());
}

#[test]
fn decode_reapi_tree_subdir_size_mismatch_returns_error() {
    // Arrange: encode a Tree whose DirectoryNode declares a wrong size_bytes for its child Directory.
    let subdir_bytes = Vec::new();
    let wrong_digest = Digest {
        sha256: sha256_bytes(&subdir_bytes),
        size_bytes: 99,
    };
    let mut dir_node = Vec::new();
    encode_string_field(&mut dir_node, 1, "sub");
    encode_digest_field(&mut dir_node, 2, &wrong_digest);
    let mut root_bytes = Vec::new();
    encode_message_field(&mut root_bytes, 2, &dir_node);
    let mut tree_bytes = Vec::new();
    encode_message_field(&mut tree_bytes, 1, &root_bytes);
    encode_message_field(&mut tree_bytes, 2, &subdir_bytes);

    // Act: decode the Tree with mismatched subdirectory size metadata.
    let result = decode_reapi_tree(&tree_bytes);

    // Assert: subdirectory size mismatch fails decoding.
    assert!(result.is_err());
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
        duration_ms: 0,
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

#[test]
fn reapi_get_action_result_nonzero_exit_code_returns_none() {
    // Arrange: seed mock ActionCache with an ActionResult carrying exit_code = 1.
    let server = MockServer::start();
    let action_digest = Digest {
        sha256: sha256_bytes(b"failed-action"),
        size_bytes: 0,
    };
    let mut encoded = Vec::new();
    encode_varint_field(&mut encoded, 4, 1);
    server
        .state
        .lock()
        .action_results
        .insert(action_digest.sha256.clone(), encoded);
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();

    // Act: fetch the cached action result.
    let fetched = client.get_action_result(&action_digest).unwrap();

    // Assert: non-zero exit_code ActionResult is rejected as a cache miss.
    assert!(fetched.is_none());
}

#[test]
fn reapi_find_missing_blobs_chunks_above_2000_digests() {
    // Arrange: 2,501 missing digests against mock server tracking FindMissingBlobs RPC count.
    let server = MockServer::start();
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();
    let digests: Vec<Digest> = (0..2_501u64)
        .map(|idx| Digest {
            sha256: format!("{idx:064x}"),
            size_bytes: 16,
        })
        .collect();

    // Act: query missing digests.
    let missing = client.find_missing_blobs(&digests).unwrap();

    // Assert: request is split into 2 chunks and all 2,501 missing digests are returned.
    assert_eq!(server.state.lock().find_missing_calls, 2);
    assert_eq!(missing.len(), 2_501);
}

#[test]
fn reapi_get_blob_to_local_streams_large_blob_directly_to_cas() {
    // Arrange: seed mock server with a multi-chunk blob exceeding the batch cap.
    let server = MockServer::start();
    server.state.lock().max_batch_cap = 128 * 1024;
    let payload = vec![0x5au8; 600 * 1024];
    let digest = Digest {
        sha256: sha256_bytes(&payload),
        size_bytes: payload.len() as u64,
    };
    server
        .state
        .lock()
        .blobs
        .insert(digest.sha256.clone(), payload.clone());
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();

    // Act: stream the blob straight into local CAS via ByteStream/Read.
    let found = client.get_blob_to_local(&digest, &local).unwrap();

    // Assert: blob streamed in multiple chunks and matches expected bytes in local CAS.
    assert!(found);
    assert!(server.state.lock().bytestream_read_chunks > 1);
    assert_eq!(local.get_bytes(&digest).unwrap(), Some(payload));
}

#[test]
fn layered_cache_bwtb_skips_downloading_blobs_on_remote_action_cache_hit() {
    // Arrange: seed remote cache with a file action result and open an empty reader cache.
    let server = MockServer::start();
    let writer_dir = tempdir().unwrap();
    let writer_cache = LayeredCache::with_remote(
        LocalCache::open(writer_dir.path()).unwrap(),
        ReapiClient::connect(&server.addr, "", false).unwrap(),
        true,
    );
    let blob = writer_cache
        .local()
        .put_bytes(b"intermediate-bytes-stay-remote")
        .unwrap();
    let action_digest = Digest {
        sha256: sha256_bytes(b"bwtb-action"),
        size_bytes: 0,
    };
    let result = ActionResultValue {
        action_digest: action_digest.sha256.clone(),
        outputs: BTreeMap::from([(
            "mid.bin".to_string(),
            ArtifactValue::File {
                digest: blob.clone(),
                executable: false,
            },
        )]),
        duration_ms: 0,
    };
    writer_cache
        .put_action_result_canonical(&action_digest, "weld-out/gen/cfg/root/0/pkg", &result, true)
        .unwrap();
    let reader_dir = tempdir().unwrap();
    let reader_cache = LayeredCache::with_remote(
        LocalCache::open(reader_dir.path())
            .unwrap()
            .with_download_cache_dir(None),
        ReapiClient::connect(&server.addr, "", false).unwrap(),
        false,
    );

    // Act: fetch canonical action result twice (first remote, second local metadata hit).
    let first = reader_cache
        .get_action_result_canonical(
            &action_digest,
            "weld-out/gen/cfg/root/0/pkg",
            &["mid.bin".to_string()],
        )
        .unwrap();
    let second = reader_cache
        .get_action_result_canonical(
            &action_digest,
            "weld-out/gen/cfg/root/0/pkg",
            &["mid.bin".to_string()],
        )
        .unwrap();

    // Assert: remote metadata hit succeeds without downloading file blobs until needed.
    assert_eq!(
        first.as_ref().map(|(_, src)| *src),
        Some(CacheHitSource::Remote)
    );
    assert_eq!(
        second.as_ref().map(|(_, src)| *src),
        Some(CacheHitSource::Local)
    );
    assert!(!reader_cache.local().contains_blob(&blob).unwrap());
    let state = server.state.lock();
    assert_eq!(state.batch_read_calls, 0);
    assert_eq!(state.bytestream_read_chunks, 0);
}

#[test]
fn materialize_outputs_fetches_twenty_file_directory_in_one_batch_read() {
    // Arrange: seed remote server with 20 small blobs and build a directory manifest.
    let server = MockServer::start();
    let mut entries = Vec::new();
    for idx in 0..20 {
        let data = format!("file-contents-{idx}").into_bytes();
        let digest = Digest {
            sha256: sha256_bytes(&data),
            size_bytes: data.len() as u64,
        };
        server
            .state
            .lock()
            .blobs
            .insert(digest.sha256.clone(), data);
        entries.push(TreeEntry {
            rel_path: format!("f{idx:02}.txt"),
            digest,
            executable: false,
            symlink_target: None,
        });
    }
    let manifest = TreeManifest::from_entries(entries).unwrap();
    let repo_dir = tempdir().unwrap();
    let cache = LayeredCache::with_remote(
        LocalCache::open(&repo_dir.path().join("weld-out"))
            .unwrap()
            .with_download_cache_dir(None),
        ReapiClient::connect(&server.addr, "", false).unwrap(),
        false,
    );
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(RepoId::root(), "", "bundle").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    let outputs = BTreeMap::from([("bundle".to_string(), ArtifactValue::Directory { manifest })]);
    let mut stats = Stats::default();

    // Act: materialize the 20-file directory output from remote CAS.
    let built =
        materialize_outputs(repo_dir.path(), &owner, 0, &outputs, &cache, &mut stats).unwrap();

    // Assert: all 20 files are fetched in a single BatchReadBlobs RPC and exist on disk.
    assert_eq!(built.len(), 1);
    assert_eq!(server.state.lock().batch_read_calls, 1);
    let out_dir = Path::new(&built[0].path);
    for idx in 0..20 {
        assert_eq!(
            fs::read_to_string(out_dir.join(format!("f{idx:02}.txt"))).unwrap(),
            format!("file-contents-{idx}")
        );
    }
}

#[test]
fn h2c_pool_enforces_max_connections_under_concurrent_load() {
    // Arrange: pool capped at 2 connections against a mock server with 25ms RPC delay.
    let server = MockServer::start();
    server.state.lock().capabilities_delay_ms = 25;
    let pool = Arc::new(H2cPool::with_max_connections(
        server.addr.clone(),
        server.addr.clone(),
        2,
    ));

    // Act: issue 6 concurrent unary RPCs through the capped pool.
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let shared_pool = Arc::clone(&pool);
            thread::spawn(move || shared_pool.unary(PATH_GET_CAPABILITIES, &[]).unwrap())
        })
        .collect();
    for handle in handles {
        assert_eq!(handle.join().unwrap().status, 0);
    }

    // Assert: server never observes more than 2 concurrent active connections.
    let state = server.state.lock();
    assert_eq!(state.get_capabilities_calls, 6);
    assert!(
        state.max_active_connections <= 2,
        "expected <= 2 concurrent connections, saw {}",
        state.max_active_connections
    );
}

#[test]
fn reapi_unavailable_retries_and_capabilities_fetch_once_under_contention() {
    // Arrange: server returns UNAVAILABLE twice before serving GetCapabilities.
    let server = MockServer::start();
    server.state.lock().unavailable_remaining = 2;
    let client = Arc::new(ReapiClient::connect(&server.addr, "", false).unwrap());

    // Act: invoke ensure_capabilities concurrently from 4 threads.
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let shared = Arc::clone(&client);
            thread::spawn(move || shared.ensure_capabilities().unwrap())
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }

    // Assert: retries recovered cleanly and only one logical capability fetch ran.
    let state = server.state.lock();
    assert_eq!(state.unavailable_remaining, 0);
    assert_eq!(state.get_capabilities_calls, 3);
}

#[test]
fn reapi_upload_skips_find_missing_for_known_remote_blobs() {
    // Arrange: upload an action result once, then upload a second action referencing the same blob.
    let server = MockServer::start();
    let dir = tempdir().unwrap();
    let local = LocalCache::open(dir.path()).unwrap();
    let blob = local.put_bytes(b"reused-blob").unwrap();
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();
    let mk_result = |tag: &[u8]| ActionResultValue {
        action_digest: sha256_bytes(tag),
        outputs: BTreeMap::from([(
            "out.txt".to_string(),
            ArtifactValue::File {
                digest: blob.clone(),
                executable: false,
            },
        )]),
        duration_ms: 0,
    };

    // Act: upload two distinct action results sharing the same output blob.
    client
        .upload_action_result(
            &Digest {
                sha256: sha256_bytes(b"act1"),
                size_bytes: 0,
            },
            &mk_result(b"act1"),
            &local,
        )
        .unwrap();
    let calls_after_first = server.state.lock().find_missing_calls;
    client
        .upload_action_result(
            &Digest {
                sha256: sha256_bytes(b"act2"),
                size_bytes: 0,
            },
            &mk_result(b"act2"),
            &local,
        )
        .unwrap();

    // Assert: second upload skipped FindMissingBlobs completely.
    assert_eq!(calls_after_first, 1);
    assert_eq!(server.state.lock().find_missing_calls, 1);
}

#[test]
fn h2c_upload_exceeding_initial_window_flushes_and_completes() {
    // Arrange: a mock h2c server with 32 KiB stream window and a 192 KiB blob payload.
    let server = MockServer::start();
    let payload: Vec<u8> = (0..(192 * 1024)).map(|i| (i % 251) as u8).collect();
    let sha = sha256_bytes(&payload);
    let digest = Digest {
        sha256: sha.clone(),
        size_bytes: payload.len() as u64,
    };
    let client = ReapiClient::connect(&server.addr, "", false).unwrap();

    // Act: upload payload exceeding both initial stream and connection flow-control windows.
    let (done_tx, done_rx) = mpsc::channel();
    thread::spawn(move || {
        let res = client.put_blob(&digest, &payload);
        let _ = done_tx.send(res);
    });
    let outcome = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("h2c upload deadlocked waiting for WINDOW_UPDATE");

    // Assert: upload completed without deadlock and stored exact bytes on server.
    outcome.unwrap();
    assert_eq!(server.state.lock().blobs[&sha].len(), 192 * 1024);
}

#[cfg(unix)]
#[test]
fn reapi_bwtb_evicted_remote_blob_recovers_by_bypassing_action_cache() {
    // Arrange: repo built once uploading to remote REAPI, then remote CAS blob evicted while AC entry remains.
    let server = MockServer::start();
    let repo_dir = tempdir().unwrap();
    let repo = repo_dir.path();
    fs::write(repo.join("WELD"), "repo(name = \"bwtb_evict\")\n").unwrap();
    fs::write(
        repo.join("defs.bzl"),
        r#"
def _gen_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.run(
        ["/bin/sh", "-c", "printf 'recovered-ok' > \"$1\"", "--", out.as_output()],
        category = "Gen",
    )
    return [DefaultInfo(default_output = out)]

gen = rule(impl = _gen_impl, attrs = {})
"#,
    )
    .unwrap();
    fs::write(
        repo.join("BUILD"),
        "load(\":defs.bzl\", \"gen\")\ngen(name = \"a\")\n",
    )
    .unwrap();
    let build_with = |args: &[&str]| {
        let cli = <crate::cli::CliArgs as clap::Parser>::try_parse_from(args).unwrap();
        crate::engine::execute(&cli, repo).unwrap()
    };
    let first = build_with(&[
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "--remote-cache",
        &server.addr,
        "--remote-cache-upload",
        "build",
        "//:a",
    ]);
    assert!(first.ok, "{:?}", first.error);
    let out_sha = first.materialized[0].sha256.clone();
    server.state.lock().blobs.remove(&out_sha);
    fs::remove_dir_all(repo.join("weld-out")).unwrap();

    // Act: build from clean local state; remote AC hits metadata-only with missing remote CAS blob.
    let second = build_with(&[
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "--remote-cache",
        &server.addr,
        "--remote-cache-upload",
        "build",
        "//:a",
    ]);

    // Assert: recovery bypassed the poisoned AC entry, re-executed, materialized output, and restored remote CAS.
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(second.stats.cas_evictions_recovered, 1);
    assert_eq!(second.stats.actions_executed, 1);
    assert_eq!(
        fs::read_to_string(&second.materialized[0].path).unwrap(),
        "recovered-ok"
    );
    assert!(server.state.lock().blobs.contains_key(&out_sha));
}

#[cfg(unix)]
fn run_weld_remote(repo: &Path, addr: &str, upload: bool, command_args: &[&str]) -> CommandOutput {
    let mut args = vec![
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "--remote-cache",
        addr,
    ];
    if upload {
        args.push("--remote-cache-upload");
    }
    args.extend_from_slice(command_args);
    let cli = CliArgs::try_parse_from(args).unwrap();
    execute(&cli, repo).unwrap()
}

#[cfg(unix)]
#[test]
fn bwtb_remote_ac_hit_issues_zero_find_missing_blobs_rpcs() {
    // Arrange: three-step Run chain uploaded to remote cache, then cold local state with counters reset.
    let server = MockServer::start();
    let repo_dir = tempdir().unwrap();
    let repo = repo_dir.path();
    fs::write(repo.join("WELD"), "repo(name = \"bwtb_zero_fmb\")\n").unwrap();
    fs::write(
        repo.join("BUILD"),
        r#"
genrule(name = "a", out = "a.txt", cmd = ["/bin/sh", "-c", "printf 'stage-a' > \"$1\"", "_", "$(OUT a.txt)"])
genrule(name = "b", deps = [":a"], out = "b.txt", cmd = ["/bin/sh", "-c", "printf '%s-b' \"$(cat \"$1\")\" > \"$2\"", "_", "$(location :a)", "$(OUT b.txt)"])
genrule(name = "c", deps = [":b"], out = "c.txt", cmd = ["/bin/sh", "-c", "printf '%s-c' \"$(cat \"$1\")\" > \"$2\"", "_", "$(location :b)", "$(OUT c.txt)"])
"#,
    )
    .unwrap();
    let first = run_weld_remote(repo, &server.addr, true, &["build", "//:c"]);
    assert!(first.ok, "{:?}", first.error);
    let c_sha = first.materialized[0].sha256.clone();
    fs::remove_dir_all(repo.join("weld-out")).unwrap();
    {
        let mut state = server.state.lock();
        state.find_missing_calls = 0;
        state.fetched_blobs.clear();
        state.batch_read_calls = 0;
        state.bytestream_read_chunks = 0;
    }

    // Act: build leaf target from clean local state with remote cache reads only.
    let second = run_weld_remote(repo, &server.addr, false, &["build", "//:c"]);

    // Assert: all three actions hit remote AC with zero FindMissingBlobs calls and only `c`'s blob fetched.
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(second.stats.action_cache_remote_hits, 3);
    assert_eq!(second.stats.actions_executed, 0);
    assert_eq!(
        fs::read_to_string(&second.materialized[0].path).unwrap(),
        "stage-a-b-c"
    );
    let state = server.state.lock();
    assert_eq!(state.find_missing_calls, 0);
    assert_eq!(state.fetched_blobs, vec![c_sha]);
}

#[cfg(unix)]
#[test]
fn evicted_remote_blob_recovers_through_copy_file_chain() {
    // Arrange: Run producer -> CopyFile forwarder -> Run consumer, with producer blob evicted and local CAS cleared.
    let server = MockServer::start();
    let repo_dir = tempdir().unwrap();
    let repo = repo_dir.path();
    fs::write(repo.join("WELD"), "repo(name = \"copy_evict\")\n").unwrap();
    fs::write(
        repo.join("defs.bzl"),
        r#"
def _prod_impl(ctx):
    out = ctx.actions.declare_output("a.txt")
    ctx.actions.run(
        ["/bin/sh", "-c", "printf 'from-a' > \"$1\"", "--", out.as_output()],
        category = "Prod",
    )
    return [DefaultInfo(default_output = out)]

def _copy_impl(ctx):
    src = ctx.attrs.src[DefaultInfo].default_outputs[0]
    out = ctx.actions.copy_file("b.txt", src)
    return [DefaultInfo(default_output = out)]

def _cons_impl(ctx):
    src = ctx.attrs.src[DefaultInfo].default_outputs[0]
    out = ctx.actions.declare_output("c.txt")
    ctx.actions.run(
        ["/bin/sh", "-c", "cp \"$1\" \"$2\"", "--", src, out.as_output()],
        category = "Cons",
    )
    return [DefaultInfo(default_output = out)]

prod = rule(impl = _prod_impl, attrs = {})
fwd = rule(impl = _copy_impl, attrs = {"src": attrs.dep()})
cons = rule(impl = _cons_impl, attrs = {"src": attrs.dep()})
"#,
    )
    .unwrap();
    fs::write(
        repo.join("BUILD"),
        r#"
load(":defs.bzl", "prod", "fwd", "cons")
prod(name = "a")
fwd(name = "b", src = ":a")
cons(name = "c", src = ":b")
"#,
    )
    .unwrap();
    let first = run_weld_remote(repo, &server.addr, true, &["build", "//:b"]);
    assert!(first.ok, "{:?}", first.error);
    let a_sha = first.materialized[0].sha256.clone();
    {
        let mut state = server.state.lock();
        state.blobs.remove(&a_sha);
        state.find_missing_calls = 0;
    }
    fs::remove_dir_all(repo.join("weld-out/cas")).unwrap();

    // Act: build consumer `//:c` without cache uploads so recovery must walk back through CopyFile `//:b` to `//:a`.
    let second = run_weld_remote(repo, &server.addr, false, &["build", "//:c"]);

    // Assert: CopyFile recovery rebuilt `//:a`, completed `//:b` and `//:c`, and issued zero FindMissingBlobs calls.
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(second.stats.cas_evictions_recovered, 2);
    assert_eq!(
        fs::read_to_string(&second.materialized[0].path).unwrap(),
        "from-a"
    );
    assert_eq!(server.state.lock().find_missing_calls, 0);
}

#[cfg(unix)]
#[test]
fn evicted_remote_blob_recovers_in_dynamic_output() {
    // Arrange: Run producer uploaded to remote cache, then blob evicted and local weld-out wiped before dynamic_output build.
    let server = MockServer::start();
    let repo_dir = tempdir().unwrap();
    let repo = repo_dir.path();
    fs::write(repo.join("WELD"), "repo(name = \"dyn_evict\")\n").unwrap();
    fs::write(
        repo.join("defs.bzl"),
        r#"
def _dyn_cb(ctx, artifacts, outputs):
    src = artifacts.keys()[0]
    dst = outputs.keys()[0]
    ctx.actions.write(dst, "dyn:" + artifacts[src].read_string())

def _dyn_impl(ctx):
    src = ctx.attrs.src[DefaultInfo].default_outputs[0]
    out = ctx.actions.declare_output("result.txt")
    ctx.actions.dynamic_output(dynamic = [src], outputs = [out], f = _dyn_cb)
    return [DefaultInfo(default_output = out)]

dyn_rule = rule(impl = _dyn_impl, attrs = {"src": attrs.dep()})
"#,
    )
    .unwrap();
    fs::write(
        repo.join("BUILD"),
        r#"
load(":defs.bzl", "dyn_rule")
genrule(name = "prod", out = "in.txt", cmd = ["/bin/sh", "-c", "printf 'hello-dyn' > \"$1\"", "_", "$(OUT in.txt)"])
dyn_rule(name = "dyn", src = ":prod")
"#,
    )
    .unwrap();
    let first = run_weld_remote(repo, &server.addr, true, &["build", "//:prod"]);
    assert!(first.ok, "{:?}", first.error);
    let prod_sha = first.materialized[0].sha256.clone();
    {
        let mut state = server.state.lock();
        state.blobs.remove(&prod_sha);
        state.find_missing_calls = 0;
    }
    fs::remove_dir_all(repo.join("weld-out")).unwrap();

    // Act: build dynamic_output target with read-only remote cache after producer blob eviction.
    let second = run_weld_remote(repo, &server.addr, false, &["build", "//:dyn"]);

    // Assert: producer was transparently rebuilt with zero FindMissingBlobs calls and callback read the recovered bytes.
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(second.stats.cas_evictions_recovered, 1);
    assert_eq!(
        fs::read_to_string(&second.materialized[0].path).unwrap(),
        "dyn:hello-dyn"
    );
    assert_eq!(server.state.lock().find_missing_calls, 0);
}

#[cfg(unix)]
#[test]
fn evicted_remote_blob_recovers_in_single_and_mapped_tests() {
    // Arrange: distinct Run producers for single test, mapped discover, and mapped run, all evicted from remote CAS.
    let server = MockServer::start();
    let repo_dir = tempdir().unwrap();
    let repo = repo_dir.path();
    fs::write(repo.join("WELD"), "repo(name = \"test_evict\")\n").unwrap();
    fs::write(
        repo.join("defs.bzl"),
        r#"
def _single_impl(ctx):
    src = ctx.attrs.src[DefaultInfo].default_outputs[0]
    return [
        DefaultInfo(),
        TestInfo(
            name = ctx.label.name,
            command = ["/bin/sh", "-c", "test \"$(cat \"$1\")\" = \"single-ok\"", "--", src],
        ),
    ]

def _mapped_impl(ctx):
    disc_src = ctx.attrs.disc_src[DefaultInfo].default_outputs[0]
    run_src = ctx.attrs.run_src[DefaultInfo].default_outputs[0]
    disc_cmd = [
        "/bin/sh",
        "-c",
        "test \"$(cat \"$1\")\" = \"disc-ok\" && printf '%s' '{\"cases\":[{\"id\":\"c1\",\"fingerprint\":\"f1\"}]}' > \"$WELD_MANIFEST\"",
        "--",
        disc_src,
    ]
    run_cmd = [
        "/bin/sh",
        "-c",
        "test \"$(cat \"$1\")\" = \"run-ok\" && printf '%s' '{\"results\":[{\"id\":\"c1\",\"outcome\":\"pass\"}]}' > \"$WELD_REPORT\"",
        "--",
        run_src,
    ]
    ctx.actions.map(name = "cases", discover = disc_cmd, run = run_cmd, inputs = [], is_test = True)
    return [
        DefaultInfo(),
        TestInfo(name = ctx.label.name, command = run_cmd, discover = True, type = "weld_mapped"),
    ]

single_test = rule(impl = _single_impl, attrs = {"src": attrs.dep()}, is_test = True)
mapped_test = rule(
    impl = _mapped_impl,
    attrs = {"disc_src": attrs.dep(), "run_src": attrs.dep()},
    is_test = True,
)
"#,
    )
    .unwrap();
    fs::write(
        repo.join("BUILD"),
        r#"
load(":defs.bzl", "single_test", "mapped_test")
genrule(name = "prod_single", out = "s.txt", cmd = ["/bin/sh", "-c", "printf 'single-ok' > \"$1\"", "_", "$(OUT s.txt)"])
genrule(name = "prod_disc", out = "d.txt", cmd = ["/bin/sh", "-c", "printf 'disc-ok' > \"$1\"", "_", "$(OUT d.txt)"])
genrule(name = "prod_run", out = "r.txt", cmd = ["/bin/sh", "-c", "printf 'run-ok' > \"$1\"", "_", "$(OUT r.txt)"])
single_test(name = "single_t", src = ":prod_single")
mapped_test(name = "mapped_t", disc_src = ":prod_disc", run_src = ":prod_run")
"#,
    )
    .unwrap();
    let seeded = run_weld_remote(
        repo,
        &server.addr,
        true,
        &["build", "//:prod_single", "//:prod_disc", "//:prod_run"],
    );
    assert!(seeded.ok, "{:?}", seeded.error);
    {
        let mut state = server.state.lock();
        for out in &seeded.materialized {
            state.blobs.remove(&out.sha256);
        }
        state.find_missing_calls = 0;
    }
    fs::remove_dir_all(repo.join("weld-out")).unwrap();

    // Act: run both single and mapped tests from clean local state with read-only remote cache.
    let result = run_weld_remote(
        repo,
        &server.addr,
        false,
        &["test", "//:single_t", "//:mapped_t"],
    );

    // Assert: all three evicted producer blobs recovered with zero FindMissingBlobs calls and both tests passed.
    assert!(result.ok, "{:?} {:?}", result.error, result.test_reports);
    assert_eq!(result.stats.cas_evictions_recovered, 3);
    assert_eq!(result.test_reports.len(), 2);
    assert!(result.test_reports.iter().all(|report| report.passed));
    assert_eq!(server.state.lock().find_missing_calls, 0);
}

#[cfg(unix)]
#[test]
fn evicted_remote_blob_with_changed_digest_rebuilds_downstream() {
    // Arrange: producer reading an untracked marker file forwarded through CopyFile, evicted and marker updated to v2.
    let server = MockServer::start();
    let repo_dir = tempdir().unwrap();
    let repo = repo_dir.path();
    let marker = repo_dir.path().join("marker.txt");
    fs::write(&marker, "v1").unwrap();
    fs::write(
        repo.join("WELD"),
        "repo(name = \"drift_evict\")\nsandbox(mode = \"off\")\n",
    )
    .unwrap();
    fs::write(
        repo.join("defs.bzl"),
        r#"
def _copy_impl(ctx):
    src = ctx.attrs.src[DefaultInfo].default_outputs[0]
    out = ctx.actions.copy_file("mid.txt", src)
    return [DefaultInfo(default_output = out)]

fwd = rule(impl = _copy_impl, attrs = {"src": attrs.dep()})
"#,
    )
    .unwrap();
    fs::write(
        repo.join("BUILD"),
        format!(
            r#"
load(":defs.bzl", "fwd")
genrule(name = "prod", out = "p.txt", cmd = ["/bin/sh", "-c", "cat '{marker}' > \"$1\"", "_", "$(OUT p.txt)"])
fwd(name = "mid", src = ":prod")
genrule(name = "cons", deps = [":mid"], out = "c.txt", cmd = ["/bin/cp", "$(location :mid)", "$(OUT c.txt)"])
"#,
            marker = marker.display()
        ),
    )
    .unwrap();
    let first = run_weld_remote(repo, &server.addr, true, &["build", "//:cons"]);
    assert!(first.ok, "{:?}", first.error);
    let v1_sha = first.materialized[0].sha256.clone();
    {
        let mut state = server.state.lock();
        state.blobs.remove(&v1_sha);
        state.find_missing_calls = 0;
    }
    fs::remove_dir_all(repo.join("weld-out/cas")).unwrap();
    fs::write(&marker, "v2").unwrap();

    // Act: rebuild consumer without upload after evicting v1 and mutating the untracked marker.
    let second = run_weld_remote(repo, &server.addr, false, &["build", "//:cons"]);

    // Assert: EvictionDigestChanged triggered retry, rebuilt mid and cons with v2, and issued zero FindMissingBlobs calls.
    assert!(second.ok, "{:?}", second.error);
    assert!(second.stats.cas_evictions_recovered >= 1);
    assert_eq!(
        fs::read_to_string(&second.materialized[0].path).unwrap(),
        "v2"
    );
    assert_eq!(server.state.lock().find_missing_calls, 0);
}

#[test]
fn decode_batch_read_response_preserves_item_errors_without_valid_digest() {
    // Arrange: encode error items with an empty digest, a missing digest, and an OK item missing digest.
    let mut err_status = Vec::new();
    encode_varint_field(&mut err_status, 1, 13);
    encode_string_field(&mut err_status, 2, "backend failed");
    let mut empty_digest_err = Vec::new();
    encode_message_field(&mut empty_digest_err, 1, &[]);
    encode_message_field(&mut empty_digest_err, 3, &err_status);
    let mut resp_empty = Vec::new();
    encode_message_field(&mut resp_empty, 1, &empty_digest_err);
    let mut missing_digest_err = Vec::new();
    encode_message_field(&mut missing_digest_err, 3, &err_status);
    let mut resp_missing_err = Vec::new();
    encode_message_field(&mut resp_missing_err, 1, &missing_digest_err);
    let mut resp_missing_ok = Vec::new();
    encode_message_field(&mut resp_missing_ok, 1, &[]);

    // Act: decode all three responses.
    let empty_items = decode_batch_read_response(&resp_empty).unwrap();
    let missing_err = decode_batch_read_response(&resp_missing_err)
        .err()
        .expect("missing digest error item should fail");
    let missing_ok_err = decode_batch_read_response(&resp_missing_ok)
        .err()
        .expect("missing digest ok item should fail");

    // Assert: server status errors are preserved and missing OK digests fail explicitly.
    assert_eq!(empty_items.len(), 1);
    assert_eq!(empty_items[0].code, 13);
    assert_eq!(empty_items[0].message, "backend failed");
    assert!(missing_err.to_string().contains("backend failed"));
    assert!(missing_ok_err.to_string().contains("missing digest"));
}

#[test]
fn decode_action_result_rejects_traversal_and_empty_paths() {
    // Arrange: encode an OutputFile with traversal and an OutputDirectory with an empty path.
    let digest = Digest {
        sha256: sha256_bytes(b"payload"),
        size_bytes: 7,
    };
    let mut file_node = Vec::new();
    encode_string_field(&mut file_node, 1, "../escape");
    encode_digest_field(&mut file_node, 2, &digest);
    let mut file_resp = Vec::new();
    encode_message_field(&mut file_resp, 2, &file_node);
    let mut dir_node = Vec::new();
    encode_digest_field(&mut dir_node, 3, &digest);
    let mut dir_resp = Vec::new();
    encode_message_field(&mut dir_resp, 3, &dir_node);

    // Act: decode both malformed ActionResult payloads.
    let file_err = decode_action_result(&file_resp);
    let dir_err = decode_action_result(&dir_resp);

    // Assert: invalid output paths fail at the codec boundary.
    assert!(file_err.is_err());
    assert!(dir_err.is_err());
}

#[test]
fn decode_server_capabilities_ignores_negative_int64_max_batch() {
    // Arrange: encode CacheCapabilities.max_batch_total_size_bytes as -1 (two's-complement u64::MAX).
    let mut caps = Vec::new();
    encode_varint_field(&mut caps, 1, 1);
    encode_varint_field(&mut caps, 4, u64::MAX);
    let mut resp = Vec::new();
    encode_message_field(&mut resp, 1, &caps);

    // Act: decode server capabilities.
    let decoded = decode_server_capabilities(&resp).unwrap();

    // Assert: negative int64 wire value is ignored and default limit stays active.
    assert!(decoded.supports_sha256);
    assert_eq!(decoded.max_batch_total_size_bytes, 2 * 1024 * 1024);
}

#[test]
fn decode_reapi_tree_rejects_dag_bomb_exceeding_entry_limit() {
    // Arrange: construct a 20-level binary DAG of empty directories expanding past MAX_TREE_ENTRIES.
    let mut subdirs = Vec::new();
    let mut prev_bytes = Vec::new();
    for level in 0..20 {
        subdirs.push(prev_bytes.clone());
        let child_digest = Digest {
            sha256: sha256_bytes(&prev_bytes),
            size_bytes: prev_bytes.len() as u64,
        };
        let mut node = Vec::new();
        for name in ["a", "b"] {
            let mut dir_entry = Vec::new();
            encode_string_field(&mut dir_entry, 1, &format!("{name}{level}"));
            encode_digest_field(&mut dir_entry, 2, &child_digest);
            encode_message_field(&mut node, 2, &dir_entry);
        }
        prev_bytes = node;
    }
    let mut tree_bytes = Vec::new();
    encode_message_field(&mut tree_bytes, 1, &prev_bytes);
    for subdir in &subdirs {
        encode_message_field(&mut tree_bytes, 2, subdir);
    }

    // Act: decode the DAG bomb Tree payload.
    let err = decode_reapi_tree(&tree_bytes).unwrap_err();

    // Assert: decoding stops at the entry/visit limit instead of expanding 2^20 directories.
    assert!(err.to_string().contains("maximum entry count"));
}

#[cfg(unix)]
fn run_git_cmd(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

#[cfg(unix)]
fn setup_immutable_chain_repo() -> (tempfile::TempDir, tempfile::TempDir) {
    let ext_dir = tempdir().unwrap();
    let ext = ext_dir.path();
    fs::write(ext.join("WELD"), "repo(name = \"ext\")\n").unwrap();
    fs::write(
        ext.join("defs.bzl"),
        r#"
def _internal_impl(ctx):
    out = ctx.actions.declare_output("internal.txt")
    ctx.actions.run(
        ["/bin/sh", "-c", "printf 'internal-secret' > \"$1\"", "--", out.as_output()],
        category = "Internal",
    )
    return [DefaultInfo(default_output = out)]

def _boundary_impl(ctx):
    src = ctx.attrs.src[DefaultInfo].default_outputs[0]
    out = ctx.actions.declare_output("boundary.txt")
    ctx.actions.run(
        ["/bin/sh", "-c", "cat \"$1\" > \"$2\" && printf ':boundary' >> \"$2\"", "--", src, out.as_output()],
        category = "Boundary",
    )
    return [DefaultInfo(default_output = out)]

def _copy_impl(ctx):
    src = ctx.attrs.src[DefaultInfo].default_outputs[0]
    out = ctx.actions.copy_file("copied.txt", src)
    return [DefaultInfo(default_output = out)]

internal_rule = rule(impl = _internal_impl, attrs = {})
boundary_rule = rule(impl = _boundary_impl, attrs = {"src": attrs.dep()})
copy_rule = rule(impl = _copy_impl, attrs = {"src": attrs.dep()})
"#,
    )
    .unwrap();
    fs::write(
        ext.join("BUILD"),
        r#"
load(":defs.bzl", "internal_rule", "boundary_rule", "copy_rule")
internal_rule(name = "internal")
boundary_rule(name = "boundary", src = ":internal")
copy_rule(name = "boundary_copy", src = ":boundary", visibility = ["PUBLIC"])
"#,
    )
    .unwrap();
    run_git_cmd(ext, &["init"]);
    run_git_cmd(ext, &["config", "user.name", "Test User"]);
    run_git_cmd(ext, &["config", "user.email", "test@example.com"]);
    run_git_cmd(ext, &["add", "."]);
    run_git_cmd(ext, &["commit", "-m", "initial ext"]);
    let rev = run_git_cmd(ext, &["rev-parse", "HEAD"]);
    let ext_url = Url::from_directory_path(ext).unwrap().to_string();
    let root_dir = tempdir().unwrap();
    let root = root_dir.path();
    fs::write(
        root.join("WELD"),
        format!(
            r#"
repo(name = "app")
git_dep(name = "ext", url = "{ext_url}", rev = "{rev}")
"#
        ),
    )
    .unwrap();
    fs::write(
        root.join("defs.bzl"),
        r#"
def _app_impl(ctx):
    src = ctx.attrs.src[DefaultInfo].default_outputs[0]
    out = ctx.actions.declare_output("app.txt")
    ctx.actions.run(
        ["/bin/sh", "-c", "cat \"$1\" > \"$2\" && printf ':app' >> \"$2\"", "--", src, out.as_output()],
        category = "App",
    )
    return [DefaultInfo(default_output = out)]

app_rule = rule(impl = _app_impl, attrs = {"src": attrs.dep()})
"#,
    )
    .unwrap();
    fs::write(
        root.join("BUILD"),
        r#"
load(":defs.bzl", "app_rule")
app_rule(name = "app", src = "@ext//:boundary_copy")
"#,
    )
    .unwrap();
    (ext_dir, root_dir)
}

#[cfg(unix)]
#[test]
fn download_and_extract_actions_skip_remote_action_cache_and_upload() {
    // Arrange: build a local .tar.gz archive served over file:// and an empty remote REAPI server.
    let server = MockServer::start();
    let repo_dir = tempdir().unwrap();
    let repo = repo_dir.path();
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = TarBuilder::new(&mut encoder);
        let data = b"archive-member";
        let mut header = TarHeader::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "pkg/item.txt", &data[..])
            .unwrap();
        builder.finish().unwrap();
    }
    let tgz_bytes = encoder.finish().unwrap();
    let tgz_sha = sha256_bytes(&tgz_bytes);
    let tgz_size = tgz_bytes.len();
    let archive_path = repo.join("payload.tar.gz");
    fs::write(&archive_path, &tgz_bytes).unwrap();
    let archive_url = Url::from_file_path(&archive_path).unwrap().to_string();
    fs::write(repo.join("WELD"), "repo(name = \"dl_local\")\n").unwrap();
    fs::write(
        repo.join("defs.bzl"),
        format!(
            r#"
def _fetch_impl(ctx):
    archive = ctx.actions.declare_output("archive.tar.gz")
    ctx.actions.download_file(
        archive,
        url = "{archive_url}",
        sha256 = "{tgz_sha}",
        size_bytes = {tgz_size},
    )
    extracted = ctx.actions.declare_output("extracted", dir = True)
    ctx.actions.extract_archive(extracted, archive, strip_prefix = "pkg")
    return [DefaultInfo(default_output = extracted)]

fetch = rule(impl = _fetch_impl, attrs = {{}})
"#
        ),
    )
    .unwrap();
    fs::write(
        repo.join("BUILD"),
        "load(\":defs.bzl\", \"fetch\")\nfetch(name = \"pkg\")\n",
    )
    .unwrap();

    // Act: build download_file + extract_archive with remote cache upload enabled.
    let output = run_weld_remote(repo, &server.addr, true, &["build", "//:pkg"]);

    // Assert: build succeeds locally while remote AC, CAS, and blob fetches remain untouched.
    assert!(output.ok, "{:?}", output.error);
    let state = server.state.lock();
    assert!(state.action_results.is_empty());
    assert!(state.blobs.is_empty());
    assert!(state.fetched_blobs.is_empty());
}

#[cfg(unix)]
#[test]
fn frontier_upload_scope_uploads_mutable_and_boundary_only_skipping_immutable_internals() {
    // Arrange: mutable root app depending via copy_file on an immutable git_dep with internal -> boundary.
    let server = MockServer::start();
    let (_ext_dir, root_dir) = setup_immutable_chain_repo();
    let internal_sha = sha256_bytes(b"internal-secret");
    let boundary_sha = sha256_bytes(b"internal-secret:boundary");
    let app_sha = sha256_bytes(b"internal-secret:boundary:app");

    // Act: build //:app with default frontier remote-cache upload scope.
    let output = run_weld_remote(root_dir.path(), &server.addr, true, &["build", "//:app"]);

    // Assert: only app and boundary run actions upload; immutable internal action stays local.
    assert!(output.ok, "{:?}", output.error);
    let state = server.state.lock();
    assert_eq!(state.action_results.len(), 2);
    assert!(state.blobs.contains_key(&app_sha));
    assert!(state.blobs.contains_key(&boundary_sha));
    assert!(!state.blobs.contains_key(&internal_sha));
}

#[cfg(unix)]
#[test]
fn all_upload_scope_uploads_immutable_internal_actions() {
    // Arrange: mutable root app depending via copy_file on an immutable git_dep with internal -> boundary.
    let server = MockServer::start();
    let (_ext_dir, root_dir) = setup_immutable_chain_repo();
    let internal_sha = sha256_bytes(b"internal-secret");
    let boundary_sha = sha256_bytes(b"internal-secret:boundary");
    let app_sha = sha256_bytes(b"internal-secret:boundary:app");

    // Act: build //:app with --remote-cache-upload-scope all.
    let output = run_weld_remote(
        root_dir.path(),
        &server.addr,
        true,
        &["--remote-cache-upload-scope", "all", "build", "//:app"],
    );

    // Assert: app, boundary, and immutable internal run actions all upload to remote cache.
    assert!(output.ok, "{:?}", output.error);
    let state = server.state.lock();
    assert_eq!(state.action_results.len(), 3);
    assert!(state.blobs.contains_key(&app_sha));
    assert!(state.blobs.contains_key(&boundary_sha));
    assert!(state.blobs.contains_key(&internal_sha));
}

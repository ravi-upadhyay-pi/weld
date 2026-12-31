use std::collections::VecDeque;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::net::ToSocketAddrs;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use parking_lot::Mutex;

const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const FRAME_DATA: u8 = 0x0;
const FRAME_HEADERS: u8 = 0x1;
const FRAME_RST_STREAM: u8 = 0x3;
const FRAME_SETTINGS: u8 = 0x4;
const FRAME_PING: u8 = 0x6;
const FRAME_GOAWAY: u8 = 0x7;
const FRAME_WINDOW_UPDATE: u8 = 0x8;
const FRAME_CONTINUATION: u8 = 0x9;

const FLAG_END_STREAM: u8 = 0x1;
const FLAG_ACK: u8 = 0x1;
const FLAG_END_HEADERS: u8 = 0x4;
const FLAG_PADDED: u8 = 0x8;
const FLAG_PRIORITY: u8 = 0x20;

const SETTINGS_INITIAL_WINDOW_SIZE: u16 = 0x4;
const SETTINGS_MAX_FRAME_SIZE: u16 = 0x5;

const INITIAL_WINDOW_SIZE: i64 = 65_535;
const DEFAULT_MAX_FRAME_SIZE: usize = 16_384;
const RECV_WINDOW_BOOST: u32 = 16 * 1024 * 1024;
const RECV_WINDOW_REPLENISH_THRESHOLD: u32 = 64 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_DYNAMIC_TABLE_LIMIT: usize = 4096;

/// gRPC status trailer extracted from a response.
pub(crate) struct GrpcStatus {
    pub(crate) code: i32,
    pub(crate) message: String,
}

/// Completed unary or client-streaming gRPC response.
pub(crate) struct GrpcResponse {
    pub(crate) status: i32,
    pub(crate) message: String,
    pub(crate) body: Vec<u8>,
}

/// Connection pool enforcing `max_concurrency_per_connection = 1` over cleartext `h2c`.
pub(crate) struct H2cPool {
    authority: String,
    addr: String,
    idle: Mutex<Vec<H2cConnection>>,
}

impl H2cPool {
    pub(crate) fn new(authority: String, addr: String) -> Self {
        Self {
            authority,
            addr,
            idle: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn unary(&self, path: &str, request: &[u8]) -> Result<GrpcResponse> {
        let mut resp_body = Vec::new();
        let status = self.with_connection(|conn| {
            conn.run_rpc(path, &[request.to_vec()], |msg| {
                resp_body.extend_from_slice(msg);
                Ok(())
            })
        })?;
        Ok(GrpcResponse {
            status: status.code,
            message: status.message,
            body: resp_body,
        })
    }

    pub(crate) fn server_stream_each(
        &self,
        path: &str,
        request: &[u8],
        mut on_msg: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<GrpcStatus> {
        self.with_connection(|conn| conn.run_rpc(path, &[request.to_vec()], &mut on_msg))
    }

    pub(crate) fn client_stream_fn(
        &self,
        path: &str,
        mut next_msg: impl FnMut() -> Result<Option<Vec<u8>>>,
    ) -> Result<GrpcResponse> {
        let mut resp_body = Vec::new();
        let status = self.with_connection(|conn| {
            conn.run_client_stream(path, &mut next_msg, |msg| {
                resp_body.extend_from_slice(msg);
                Ok(())
            })
        })?;
        Ok(GrpcResponse {
            status: status.code,
            message: status.message,
            body: resp_body,
        })
    }

    fn with_connection<T>(&self, mut op: impl FnMut(&mut H2cConnection) -> Result<T>) -> Result<T> {
        let reused = self.idle.lock().pop();
        let mut conn = match reused {
            Some(existing) => existing,
            None => H2cConnection::connect(&self.addr, &self.authority)?,
        };
        let was_reused = reused_flag(conn.next_stream_id);
        match op(&mut conn) {
            Ok(value) => {
                if !conn.closed {
                    self.idle.lock().push(conn);
                }
                Ok(value)
            }
            Err(_) if was_reused => {
                let mut fresh = H2cConnection::connect(&self.addr, &self.authority)?;
                let value = op(&mut fresh)?;
                if !fresh.closed {
                    self.idle.lock().push(fresh);
                }
                Ok(value)
            }
            Err(err) => Err(err),
        }
    }
}

fn reused_flag(next_stream_id: u32) -> bool {
    next_stream_id > 1
}

struct Frame {
    frame_type: u8,
    flags: u8,
    stream_id: u32,
    payload: Vec<u8>,
}

struct H2cConnection {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    authority: String,
    next_stream_id: u32,
    conn_send_window: i64,
    peer_initial_window: i64,
    peer_max_frame_size: usize,
    dynamic_table: VecDeque<(String, String)>,
    dynamic_table_bytes: usize,
    dynamic_table_limit: usize,
    closed: bool,
}

impl H2cConnection {
    fn connect(addr: &str, authority: &str) -> Result<Self> {
        let sock_addr = addr
            .to_socket_addrs()
            .with_context(|| format!("resolve REAPI address '{addr}'"))?
            .next()
            .ok_or_else(|| anyhow!("no socket address found for '{addr}'"))?;
        let stream = TcpStream::connect_timeout(&sock_addr, IO_TIMEOUT)
            .with_context(|| format!("connect REAPI '{addr}'"))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        let writer = stream.try_clone()?;
        let mut conn = Self {
            reader: BufReader::new(stream),
            writer,
            authority: authority.to_string(),
            next_stream_id: 1,
            conn_send_window: INITIAL_WINDOW_SIZE,
            peer_initial_window: INITIAL_WINDOW_SIZE,
            peer_max_frame_size: DEFAULT_MAX_FRAME_SIZE,
            dynamic_table: VecDeque::new(),
            dynamic_table_bytes: 0,
            dynamic_table_limit: DEFAULT_DYNAMIC_TABLE_LIMIT,
            closed: false,
        };
        conn.writer.write_all(H2_PREFACE)?;
        conn.write_frame(FRAME_SETTINGS, 0, 0, &[])?;
        conn.send_window_update(0, RECV_WINDOW_BOOST)?;
        conn.writer.flush()?;
        Ok(conn)
    }

    fn run_rpc(
        &mut self,
        path: &str,
        messages: &[Vec<u8>],
        mut on_msg: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<GrpcStatus> {
        let mut idx = 0usize;
        self.run_client_stream(
            path,
            || {
                let item = messages.get(idx).cloned();
                idx += 1;
                Ok(item)
            },
            &mut on_msg,
        )
    }

    fn run_client_stream(
        &mut self,
        path: &str,
        mut next_msg: impl FnMut() -> Result<Option<Vec<u8>>>,
        mut on_msg: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<GrpcStatus> {
        let stream_id = self.next_stream_id;
        self.next_stream_id += 2;
        let headers = encode_request_headers(&self.authority, path);
        self.write_frame(FRAME_HEADERS, FLAG_END_HEADERS, stream_id, &headers)?;
        self.writer.flush()?;
        let mut stream_send_window = self.peer_initial_window;
        while let Some(msg) = next_msg()? {
            let framed = frame_grpc_message(&msg);
            self.send_data_frames(stream_id, &framed, false, &mut stream_send_window)?;
        }
        self.write_frame(FRAME_DATA, FLAG_END_STREAM, stream_id, &[])?;
        self.writer.flush()?;
        self.read_response_stream(stream_id, &mut on_msg)
    }

    fn send_data_frames(
        &mut self,
        stream_id: u32,
        data: &[u8],
        end_stream: bool,
        stream_send_window: &mut i64,
    ) -> Result<()> {
        let mut offset = 0usize;
        while offset < data.len() {
            while self.conn_send_window <= 0 || *stream_send_window <= 0 {
                self.process_control_frame(Some((stream_id, stream_send_window)))?;
            }
            let budget = self
                .peer_max_frame_size
                .min(self.conn_send_window as usize)
                .min(*stream_send_window as usize);
            let end = (offset + budget).min(data.len());
            let flags = if end_stream && end == data.len() {
                FLAG_END_STREAM
            } else {
                0
            };
            self.write_frame(FRAME_DATA, flags, stream_id, &data[offset..end])?;
            let sent = (end - offset) as i64;
            self.conn_send_window -= sent;
            *stream_send_window -= sent;
            offset = end;
        }
        self.writer.flush()?;
        Ok(())
    }

    fn read_response_stream(
        &mut self,
        stream_id: u32,
        on_msg: &mut impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<GrpcStatus> {
        let mut data_buf = Vec::new();
        let mut http_status: Option<u16> = None;
        let mut grpc_status: Option<i32> = None;
        let mut grpc_message = String::new();
        let mut unacked_conn = 0u32;
        let mut unacked_stream = 0u32;
        loop {
            let frame = self.read_frame()?;
            match frame.frame_type {
                FRAME_SETTINGS => self.handle_settings(&frame, None)?,
                FRAME_PING => self.handle_ping(&frame)?,
                FRAME_WINDOW_UPDATE => self.handle_window_update(&frame, None)?,
                FRAME_GOAWAY => {
                    self.closed = true;
                    bail!("REAPI server sent GOAWAY");
                }
                FRAME_RST_STREAM if frame.stream_id == stream_id => {
                    bail!("REAPI stream {stream_id} reset by server");
                }
                FRAME_HEADERS if frame.stream_id == stream_id => {
                    let block =
                        self.read_header_block(frame.stream_id, frame.flags, frame.payload)?;
                    let headers = self.decode_headers(&block)?;
                    for (name, value) in headers {
                        match name.as_str() {
                            ":status" => http_status = value.parse().ok(),
                            "grpc-status" => grpc_status = value.parse().ok(),
                            "grpc-message" => grpc_message = percent_decode(&value),
                            _ => {}
                        }
                    }
                    if (frame.flags & FLAG_END_STREAM) != 0 {
                        break;
                    }
                }
                FRAME_DATA if frame.stream_id == stream_id => {
                    let chunk = strip_padding(frame.flags, &frame.payload)?;
                    data_buf.extend_from_slice(chunk);
                    let raw_len = frame.payload.len() as u32;
                    unacked_conn += raw_len;
                    unacked_stream += raw_len;
                    if unacked_conn >= RECV_WINDOW_REPLENISH_THRESHOLD {
                        self.send_window_update(0, unacked_conn)?;
                        unacked_conn = 0;
                    }
                    if unacked_stream >= RECV_WINDOW_REPLENISH_THRESHOLD {
                        self.send_window_update(stream_id, unacked_stream)?;
                        unacked_stream = 0;
                    }
                    self.writer.flush()?;
                    drain_grpc_messages(&mut data_buf, on_msg)?;
                    if (frame.flags & FLAG_END_STREAM) != 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        drain_grpc_messages(&mut data_buf, on_msg)?;
        let code = grpc_status.unwrap_or_else(|| if http_status == Some(200) { 0 } else { 2 });
        if http_status.is_some_and(|status| status != 200) && grpc_status.is_none() {
            bail!("REAPI HTTP/2 status {}", http_status.unwrap_or(0));
        }
        Ok(GrpcStatus {
            code,
            message: grpc_message,
        })
    }

    fn process_control_frame(&mut self, stream_window: Option<(u32, &mut i64)>) -> Result<()> {
        let frame = self.read_frame()?;
        match frame.frame_type {
            FRAME_SETTINGS => self.handle_settings(&frame, stream_window)?,
            FRAME_PING => self.handle_ping(&frame)?,
            FRAME_WINDOW_UPDATE => self.handle_window_update(&frame, stream_window)?,
            FRAME_GOAWAY => {
                self.closed = true;
                bail!("REAPI server sent GOAWAY while uploading");
            }
            FRAME_RST_STREAM => {
                if let Some((target_id, _)) = stream_window
                    && frame.stream_id == target_id
                {
                    bail!("REAPI stream {target_id} reset by server");
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_settings(
        &mut self,
        frame: &Frame,
        mut stream_window: Option<(u32, &mut i64)>,
    ) -> Result<()> {
        if (frame.flags & FLAG_ACK) != 0 {
            return Ok(());
        }
        let mut cursor = 0usize;
        while cursor + 6 <= frame.payload.len() {
            let id = u16::from_be_bytes([frame.payload[cursor], frame.payload[cursor + 1]]);
            let value = u32::from_be_bytes([
                frame.payload[cursor + 2],
                frame.payload[cursor + 3],
                frame.payload[cursor + 4],
                frame.payload[cursor + 5],
            ]);
            cursor += 6;
            match id {
                SETTINGS_INITIAL_WINDOW_SIZE => {
                    let delta = value as i64 - self.peer_initial_window;
                    self.peer_initial_window = value as i64;
                    if let Some((_, window)) = stream_window.as_mut() {
                        **window += delta;
                    }
                }
                SETTINGS_MAX_FRAME_SIZE if (16_384..=16_777_215).contains(&value) => {
                    self.peer_max_frame_size = value as usize;
                }
                _ => {}
            }
        }
        self.write_frame(FRAME_SETTINGS, FLAG_ACK, 0, &[])?;
        self.writer.flush()?;
        Ok(())
    }

    fn handle_ping(&mut self, frame: &Frame) -> Result<()> {
        if (frame.flags & FLAG_ACK) != 0 {
            return Ok(());
        }
        if frame.payload.len() == 8 {
            self.write_frame(FRAME_PING, FLAG_ACK, 0, &frame.payload)?;
            self.writer.flush()?;
        }
        Ok(())
    }

    fn handle_window_update(
        &mut self,
        frame: &Frame,
        stream_window: Option<(u32, &mut i64)>,
    ) -> Result<()> {
        if frame.payload.len() != 4 {
            return Ok(());
        }
        let inc = (u32::from_be_bytes([
            frame.payload[0],
            frame.payload[1],
            frame.payload[2],
            frame.payload[3],
        ]) & 0x7fff_ffff) as i64;
        if frame.stream_id == 0 {
            self.conn_send_window += inc;
            return Ok(());
        }
        if let Some((target_id, window)) = stream_window
            && frame.stream_id == target_id
        {
            *window += inc;
        }
        Ok(())
    }

    fn read_header_block(
        &mut self,
        stream_id: u32,
        flags: u8,
        initial: Vec<u8>,
    ) -> Result<Vec<u8>> {
        let mut block = strip_header_framing(flags, &initial)?.to_vec();
        if (flags & FLAG_END_HEADERS) != 0 {
            return Ok(block);
        }
        loop {
            let cont = self.read_frame()?;
            if cont.frame_type != FRAME_CONTINUATION || cont.stream_id != stream_id {
                bail!("expected HTTP/2 CONTINUATION frame for stream {stream_id}");
            }
            block.extend_from_slice(&cont.payload);
            if (cont.flags & FLAG_END_HEADERS) != 0 {
                return Ok(block);
            }
        }
    }

    fn send_window_update(&mut self, stream_id: u32, increment: u32) -> Result<()> {
        self.write_frame(FRAME_WINDOW_UPDATE, 0, stream_id, &increment.to_be_bytes())
    }

    fn write_frame(
        &mut self,
        frame_type: u8,
        flags: u8,
        stream_id: u32,
        payload: &[u8],
    ) -> Result<()> {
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
        self.writer.write_all(&header)?;
        self.writer.write_all(payload)?;
        Ok(())
    }

    fn read_frame(&mut self) -> Result<Frame> {
        let mut header = [0u8; 9];
        self.reader
            .read_exact(&mut header)
            .context("read HTTP/2 frame header")?;
        let len = ((header[0] as usize) << 16) | ((header[1] as usize) << 8) | header[2] as usize;
        let frame_type = header[3];
        let flags = header[4];
        let stream_id =
            u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & 0x7fff_ffff;
        let mut payload = vec![0u8; len];
        if len > 0 {
            self.reader
                .read_exact(&mut payload)
                .context("read HTTP/2 frame payload")?;
        }
        Ok(Frame {
            frame_type,
            flags,
            stream_id,
            payload,
        })
    }

    fn decode_headers(&mut self, block: &[u8]) -> Result<Vec<(String, String)>> {
        let mut pos = 0usize;
        let mut headers = Vec::new();
        while pos < block.len() {
            let first = block[pos];
            if (first & 0x80) != 0 {
                let index = decode_hpack_int(block, &mut pos, 7)?;
                if let Some(pair) = self.lookup_index(index) {
                    headers.push(pair);
                }
                continue;
            }
            if (first & 0x40) != 0 {
                let name_idx = decode_hpack_int(block, &mut pos, 6)?;
                let name = if name_idx == 0 {
                    decode_hpack_string(block, &mut pos)?
                } else {
                    self.lookup_index(name_idx)
                        .map(|(n, _)| n)
                        .unwrap_or_default()
                };
                let value = decode_hpack_string(block, &mut pos)?;
                self.push_dynamic(name.clone(), value.clone());
                headers.push((name, value));
                continue;
            }
            if (first & 0x20) != 0 {
                let new_limit = decode_hpack_int(block, &mut pos, 5)?;
                self.dynamic_table_limit = new_limit;
                self.evict_dynamic();
                continue;
            }
            let name_idx = decode_hpack_int(block, &mut pos, 4)?;
            let name = if name_idx == 0 {
                decode_hpack_string(block, &mut pos)?
            } else {
                self.lookup_index(name_idx)
                    .map(|(n, _)| n)
                    .unwrap_or_default()
            };
            let value = decode_hpack_string(block, &mut pos)?;
            headers.push((name, value));
        }
        Ok(headers)
    }

    fn lookup_index(&self, index: usize) -> Option<(String, String)> {
        if index == 0 {
            return None;
        }
        if let Some((name, val)) = static_header(index) {
            return Some((name.to_string(), val.to_string()));
        }
        self.dynamic_table.get(index.checked_sub(62)?).cloned()
    }

    fn push_dynamic(&mut self, name: String, value: String) {
        self.dynamic_table_bytes += name.len() + value.len() + 32;
        self.dynamic_table.push_front((name, value));
        self.evict_dynamic();
    }

    fn evict_dynamic(&mut self) {
        while self.dynamic_table_bytes > self.dynamic_table_limit {
            let Some((name, value)) = self.dynamic_table.pop_back() else {
                self.dynamic_table_bytes = 0;
                return;
            };
            self.dynamic_table_bytes -= name.len() + value.len() + 32;
        }
    }
}

fn encode_request_headers(authority: &str, path: &str) -> Vec<u8> {
    let mut out = Vec::new();
    encode_literal_header(&mut out, ":method", "POST");
    encode_literal_header(&mut out, ":scheme", "http");
    encode_literal_header(&mut out, ":path", path);
    encode_literal_header(&mut out, ":authority", authority);
    encode_literal_header(&mut out, "content-type", "application/grpc");
    encode_literal_header(&mut out, "te", "trailers");
    out
}

fn encode_literal_header(out: &mut Vec<u8>, name: &str, value: &str) {
    out.push(0x00);
    encode_hpack_string(out, name);
    encode_hpack_string(out, value);
}

fn encode_hpack_string(out: &mut Vec<u8>, value: &str) {
    let bytes = value.as_bytes();
    encode_hpack_int(out, 0x00, 7, bytes.len());
    out.extend_from_slice(bytes);
}

fn encode_hpack_int(out: &mut Vec<u8>, prefix_bits: u8, bits: u8, mut value: usize) {
    let max_prefix = (1usize << bits) - 1;
    if value < max_prefix {
        out.push(prefix_bits | value as u8);
        return;
    }
    out.push(prefix_bits | max_prefix as u8);
    value -= max_prefix;
    while value >= 128 {
        out.push(((value & 0x7f) as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn decode_hpack_int(bytes: &[u8], pos: &mut usize, bits: u8) -> Result<usize> {
    let Some(&first) = bytes.get(*pos) else {
        bail!("truncated HPACK integer");
    };
    *pos += 1;
    let mask = (1usize << bits) - 1;
    let mut value = (first as usize) & mask;
    if value < mask {
        return Ok(value);
    }
    let mut shift = 0u32;
    loop {
        let Some(&next) = bytes.get(*pos) else {
            bail!("truncated HPACK integer continuation");
        };
        *pos += 1;
        value += ((next & 0x7f) as usize) << shift;
        if (next & 0x80) == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

fn decode_hpack_string(bytes: &[u8], pos: &mut usize) -> Result<String> {
    let Some(&first) = bytes.get(*pos) else {
        bail!("truncated HPACK string length");
    };
    let huffman = (first & 0x80) != 0;
    let len = decode_hpack_int(bytes, pos, 7)?;
    let end = pos
        .checked_add(len)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| anyhow!("truncated HPACK string payload"))?;
    let slice = &bytes[*pos..end];
    *pos = end;
    if huffman {
        bail!("HPACK Huffman-encoded header strings are not supported in minimal h2c client");
    }
    String::from_utf8(slice.to_vec()).context("non-UTF-8 HPACK header string")
}

fn static_header(index: usize) -> Option<(&'static str, &'static str)> {
    match index {
        1 => Some((":authority", "")),
        2 => Some((":method", "GET")),
        3 => Some((":method", "POST")),
        4 => Some((":path", "/")),
        6 => Some((":scheme", "http")),
        7 => Some((":scheme", "https")),
        8 => Some((":status", "200")),
        9 => Some((":status", "204")),
        10 => Some((":status", "206")),
        11 => Some((":status", "304")),
        12 => Some((":status", "400")),
        13 => Some((":status", "404")),
        14 => Some((":status", "500")),
        31 => Some(("content-type", "")),
        58 => Some(("user-agent", "")),
        _ => None,
    }
}

fn strip_padding(flags: u8, payload: &[u8]) -> Result<&[u8]> {
    if (flags & FLAG_PADDED) == 0 {
        return Ok(payload);
    }
    let Some((&pad_len, rest)) = payload.split_first() else {
        bail!("truncated padded HTTP/2 frame");
    };
    let end = rest
        .len()
        .checked_sub(pad_len as usize)
        .ok_or_else(|| anyhow!("invalid HTTP/2 padding length"))?;
    Ok(&rest[..end])
}

fn strip_header_framing(flags: u8, payload: &[u8]) -> Result<&[u8]> {
    let mut slice = strip_padding(flags, payload)?;
    if (flags & FLAG_PRIORITY) != 0 {
        if slice.len() < 5 {
            bail!("truncated HTTP/2 HEADERS priority prefix");
        }
        slice = &slice[5..];
    }
    Ok(slice)
}

fn frame_grpc_message(msg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + msg.len());
    out.push(0);
    out.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    out.extend_from_slice(msg);
    out
}

fn drain_grpc_messages(
    buf: &mut Vec<u8>,
    on_msg: &mut impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut offset = 0usize;
    while buf.len() - offset >= 5 {
        let compressed = buf[offset];
        if compressed != 0 {
            bail!("compressed gRPC frames are not supported");
        }
        let msg_len = u32::from_be_bytes([
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
            buf[offset + 4],
        ]) as usize;
        if buf.len() - offset < 5 + msg_len {
            break;
        }
        on_msg(&buf[offset + 5..offset + 5 + msg_len])?;
        offset += 5 + msg_len;
    }
    if offset > 0 {
        buf.drain(0..offset);
    }
    Ok(())
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[idx + 1..idx + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            idx += 3;
            continue;
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

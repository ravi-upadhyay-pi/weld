use std::borrow::Cow;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::net::ToSocketAddrs;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use parking_lot::Condvar;
use parking_lot::Mutex;

use crate::cache::hpack::HpackDecoder;
use crate::cache::hpack::encode_request_headers;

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
const LOCAL_INITIAL_WINDOW_SIZE: u32 = 4 * 1024 * 1024;
const CONN_WINDOW_BOOST: u32 = LOCAL_INITIAL_WINDOW_SIZE - INITIAL_WINDOW_SIZE as u32;
const RECV_WINDOW_REPLENISH_THRESHOLD: u32 = LOCAL_INITIAL_WINDOW_SIZE / 2;
const DEFAULT_MAX_FRAME_SIZE: usize = 16_384;
const DEFAULT_MAX_CONNECTIONS: usize = 48;
const IO_TIMEOUT: Duration = Duration::from_secs(120);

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

/// Connection pool enforcing `max_concurrency_per_connection = 1` and a global cap over cleartext `h2c`.
pub(crate) struct H2cPool {
    authority: String,
    addr: String,
    max_connections: usize,
    in_use: Mutex<usize>,
    permit_available: Condvar,
    idle: Mutex<Vec<H2cConnection>>,
}

impl H2cPool {
    pub(crate) fn new(authority: String, addr: String) -> Self {
        Self::with_max_connections(authority, addr, DEFAULT_MAX_CONNECTIONS)
    }

    pub(crate) fn with_max_connections(
        authority: String,
        addr: String,
        max_connections: usize,
    ) -> Self {
        Self {
            authority,
            addr,
            max_connections: max_connections.max(1),
            in_use: Mutex::new(0),
            permit_available: Condvar::new(),
            idle: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn unary(&self, path: &str, request: &[u8]) -> Result<GrpcResponse> {
        self.collect_response(
            || Ok(()),
            |conn, on_msg| conn.run_single(path, request, on_msg),
        )
    }

    pub(crate) fn server_stream_fn(
        &self,
        path: &str,
        request: &[u8],
        reset: impl FnMut() -> Result<()>,
        mut on_msg: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<GrpcStatus> {
        self.with_connection(reset, |conn| conn.run_single(path, request, &mut on_msg))
    }

    pub(crate) fn client_stream_fn(
        &self,
        path: &str,
        reset: impl FnMut() -> Result<()>,
        mut next_msg: impl FnMut() -> Result<Option<Vec<u8>>>,
    ) -> Result<GrpcResponse> {
        self.collect_response(reset, |conn, on_msg| {
            conn.run_client_stream(path, || Ok(next_msg()?.map(Cow::Owned)), on_msg)
        })
    }

    fn collect_response(
        &self,
        reset: impl FnMut() -> Result<()>,
        mut run: impl FnMut(
            &mut H2cConnection,
            &mut dyn FnMut(&[u8]) -> Result<()>,
        ) -> Result<GrpcStatus>,
    ) -> Result<GrpcResponse> {
        let (status, body) = self.with_connection(reset, |conn| {
            let mut resp_body = Vec::new();
            let status = run(conn, &mut |msg| {
                resp_body.extend_from_slice(msg);
                Ok(())
            })?;
            Ok((status, resp_body))
        })?;
        Ok(GrpcResponse {
            status: status.code,
            message: status.message,
            body,
        })
    }

    fn acquire_permit(&self) -> ConnectionPermit<'_> {
        let mut active = self.in_use.lock();
        while *active >= self.max_connections {
            self.permit_available.wait(&mut active);
        }
        *active += 1;
        ConnectionPermit { pool: self }
    }

    fn with_connection<T>(
        &self,
        mut reset: impl FnMut() -> Result<()>,
        mut op: impl FnMut(&mut H2cConnection) -> Result<T>,
    ) -> Result<T> {
        let _permit = self.acquire_permit();
        let mut conn = match self.idle.lock().pop() {
            Some(existing) => existing,
            None => H2cConnection::connect(&self.addr, &self.authority)?,
        };
        let was_reused = conn.next_stream_id > 1;
        let result = match op(&mut conn) {
            Ok(value) => Ok(value),
            Err(_) if was_reused => {
                reset()?;
                conn = H2cConnection::connect(&self.addr, &self.authority)?;
                op(&mut conn)
            }
            Err(err) => Err(err),
        };
        if result.is_ok() && !conn.closed {
            self.idle.lock().push(conn);
        }
        result
    }
}

struct ConnectionPermit<'a> {
    pool: &'a H2cPool,
}

impl Drop for ConnectionPermit<'_> {
    fn drop(&mut self) {
        let mut active = self.pool.in_use.lock();
        *active = active.saturating_sub(1);
        self.pool.permit_available.notify_one();
    }
}

struct Frame {
    frame_type: u8,
    flags: u8,
    stream_id: u32,
    payload: Vec<u8>,
}

struct StreamState {
    stream_id: u32,
    send_window: i64,
    unacked_stream: u32,
    data_buf: Vec<u8>,
    http_status: Option<u16>,
    grpc_status: Option<i32>,
    grpc_message: String,
    ended: bool,
}

impl StreamState {
    fn new(stream_id: u32, send_window: i64) -> Self {
        Self {
            stream_id,
            send_window,
            unacked_stream: 0,
            data_buf: Vec::new(),
            http_status: None,
            grpc_status: None,
            grpc_message: String::new(),
            ended: false,
        }
    }
}

struct H2cConnection {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    authority: String,
    next_stream_id: u32,
    conn_send_window: i64,
    peer_initial_window: i64,
    peer_max_frame_size: usize,
    unacked_conn: u32,
    hpack: HpackDecoder,
    closed: bool,
}

impl H2cConnection {
    fn connect(addr: &str, authority: &str) -> Result<Self> {
        let stream = connect_first_addr(addr)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        let writer = stream.try_clone()?;
        let mut conn = Self {
            reader: BufReader::new(stream),
            writer: BufWriter::new(writer),
            authority: authority.to_string(),
            next_stream_id: 1,
            conn_send_window: INITIAL_WINDOW_SIZE,
            peer_initial_window: INITIAL_WINDOW_SIZE,
            peer_max_frame_size: DEFAULT_MAX_FRAME_SIZE,
            unacked_conn: 0,
            hpack: HpackDecoder::default(),
            closed: false,
        };
        let mut settings_payload = [0u8; 6];
        settings_payload[..2].copy_from_slice(&SETTINGS_INITIAL_WINDOW_SIZE.to_be_bytes());
        settings_payload[2..6].copy_from_slice(&LOCAL_INITIAL_WINDOW_SIZE.to_be_bytes());
        conn.writer.write_all(H2_PREFACE)?;
        conn.write_frame(FRAME_SETTINGS, 0, 0, &settings_payload)?;
        conn.send_window_update(0, CONN_WINDOW_BOOST)?;
        conn.writer.flush()?;
        conn.read_opening_settings()?;
        Ok(conn)
    }

    fn read_opening_settings(&mut self) -> Result<()> {
        loop {
            let frame = self.read_frame()?;
            if frame.frame_type == FRAME_SETTINGS && (frame.flags & FLAG_ACK) == 0 {
                return self.handle_settings(&frame, None);
            }
            self.handle_connection_frame(
                &frame,
                None,
                "REAPI server sent GOAWAY during handshake",
            )?;
        }
    }

    fn run_single(
        &mut self,
        path: &str,
        request: &[u8],
        on_msg: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<GrpcStatus> {
        let mut sent = false;
        self.run_client_stream(
            path,
            || {
                if sent {
                    return Ok(None);
                }
                sent = true;
                Ok(Some(Cow::Borrowed(request)))
            },
            on_msg,
        )
    }

    fn run_client_stream<'a>(
        &mut self,
        path: &str,
        mut next_msg: impl FnMut() -> Result<Option<Cow<'a, [u8]>>>,
        mut on_msg: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<GrpcStatus> {
        let result = self.run_client_stream_inner(path, &mut next_msg, &mut on_msg);
        if result.is_err() {
            self.closed = true;
        }
        result
    }

    fn run_client_stream_inner<'a>(
        &mut self,
        path: &str,
        next_msg: &mut impl FnMut() -> Result<Option<Cow<'a, [u8]>>>,
        on_msg: &mut impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<GrpcStatus> {
        let stream_id = self.next_stream_id;
        self.next_stream_id += 2;
        let headers = encode_request_headers(&self.authority, path);
        self.write_frame(FRAME_HEADERS, FLAG_END_HEADERS, stream_id, &headers)?;
        let mut stream = StreamState::new(stream_id, self.peer_initial_window);
        let mut client_ended = false;
        let mut pending = next_msg()?;
        if pending.is_none() {
            self.write_frame(FRAME_DATA, FLAG_END_STREAM, stream_id, &[])?;
            self.writer.flush()?;
            client_ended = true;
        }
        // Peek one message ahead so the final DATA frame carries END_STREAM directly.
        while let Some(msg) = pending.take() {
            let next = next_msg()?;
            let is_last = next.is_none();
            client_ended |= self.send_data_frames(&mut stream, &msg, is_last, on_msg)?;
            if stream.ended {
                break;
            }
            pending = next;
        }
        while !stream.ended {
            let frame = self.read_frame()?;
            self.handle_stream_frame(frame, &mut stream, on_msg)?;
        }
        if stream.ended && !client_ended {
            self.closed = true;
        }
        finalize_stream(&mut stream, on_msg)
    }

    fn send_data_frames(
        &mut self,
        stream: &mut StreamState,
        msg: &[u8],
        end_stream: bool,
        on_msg: &mut impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<bool> {
        let len_bytes = (msg.len() as u32).to_be_bytes();
        let prefix = [0, len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]];
        let total = prefix.len() + msg.len();
        let mut offset = 0usize;
        let mut sent_end = false;
        while offset < total {
            if self.conn_send_window <= 0 || stream.send_window <= 0 {
                // Flush buffered HEADERS/DATA before blocking on peer WINDOW_UPDATE.
                self.writer.flush()?;
            }
            while self.conn_send_window <= 0 || stream.send_window <= 0 {
                let frame = self.read_frame()?;
                self.handle_stream_frame(frame, stream, on_msg)?;
                if stream.ended {
                    return Ok(sent_end);
                }
            }
            let budget = self
                .peer_max_frame_size
                .min(self.conn_send_window as usize)
                .min(stream.send_window as usize);
            let end = (offset + budget).min(total);
            let is_final = end_stream && end == total;
            let flags = if is_final { FLAG_END_STREAM } else { 0 };
            let head = if offset < prefix.len() {
                &prefix[offset..end.min(prefix.len())]
            } else {
                &[]
            };
            let body_start = offset.saturating_sub(prefix.len());
            let body_end = end.saturating_sub(prefix.len());
            self.write_frame_parts(
                FRAME_DATA,
                flags,
                stream.stream_id,
                head,
                &msg[body_start..body_end],
            )?;
            sent_end |= is_final;
            let sent = (end - offset) as i64;
            self.conn_send_window -= sent;
            stream.send_window -= sent;
            offset = end;
        }
        self.writer.flush()?;
        Ok(sent_end)
    }

    fn handle_connection_frame(
        &mut self,
        frame: &Frame,
        stream: Option<&mut StreamState>,
        goaway_message: &str,
    ) -> Result<bool> {
        match frame.frame_type {
            FRAME_SETTINGS => self.handle_settings(frame, stream)?,
            FRAME_PING => self.handle_ping(frame)?,
            FRAME_WINDOW_UPDATE => self.handle_window_update(frame, stream)?,
            FRAME_GOAWAY => {
                self.closed = true;
                bail!("{goaway_message}");
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn handle_stream_frame(
        &mut self,
        frame: Frame,
        stream: &mut StreamState,
        on_msg: &mut impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        if self.handle_connection_frame(&frame, Some(stream), "REAPI server sent GOAWAY")? {
            return Ok(());
        }
        match frame.frame_type {
            FRAME_RST_STREAM if frame.stream_id == stream.stream_id => {
                bail!("REAPI stream {} reset by server", stream.stream_id);
            }
            FRAME_HEADERS if frame.stream_id == stream.stream_id => {
                self.handle_headers_frame(frame, stream)?;
            }
            FRAME_DATA if frame.stream_id == stream.stream_id => {
                self.handle_data_frame(frame, stream, on_msg)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_headers_frame(&mut self, frame: Frame, stream: &mut StreamState) -> Result<()> {
        let block = self.read_header_block(frame.stream_id, frame.flags, frame.payload)?;
        for (name, value) in self.hpack.decode_headers(&block)? {
            match name.as_str() {
                ":status" => stream.http_status = value.parse().ok(),
                "grpc-status" => stream.grpc_status = value.parse().ok(),
                "grpc-message" => stream.grpc_message = percent_decode(&value),
                _ => {}
            }
        }
        if (frame.flags & FLAG_END_STREAM) != 0 {
            stream.ended = true;
        }
        Ok(())
    }

    fn handle_data_frame(
        &mut self,
        frame: Frame,
        stream: &mut StreamState,
        on_msg: &mut impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let chunk = strip_padding(frame.flags, &frame.payload)?;
        stream.data_buf.extend_from_slice(chunk);
        let raw_len = frame.payload.len() as u32;
        self.unacked_conn = self.unacked_conn.saturating_add(raw_len);
        stream.unacked_stream = stream.unacked_stream.saturating_add(raw_len);
        let ended = (frame.flags & FLAG_END_STREAM) != 0;
        let mut flushed = false;
        if self.unacked_conn >= RECV_WINDOW_REPLENISH_THRESHOLD {
            self.send_window_update(0, self.unacked_conn)?;
            self.unacked_conn = 0;
            flushed = true;
        }
        if !ended && stream.unacked_stream >= RECV_WINDOW_REPLENISH_THRESHOLD {
            self.send_window_update(stream.stream_id, stream.unacked_stream)?;
            stream.unacked_stream = 0;
            flushed = true;
        }
        if flushed {
            self.writer.flush()?;
        }
        drain_grpc_messages(&mut stream.data_buf, on_msg)?;
        if ended {
            stream.ended = true;
        }
        Ok(())
    }

    fn handle_settings(
        &mut self,
        frame: &Frame,
        mut stream: Option<&mut StreamState>,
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
                    if let Some(active) = stream.as_mut() {
                        active.send_window += delta;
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
        stream: Option<&mut StreamState>,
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
        if let Some(active) = stream
            && frame.stream_id == active.stream_id
        {
            active.send_window += inc;
        }
        Ok(())
    }

    fn read_header_block(
        &mut self,
        stream_id: u32,
        flags: u8,
        initial: Vec<u8>,
    ) -> Result<Vec<u8>> {
        let mut block = if (flags & (FLAG_PADDED | FLAG_PRIORITY)) == 0 {
            initial
        } else {
            strip_header_framing(flags, &initial)?.to_vec()
        };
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
        self.write_frame_parts(frame_type, flags, stream_id, payload, &[])
    }

    fn write_frame_parts(
        &mut self,
        frame_type: u8,
        flags: u8,
        stream_id: u32,
        head: &[u8],
        tail: &[u8],
    ) -> Result<()> {
        let len = head.len() + tail.len();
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
        self.writer.write_all(head)?;
        self.writer.write_all(tail)?;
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
}

fn connect_first_addr(addr: &str) -> Result<TcpStream> {
    let addrs = addr
        .to_socket_addrs()
        .with_context(|| format!("resolve REAPI address '{addr}'"))?;
    let mut last_err = None;
    for sock_addr in addrs {
        match TcpStream::connect_timeout(&sock_addr, IO_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    match last_err {
        Some(err) => Err(err).with_context(|| format!("connect REAPI '{addr}'")),
        None => Err(anyhow!("no socket address found for '{addr}'")),
    }
}

fn finalize_stream(
    stream: &mut StreamState,
    on_msg: &mut impl FnMut(&[u8]) -> Result<()>,
) -> Result<GrpcStatus> {
    drain_grpc_messages(&mut stream.data_buf, on_msg)?;
    if !stream.data_buf.is_empty() {
        bail!(
            "truncated gRPC frame at stream end ({} trailing bytes)",
            stream.data_buf.len()
        );
    }
    if let Some(status) = stream.http_status
        && status != 200
        && stream.grpc_status.is_none()
    {
        bail!("REAPI HTTP/2 status {status}");
    }
    let code = stream
        .grpc_status
        .ok_or_else(|| anyhow!("REAPI response missing grpc-status trailer"))?;
    Ok(GrpcStatus {
        code,
        message: stream.grpc_message.clone(),
    })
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

/// Percent-decodes a gRPC `grpc-message` trailer value.
pub(crate) fn percent_decode(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_owned();
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let Some(high) = hex_nibble(bytes[idx + 1])
            && let Some(low) = hex_nibble(bytes[idx + 2])
        {
            out.push((high << 4) | low);
            idx += 3;
            continue;
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    String::from_utf8(out)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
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
        if buf.len() - offset - 5 < msg_len {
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

use std::collections::VecDeque;
use std::sync::OnceLock;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

const DEFAULT_DYNAMIC_TABLE_LIMIT: usize = 4096;
const HUFFMAN_EOS: u16 = 256;
const TRIE_EMPTY: u16 = u16::MAX;
const TRIE_SYM_FLAG: u16 = 0x8000;

/// Full 61-entry RFC 7541 Appendix A static header table (1-indexed via `index - 1`).
const STATIC_TABLE: [(&str, &str); 61] = [
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

/// Verbatim RFC 7541 Appendix B Huffman codes `(codeword, bit_length)` for bytes 0..=255 and EOS.
const HUFFMAN_CODES: [(u32, u8); 257] = [
    (0x1ff8, 13),
    (0x7fffd8, 23),
    (0xfffffe2, 28),
    (0xfffffe3, 28),
    (0xfffffe4, 28),
    (0xfffffe5, 28),
    (0xfffffe6, 28),
    (0xfffffe7, 28),
    (0xfffffe8, 28),
    (0xffffea, 24),
    (0x3ffffffc, 30),
    (0xfffffe9, 28),
    (0xfffffea, 28),
    (0x3ffffffd, 30),
    (0xfffffeb, 28),
    (0xfffffec, 28),
    (0xfffffed, 28),
    (0xfffffee, 28),
    (0xfffffef, 28),
    (0xffffff0, 28),
    (0xffffff1, 28),
    (0xffffff2, 28),
    (0x3ffffffe, 30),
    (0xffffff3, 28),
    (0xffffff4, 28),
    (0xffffff5, 28),
    (0xffffff6, 28),
    (0xffffff7, 28),
    (0xffffff8, 28),
    (0xffffff9, 28),
    (0xffffffa, 28),
    (0xffffffb, 28),
    (0x14, 6),
    (0x3f8, 10),
    (0x3f9, 10),
    (0xffa, 12),
    (0x1ff9, 13),
    (0x15, 6),
    (0xf8, 8),
    (0x7fa, 11),
    (0x3fa, 10),
    (0x3fb, 10),
    (0xf9, 8),
    (0x7fb, 11),
    (0xfa, 8),
    (0x16, 6),
    (0x17, 6),
    (0x18, 6),
    (0x0, 5),
    (0x1, 5),
    (0x2, 5),
    (0x19, 6),
    (0x1a, 6),
    (0x1b, 6),
    (0x1c, 6),
    (0x1d, 6),
    (0x1e, 6),
    (0x1f, 6),
    (0x5c, 7),
    (0xfb, 8),
    (0x7ffc, 15),
    (0x20, 6),
    (0xffb, 12),
    (0x3fc, 10),
    (0x1ffa, 13),
    (0x21, 6),
    (0x5d, 7),
    (0x5e, 7),
    (0x5f, 7),
    (0x60, 7),
    (0x61, 7),
    (0x62, 7),
    (0x63, 7),
    (0x64, 7),
    (0x65, 7),
    (0x66, 7),
    (0x67, 7),
    (0x68, 7),
    (0x69, 7),
    (0x6a, 7),
    (0x6b, 7),
    (0x6c, 7),
    (0x6d, 7),
    (0x6e, 7),
    (0x6f, 7),
    (0x70, 7),
    (0x71, 7),
    (0x72, 7),
    (0xfc, 8),
    (0x73, 7),
    (0xfd, 8),
    (0x1ffb, 13),
    (0x7fff0, 19),
    (0x1ffc, 13),
    (0x3ffc, 14),
    (0x22, 6),
    (0x7ffd, 15),
    (0x3, 5),
    (0x23, 6),
    (0x4, 5),
    (0x24, 6),
    (0x5, 5),
    (0x25, 6),
    (0x26, 6),
    (0x27, 6),
    (0x6, 5),
    (0x74, 7),
    (0x75, 7),
    (0x28, 6),
    (0x29, 6),
    (0x2a, 6),
    (0x7, 5),
    (0x2b, 6),
    (0x76, 7),
    (0x2c, 6),
    (0x8, 5),
    (0x9, 5),
    (0x2d, 6),
    (0x77, 7),
    (0x78, 7),
    (0x79, 7),
    (0x7a, 7),
    (0x7b, 7),
    (0x7ffe, 15),
    (0x7fc, 11),
    (0x3ffd, 14),
    (0x1ffd, 13),
    (0xffffffc, 28),
    (0xfffe6, 20),
    (0x3fffd2, 22),
    (0xfffe7, 20),
    (0xfffe8, 20),
    (0x3fffd3, 22),
    (0x3fffd4, 22),
    (0x3fffd5, 22),
    (0x7fffd9, 23),
    (0x3fffd6, 22),
    (0x7fffda, 23),
    (0x7fffdb, 23),
    (0x7fffdc, 23),
    (0x7fffdd, 23),
    (0x7fffde, 23),
    (0xffffeb, 24),
    (0x7fffdf, 23),
    (0xffffec, 24),
    (0xffffed, 24),
    (0x3fffd7, 22),
    (0x7fffe0, 23),
    (0xffffee, 24),
    (0x7fffe1, 23),
    (0x7fffe2, 23),
    (0x7fffe3, 23),
    (0x7fffe4, 23),
    (0x1fffdc, 21),
    (0x3fffd8, 22),
    (0x7fffe5, 23),
    (0x3fffd9, 22),
    (0x7fffe6, 23),
    (0x7fffe7, 23),
    (0xffffef, 24),
    (0x3fffda, 22),
    (0x1fffdd, 21),
    (0xfffe9, 20),
    (0x3fffdb, 22),
    (0x3fffdc, 22),
    (0x7fffe8, 23),
    (0x7fffe9, 23),
    (0x1fffde, 21),
    (0x7fffea, 23),
    (0x3fffdd, 22),
    (0x3fffde, 22),
    (0xfffff0, 24),
    (0x1fffdf, 21),
    (0x3fffdf, 22),
    (0x7fffeb, 23),
    (0x7fffec, 23),
    (0x1fffe0, 21),
    (0x1fffe1, 21),
    (0x3fffe0, 22),
    (0x1fffe2, 21),
    (0x7fffed, 23),
    (0x3fffe1, 22),
    (0x7fffee, 23),
    (0x7fffef, 23),
    (0xfffea, 20),
    (0x3fffe2, 22),
    (0x3fffe3, 22),
    (0x3fffe4, 22),
    (0x7ffff0, 23),
    (0x3fffe5, 22),
    (0x3fffe6, 22),
    (0x7ffff1, 23),
    (0x3ffffe0, 26),
    (0x3ffffe1, 26),
    (0xfffeb, 20),
    (0x7fff1, 19),
    (0x3fffe7, 22),
    (0x7ffff2, 23),
    (0x3fffe8, 22),
    (0x1ffffec, 25),
    (0x3ffffe2, 26),
    (0x3ffffe3, 26),
    (0x3ffffe4, 26),
    (0x7ffffde, 27),
    (0x7ffffdf, 27),
    (0x3ffffe5, 26),
    (0xfffff1, 24),
    (0x1ffffed, 25),
    (0x7fff2, 19),
    (0x1fffe3, 21),
    (0x3ffffe6, 26),
    (0x7ffffe0, 27),
    (0x7ffffe1, 27),
    (0x3ffffe7, 26),
    (0x7ffffe2, 27),
    (0xfffff2, 24),
    (0x1fffe4, 21),
    (0x1fffe5, 21),
    (0x3ffffe8, 26),
    (0x3ffffe9, 26),
    (0xffffffd, 28),
    (0x7ffffe3, 27),
    (0x7ffffe4, 27),
    (0x7ffffe5, 27),
    (0xfffec, 20),
    (0xfffff3, 24),
    (0xfffed, 20),
    (0x1fffe6, 21),
    (0x3fffe9, 22),
    (0x1fffe7, 21),
    (0x1fffe8, 21),
    (0x7ffff3, 23),
    (0x3fffea, 22),
    (0x3fffeb, 22),
    (0x1ffffee, 25),
    (0x1ffffef, 25),
    (0xfffff4, 24),
    (0xfffff5, 24),
    (0x3ffffea, 26),
    (0x7ffff4, 23),
    (0x3ffffeb, 26),
    (0x7ffffe6, 27),
    (0x3ffffec, 26),
    (0x3ffffed, 26),
    (0x7ffffe7, 27),
    (0x7ffffe8, 27),
    (0x7ffffe9, 27),
    (0x7ffffea, 27),
    (0x7ffffeb, 27),
    (0xffffffe, 28),
    (0x7ffffec, 27),
    (0x7ffffed, 27),
    (0x7ffffee, 27),
    (0x7ffffef, 27),
    (0x7fffff0, 27),
    (0x3ffffee, 26),
    (0x3fffffff, 30),
];

/// Stateful HPACK header block decoder supporting static table, dynamic table, and Huffman coding.
pub(crate) struct HpackDecoder {
    dynamic_table: VecDeque<(String, String)>,
    dynamic_table_bytes: usize,
    dynamic_table_limit: usize,
}

impl Default for HpackDecoder {
    fn default() -> Self {
        Self {
            dynamic_table: VecDeque::new(),
            dynamic_table_bytes: 0,
            dynamic_table_limit: DEFAULT_DYNAMIC_TABLE_LIMIT,
        }
    }
}

impl HpackDecoder {
    /// Decodes a complete HTTP/2 HPACK header block into `(name, value)` pairs.
    pub(crate) fn decode_headers(&mut self, block: &[u8]) -> Result<Vec<(String, String)>> {
        let mut pos = 0usize;
        let mut headers = Vec::new();
        while pos < block.len() {
            let first = block[pos];
            if (first & 0x80) != 0 {
                let index = decode_hpack_int(block, &mut pos, 7)?;
                headers.push(self.require_index(index)?);
                continue;
            }
            if (first & 0x40) != 0 {
                let name = self.decode_name(block, &mut pos, 6)?;
                let value = decode_hpack_string(block, &mut pos)?;
                self.push_dynamic(name.clone(), value.clone());
                headers.push((name, value));
                continue;
            }
            if (first & 0x20) != 0 {
                let new_limit = decode_hpack_int(block, &mut pos, 5)?;
                if new_limit > DEFAULT_DYNAMIC_TABLE_LIMIT {
                    bail!("HPACK dynamic table size {new_limit} exceeds negotiated maximum");
                }
                self.dynamic_table_limit = new_limit;
                self.evict_dynamic();
                continue;
            }
            let name = self.decode_name(block, &mut pos, 4)?;
            let value = decode_hpack_string(block, &mut pos)?;
            headers.push((name, value));
        }
        Ok(headers)
    }

    fn decode_name(&self, block: &[u8], pos: &mut usize, prefix_bits: u8) -> Result<String> {
        let name_idx = decode_hpack_int(block, pos, prefix_bits)?;
        if name_idx == 0 {
            return decode_hpack_string(block, pos);
        }
        self.lookup_entry(name_idx).map(|(name, _)| name.to_owned())
    }

    fn require_index(&self, index: usize) -> Result<(String, String)> {
        self.lookup_entry(index)
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
    }

    fn lookup_entry(&self, index: usize) -> Result<(&str, &str)> {
        if index == 0 {
            bail!("invalid HPACK header table index 0");
        }
        if let Some((name, val)) = STATIC_TABLE.get(index - 1) {
            return Ok((name, val));
        }
        let dyn_idx = index - STATIC_TABLE.len() - 1;
        self.dynamic_table
            .get(dyn_idx)
            .map(|(name, val)| (name.as_str(), val.as_str()))
            .ok_or_else(|| anyhow!("HPACK header table index {index} out of bounds"))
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

/// Encodes gRPC cleartext `POST` request headers without Huffman compression.
pub(crate) fn encode_request_headers(authority: &str, path: &str) -> Vec<u8> {
    let mut out = Vec::new();
    encode_literal_header(&mut out, ":method", "POST");
    encode_literal_header(&mut out, ":scheme", "http");
    encode_literal_header(&mut out, ":path", path);
    encode_literal_header(&mut out, ":authority", authority);
    encode_literal_header(&mut out, "content-type", "application/grpc");
    encode_literal_header(&mut out, "te", "trailers");
    out
}

/// Decodes a bounds-checked HPACK integer prefix starting at `*pos`.
pub(crate) fn decode_hpack_int(bytes: &[u8], pos: &mut usize, bits: u8) -> Result<usize> {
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
        if shift >= usize::BITS {
            bail!("HPACK integer overflow");
        }
        let low = (next & 0x7f) as usize;
        let shifted = low
            .checked_shl(shift)
            .filter(|val| (*val >> shift) == low)
            .ok_or_else(|| anyhow!("HPACK integer overflow"))?;
        value = value
            .checked_add(shifted)
            .ok_or_else(|| anyhow!("HPACK integer overflow"))?;
        if (next & 0x80) == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

/// Decodes an RFC 7541 Appendix B Huffman-encoded byte slice, rejecting EOS and bad padding.
pub(crate) fn decode_huffman(input: &[u8]) -> Result<Vec<u8>> {
    let trie = huffman_trie();
    let mut out = Vec::with_capacity(input.len());
    let mut state = 0usize;
    let mut pending_bits = 0u8;
    let mut all_ones = true;
    for &byte in input {
        for bit_idx in (0..8).rev() {
            let bit = ((byte >> bit_idx) & 1) as usize;
            let next = trie[state][bit];
            if next == TRIE_EMPTY {
                bail!("invalid HPACK Huffman code sequence");
            }
            if (next & TRIE_SYM_FLAG) != 0 {
                let sym = next & !TRIE_SYM_FLAG;
                if sym == HUFFMAN_EOS {
                    bail!("HPACK Huffman EOS symbol encountered in string");
                }
                out.push(sym as u8);
                state = 0;
                pending_bits = 0;
                all_ones = true;
                continue;
            }
            state = next as usize;
            pending_bits += 1;
            all_ones &= bit == 1;
        }
    }
    if pending_bits > 7 || !all_ones {
        bail!("invalid HPACK Huffman trailing padding");
    }
    Ok(out)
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

fn huffman_trie() -> &'static [[u16; 2]] {
    static TRIE: OnceLock<Vec<[u16; 2]>> = OnceLock::new();
    TRIE.get_or_init(|| {
        let mut nodes = vec![[TRIE_EMPTY; 2]];
        for (sym, &(code, bits)) in HUFFMAN_CODES.iter().enumerate() {
            let mut state = 0usize;
            for bit_pos in (1..bits).rev() {
                let bit = ((code >> bit_pos) & 1) as usize;
                let existing = nodes[state][bit];
                if existing == TRIE_EMPTY {
                    let next = nodes.len() as u16;
                    nodes.push([TRIE_EMPTY; 2]);
                    nodes[state][bit] = next;
                    state = next as usize;
                } else {
                    state = existing as usize;
                }
            }
            let last_bit = (code & 1) as usize;
            nodes[state][last_bit] = TRIE_SYM_FLAG | (sym as u16);
        }
        nodes
    })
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
    let decoded = if huffman {
        decode_huffman(slice)?
    } else {
        slice.to_vec()
    };
    String::from_utf8(decoded).context("non-UTF-8 HPACK header string")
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

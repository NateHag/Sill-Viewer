//! Sill's wire format (Sources/StreamProtocol/StreamMessage.swift).
//!
//! Every message: a 14-byte big-endian header, kind(1) timestamp(8, f64) isKeyframe(1) length(4),
//! then the payload. JSON payloads follow Swift's JSONEncoder: a nil field is left out.

pub const HEADER_LEN: usize = 14;

// Host -> device
pub const PARAMETER_SETS: u8 = 0;
pub const FRAME: u8 = 1;
pub const WINDOW_LIST: u8 = 2;
pub const APP_LIST: u8 = 5;

// Device -> host (or bidirectional)
pub const SELECT_SOURCE: u8 = 6;
pub const INPUT: u8 = 8;
pub const VIEWPORT: u8 = 9;
pub const PING: u8 = 10;
pub const PONG: u8 = 11;
pub const CLIENT_STATS: u8 = 12;
pub const TICK: u8 = 13;
pub const CURSOR_SHAPE: u8 = 14;
pub const HOST_SETTINGS: u8 = 16;
pub const CHANGE_SETTINGS: u8 = 17;
pub const PAIR_REQUEST: u8 = 19;
pub const PAIR_RESULT: u8 = 20;
pub const PAIRING_WANTED: u8 = 21;
pub const GOODBYE: u8 = 22;
pub const HELLO: u8 = 23;

/// Sill's own clipboard (Mac/iPhone/new viewer): JSON {"text"}, or {} to subscribe, {"stop": true}.
pub const SILL_CLIPBOARD: u8 = 32;
pub const SILL_CLIPBOARD_TEXT: usize = 256 * 1024;

/// Legacy Sill Desktop clipboard (older viewers).
pub const CLIPBOARD: u8 = 200;
pub const MAX_CLIPBOARD_TEXT: usize = 900_000;

/// Bidirectional file transfer (Sill Desktop extension).
pub const FILE_START: u8 = 201;
pub const FILE_DATA: u8 = 202;
pub const FILE_END: u8 = 203;
pub const FILE_REQUEST: u8 = 204;
pub const FILE_STATUS: u8 = 205;
pub const FILE_CANCEL: u8 = 206;
pub const FILE_CHUNK: usize = 128 * 1024;

/// System audio streaming (Sill Desktop extension: ignored by iOS/iPadOS Sill).
/// AUDIO_DATA payload: sampleRate(u32 BE) + channels(u8) + bits(u8) + interleaved PCM (i16 LE).
/// AUDIO_CONTROL payload: JSON {"enabled": true/false}.
pub const AUDIO_DATA: u8 = 207;
pub const AUDIO_CONTROL: u8 = 208;

pub const MAX_CLIENT_PAYLOAD: usize = 1 << 20;
pub const MAX_PAIRING_PAYLOAD: usize = 4096;

pub const PROTOCOL: u32 = 1;
pub const SESSION_ALPN: &[u8] = b"sill/1";
pub const PAIRING_ALPN: &[u8] = b"sill-pair/1";

pub const NAL_VPS: u8 = 32;
pub const NAL_SPS: u8 = 33;
pub const NAL_PPS: u8 = 34;
pub const NAL_AUD: u8 = 35;
pub const NAL_FD: u8 = 38;

pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn pack(kind: u8, payload: &[u8], key: bool, ts: Option<f64>) -> Vec<u8> {
    let mut v = Vec::with_capacity(HEADER_LEN + payload.len());
    v.push(kind);
    v.extend_from_slice(&ts.unwrap_or_else(now).to_bits().to_be_bytes());
    v.push(key as u8);
    v.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    v.extend_from_slice(payload);
    v
}

pub fn jmsg(kind: u8, value: &serde_json::Value) -> Vec<u8> {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    pack(kind, &bytes, false, None)
}

/// Kind 0's payload: nalLen(1) count(1), then per set len(2, BE) + bytes.
pub fn parameter_sets_payload(sets: &[Vec<u8>], nal_len: u8) -> Vec<u8> {
    let total: usize = 2 + sets.iter().map(|s| 2 + s.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total);
    out.push(nal_len);
    out.push(sets.len() as u8);
    for s in sets {
        out.extend_from_slice(&(s.len() as u16).to_be_bytes());
        out.extend_from_slice(s);
    }
    out
}

/// Split an Annex B HEVC access unit into raw NAL units (start codes & trailing zero bytes stripped).
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0;
    while i + 2 < data.len() {
        // Find next 00 00 01
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let start = i + 3;
            let mut j = start;
            while j + 2 < data.len() {
                if data[j] == 0 && data[j + 1] == 0 && data[j + 2] == 1 {
                    break;
                }
                j += 1;
            }
            let mut end = if j + 2 < data.len() { j } else { data.len() };
            while end > start && data[end - 1] == 0 {
                end -= 1;
            }
            if end > start {
                nals.push(&data[start..end]);
            }
            i = j;
        } else {
            i += 1;
        }
    }
    nals
}

/// Parse an Annex B HEVC access unit into (optional sorted [VPS, SPS, PPS], hvcC length-prefixed AU, is_keyframe).
pub fn annexb_to_au(data: &[u8]) -> (Option<Vec<Vec<u8>>>, Vec<u8>, bool) {
    let mut params: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut out = Vec::with_capacity(data.len());
    let mut key = false;

    for nal in split_annexb(data) {
        if nal.is_empty() {
            continue;
        }
        let nal_type = (nal[0] >> 1) & 0x3F;
        if matches!(nal_type, NAL_VPS | NAL_SPS | NAL_PPS) {
            params.push((nal_type, nal.to_vec()));
            continue;
        }
        if matches!(nal_type, NAL_AUD | NAL_FD) {
            continue;
        }
        if (16..=21).contains(&nal_type) {
            key = true;
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }

    let param_sets = if !params.is_empty() {
        params.sort_by_key(|(t, _)| *t);
        params.dedup_by_key(|(t, _)| *t);
        Some(params.into_iter().map(|(_, n)| n).collect())
    } else {
        None
    };

    (param_sets, out, key)
}

#[derive(Debug)]
pub struct Message {
    pub kind: u8,
    pub ts: f64,
    #[allow(dead_code)]
    pub key: bool,
    pub payload: Vec<u8>,
}

pub struct Reader {
    buf: Vec<u8>,
    start: usize,
    max_payload: usize,
}

impl Reader {
    pub fn new(max_payload: usize) -> Self {
        Self { buf: Vec::new(), start: 0, max_payload }
    }

    pub fn feed(&mut self, data: &[u8]) {
        if self.start > 0 && self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
        self.buf.extend_from_slice(data);
    }

    pub fn next(&mut self) -> Result<Option<Message>, String> {
        let avail = &self.buf[self.start..];
        if avail.len() < HEADER_LEN {
            self.compact();
            return Ok(None);
        }
        let kind = avail[0];
        let ts = f64::from_bits(u64::from_be_bytes(avail[1..9].try_into().unwrap()));
        let key = avail[9] == 1;
        let len = u32::from_be_bytes(avail[10..14].try_into().unwrap()) as usize;
        if len > self.max_payload {
            return Err(format!("payload of {len} bytes announced (kind {kind})"));
        }
        if avail.len() < HEADER_LEN + len {
            self.compact();
            return Ok(None);
        }
        let payload = avail[HEADER_LEN..HEADER_LEN + len].to_vec();
        self.start += HEADER_LEN + len;
        Ok(Some(Message { kind, ts, key, payload }))
    }

    fn compact(&mut self) {
        if self.start > 64 * 1024 {
            self.buf.drain(..self.start);
            self.start = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_message() {
        let msg = pack(PING, &[1, 2, 3, 4], false, Some(123.5));
        let mut r = Reader::new(MAX_CLIENT_PAYLOAD);
        r.feed(&msg[..5]);
        assert!(r.next().unwrap().is_none());
        r.feed(&msg[5..]);
        let m = r.next().unwrap().unwrap();
        assert_eq!(m.kind, PING);
        assert_eq!(m.ts, 123.5);
        assert!(!m.key);
        assert_eq!(m.payload, vec![1, 2, 3, 4]);
    }

    #[test]
    fn annexb_splits_params_and_idr() {
        // VPS (32 << 1 = 0x40), SPS (33 << 1 = 0x42), PPS (34 << 1 = 0x44), IDR_W_RADL (19 << 1 = 0x26)
        let mut bs = Vec::new();
        bs.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0xAA]);
        bs.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0xBB, 0xCC]);
        bs.extend_from_slice(&[0, 0, 1, 0x44, 0x01, 0xDD]);
        bs.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x11, 0x22, 0x33]);
        let (ps, au, key) = annexb_to_au(&bs);
        assert!(key);
        let ps = ps.unwrap();
        assert_eq!(ps.len(), 3);
        assert_eq!(ps[0], vec![0x40, 0x01, 0xAA]);
        assert_eq!(ps[1], vec![0x42, 0x01, 0xBB, 0xCC]);
        assert_eq!(ps[2], vec![0x44, 0x01, 0xDD]);
        assert_eq!(au, vec![0, 0, 0, 5, 0x26, 0x01, 0x11, 0x22, 0x33]);
    }
}

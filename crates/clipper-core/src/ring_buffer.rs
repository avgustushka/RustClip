use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Standard MPEG-TS packet size in bytes.
pub const TS_PACKET_SIZE: usize = 188;

/// Standard MPEG-TS packet sync byte (`0x47`).
pub const TS_SYNC_BYTE: u8 = 0x47;

/// Single aligned block of MPEG-TS packets stored in memory.
#[derive(Debug, Clone)]
pub struct TsChunk {
    pub data: Vec<u8>,
    pub captured_at: Instant,
    pub has_keyframe_idr: bool,
}

/// Snapshot metrics of the in-memory ring buffer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BufferStats {
    pub total_bytes: usize,
    pub total_mb: f64,
    pub duration_secs: f64,
    pub packet_count: usize,
    pub chunk_count: usize,
    pub keyframe_chunks: usize,
}

/// In-memory MPEG-TS ring buffer enforcing both retention duration and a strict RAM ceiling.
#[derive(Debug)]
pub struct TsRingBuffer {
    buffer_duration: Duration,
    max_ram_bytes: usize,
    chunks: VecDeque<TsChunk>,
    remainder: Vec<u8>,
    total_bytes: usize,
    last_video_at: Option<Instant>,
}

impl TsRingBuffer {
    /// Creates a new ring buffer keeping up to `buffer_seconds` and never exceeding `max_ram_bytes`.
    pub fn new(buffer_seconds: u32, max_ram_bytes: usize) -> Self {
        Self {
            buffer_duration: Duration::from_secs(u64::from(buffer_seconds.max(1))),
            max_ram_bytes,
            chunks: VecDeque::new(),
            remainder: Vec::with_capacity(TS_PACKET_SIZE),
            total_bytes: 0,
            last_video_at: None,
        }
    }

    /// Appends raw MPEG-TS bytes using `Instant::now()`.
    pub fn push_bytes(&mut self, data: &[u8]) {
        self.push_bytes_at(data, Instant::now());
    }

    /// Appends raw MPEG-TS bytes stamped at `now`, aligning to 188-byte `0x47` packets.
    pub fn push_bytes_at(&mut self, data: &[u8], now: Instant) {
        if data.is_empty() {
            return;
        }

        self.remainder.extend_from_slice(data);

        let aligned = extract_aligned_ts_packets(&mut self.remainder);
        if aligned.is_empty() {
            self.evict_expired_and_oversized(now);
            return;
        }

        let aligned = trim_to_ram_budget(aligned, self.max_ram_bytes);
        if aligned.is_empty() {
            self.chunks.clear();
            self.total_bytes = 0;
            return;
        }

        let has_keyframe_idr = chunk_has_random_access_indicator(&aligned);
        if chunk_has_video_pes_packet(&aligned) {
            self.last_video_at = Some(now);
        }
        self.total_bytes += aligned.len();
        self.chunks.push_back(TsChunk {
            data: aligned,
            captured_at: now,
            has_keyframe_idr,
        });

        self.evict_expired_and_oversized(now);
    }

    /// Copies the active MPEG-TS chunks into one contiguous buffer, starting at the first keyframe chunk if present.
    pub fn snapshot(&self) -> Vec<u8> {
        if self.chunks.is_empty() {
            return Vec::new();
        }

        let start_idx = self
            .chunks
            .iter()
            .position(|c| c.has_keyframe_idr)
            .unwrap_or(0);

        let capacity: usize = self.chunks.iter().skip(start_idx).map(|c| c.data.len()).sum();
        let mut out = Vec::with_capacity(capacity);
        for chunk in self.chunks.iter().skip(start_idx) {
            out.extend_from_slice(&chunk.data);
        }
        out
    }

    /// Returns current memory, duration, and packet metrics.
    pub fn stats(&self) -> BufferStats {
        let packet_count = self.total_bytes / TS_PACKET_SIZE;
        let duration_secs = match (self.chunks.front(), self.chunks.back()) {
            (Some(first), Some(last)) => last
                .captured_at
                .saturating_duration_since(first.captured_at)
                .as_secs_f64(),
            _ => 0.0,
        };
        let keyframe_chunks = self.chunks.iter().filter(|c| c.has_keyframe_idr).count();

        BufferStats {
            total_bytes: self.total_bytes,
            total_mb: self.total_bytes as f64 / (1024.0 * 1024.0),
            duration_secs,
            packet_count,
            chunk_count: self.chunks.len(),
            keyframe_chunks,
        }
    }

    /// Returns the timestamp of the most recently received video PES packet, if any.
    pub fn last_video_at(&self) -> Option<Instant> {
        self.last_video_at
    }

    /// Clears all buffered chunks and any unaligned trailing remainder.
    pub fn clear(&mut self) {
        self.chunks.clear();
        self.remainder.clear();
        self.total_bytes = 0;
        self.last_video_at = None;
    }

    fn evict_expired_and_oversized(&mut self, now: Instant) {
        while let Some(front) = self.chunks.front() {
            if now.saturating_duration_since(front.captured_at) > self.buffer_duration {
                if let Some(removed) = self.chunks.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.data.len());
                }
            } else {
                break;
            }
        }

        while self.total_bytes > self.max_ram_bytes {
            if let Some(removed) = self.chunks.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(removed.data.len());
            } else {
                self.total_bytes = 0;
                break;
            }
        }
    }
}

/// Extracts all complete 188-byte `0x47`-synced TS packets from `buf`, leaving any partial tail in `buf`.
fn extract_aligned_ts_packets(buf: &mut Vec<u8>) -> Vec<u8> {
    let mut aligned = Vec::new();
    let mut pos = 0;

    while pos + TS_PACKET_SIZE <= buf.len() {
        if buf[pos] == TS_SYNC_BYTE {
            // Confirm next packet sync byte if enough bytes remain so random 0x47 payload bytes don't mislead resync.
            let next_sync_ok =
                pos + TS_PACKET_SIZE >= buf.len() || buf[pos + TS_PACKET_SIZE] == TS_SYNC_BYTE;
            if next_sync_ok {
                aligned.extend_from_slice(&buf[pos..pos + TS_PACKET_SIZE]);
                pos += TS_PACKET_SIZE;
                continue;
            }
        }

        // Resync forward to the next plausible TS sync byte.
        if let Some(rel) = buf[pos + 1..].iter().position(|&b| b == TS_SYNC_BYTE) {
            pos += 1 + rel;
        } else {
            pos = buf.len();
            break;
        }
    }

    if pos > 0 {
        buf.drain(..pos);
    }

    aligned
}

fn trim_to_ram_budget(mut aligned: Vec<u8>, max_ram_bytes: usize) -> Vec<u8> {
    if aligned.len() <= max_ram_bytes {
        return aligned;
    }

    let max_packets = max_ram_bytes / TS_PACKET_SIZE;
    if max_packets == 0 {
        return Vec::new();
    }

    let keep_bytes = max_packets * TS_PACKET_SIZE;
    let drop_prefix = aligned.len() - keep_bytes;
    aligned.drain(..drop_prefix);
    aligned
}

/// Returns `true` if `aligned` contains at least one MPEG-TS packet starting a video PES (`0xE0..=0xEF`).
pub fn chunk_has_video_pes_packet(aligned: &[u8]) -> bool {
    let (packets, _) = aligned.as_chunks::<TS_PACKET_SIZE>();
    for pkt in packets {
        if (pkt[1] & 0x40) == 0 {
            continue;
        }
        let adapt_ctrl = (pkt[3] >> 4) & 0x03;
        let payload_offset = match adapt_ctrl {
            1 => 4usize,
            3 => 5usize + usize::from(pkt[4]),
            _ => continue,
        };
        if payload_offset + 4 <= TS_PACKET_SIZE
            && pkt[payload_offset..payload_offset + 3] == [0x00, 0x00, 0x01]
            && (0xE0..=0xEF).contains(&pkt[payload_offset + 3])
        {
            return true;
        }
    }
    false
}

/// Inspects each 188-byte TS packet for the Adaptation Field Random Access Indicator (RAI) bit.
fn chunk_has_random_access_indicator(aligned: &[u8]) -> bool {
    let (packets, _) = aligned.as_chunks::<TS_PACKET_SIZE>();
    for pkt in packets {
        // Adaptation field control is bits 5..4 of byte 3:
        // 0b10 = adaptation field only, 0b11 = adaptation field + payload.
        let adaptation_ctrl = (pkt[3] >> 4) & 0x03;
        if adaptation_ctrl >= 2 {
            let adaptation_len = pkt[4];
            // Random Access Indicator is bit 6 (0x40) of byte 5 when adaptation_len >= 1.
            if adaptation_len >= 1 && (pkt[5] & 0x40) != 0 {
                // Ignore RAI on non-video PES packets (e.g. AAC audio frames) so audio never masks missing video.
                if adaptation_ctrl == 3 && (pkt[1] & 0x40) != 0 {
                    let payload_offset = 5usize + usize::from(adaptation_len);
                    if payload_offset + 4 <= TS_PACKET_SIZE
                        && pkt[payload_offset..payload_offset + 3] == [0x00, 0x00, 0x01]
                        && !(0xE0..=0xEF).contains(&pkt[payload_offset + 3])
                    {
                        continue;
                    }
                }
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_ts_packet(seq: u8, random_access: bool) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0u8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x01;
        pkt[2] = 0x00;
        if random_access {
            pkt[3] = 0x30; // adaptation + payload
            pkt[4] = 0x01; // adaptation length 1
            pkt[5] = 0x40; // random_access_indicator = 1
            pkt[6] = seq;
        } else {
            pkt[3] = 0x10; // payload only
            pkt[4] = seq;
        }
        pkt
    }

    #[test]
    fn aligns_arbitrary_writes_to_188_byte_ts_packets() {
        let mut stream = Vec::new();
        for i in 0..5u8 {
            stream.extend_from_slice(&make_ts_packet(i, i == 0));
        }

        let mut ring = TsRingBuffer::new(30, 1024 * 1024);
        // Feed irregular slice sizes (17, 100, 200, 59, rest)
        let splits = [17usize, 100, 200, 59];
        let mut offset = 0;
        let now = Instant::now();
        for len in splits {
            ring.push_bytes_at(&stream[offset..offset + len], now);
            offset += len;
        }
        ring.push_bytes_at(&stream[offset..], now);

        let stats = ring.stats();
        assert_eq!(stats.packet_count, 5);
        assert_eq!(stats.total_bytes, 5 * TS_PACKET_SIZE);
        assert_eq!(stats.total_bytes % TS_PACKET_SIZE, 0);
        assert_eq!(ring.snapshot(), stream);
    }

    #[test]
    fn resyncs_past_corrupted_leading_bytes() {
        let mut raw = vec![0x00, 0xFF, TS_SYNC_BYTE, 0x11, 0x22]; // fake sync + garbage
        let p0 = make_ts_packet(10, true);
        let p1 = make_ts_packet(11, false);
        raw.extend_from_slice(&p0);
        raw.extend_from_slice(&p1);

        let mut ring = TsRingBuffer::new(30, 1024 * 1024);
        ring.push_bytes(&raw);

        let snap = ring.snapshot();
        assert_eq!(snap.len(), 2 * TS_PACKET_SIZE);
        assert_eq!(&snap[..TS_PACKET_SIZE], &p0);
        assert_eq!(&snap[TS_PACKET_SIZE..], &p1);
    }

    #[test]
    fn enforces_strict_max_ram_bytes_ceiling() {
        let max_bytes = 3 * TS_PACKET_SIZE;
        let mut ring = TsRingBuffer::new(60, max_bytes);
        let base = Instant::now();

        for i in 0..10u8 {
            let pkt = make_ts_packet(i, i % 2 == 0);
            ring.push_bytes_at(&pkt, base + Duration::from_millis(u64::from(i) * 100));
            assert!(ring.stats().total_bytes <= max_bytes);
        }

        let stats = ring.stats();
        assert_eq!(stats.total_bytes, max_bytes);
        assert_eq!(stats.packet_count, 3);

        // Single oversized write is also bounded by max_ram_bytes
        let mut big = Vec::new();
        for i in 0..8u8 {
            big.extend_from_slice(&make_ts_packet(20 + i, false));
        }
        ring.push_bytes_at(&big, base + Duration::from_secs(2));
        assert!(ring.stats().total_bytes <= max_bytes);
        assert_eq!(ring.stats().packet_count, 3);
    }

    #[test]
    fn evicts_chunks_older_than_buffer_seconds() {
        let mut ring = TsRingBuffer::new(5, 1024 * 1024);
        let t0 = Instant::now();

        ring.push_bytes_at(&make_ts_packet(1, true), t0);
        ring.push_bytes_at(&make_ts_packet(2, false), t0 + Duration::from_secs(4));
        ring.push_bytes_at(&make_ts_packet(3, true), t0 + Duration::from_secs(6));

        // Chunk from t0 is now 6s old (> 5s) and must be evicted.
        assert_eq!(ring.stats().packet_count, 2);
        assert_eq!(ring.stats().chunk_count, 2);
    }

    #[test]
    fn snapshot_starts_from_first_keyframe_chunk() {
        let mut ring = TsRingBuffer::new(30, 1024 * 1024);
        let t0 = Instant::now();

        let p_non_kf = make_ts_packet(1, false);
        let p_kf = make_ts_packet(2, true);
        let p_tail = make_ts_packet(3, false);

        ring.push_bytes_at(&p_non_kf, t0);
        ring.push_bytes_at(&p_kf, t0 + Duration::from_millis(50));
        ring.push_bytes_at(&p_tail, t0 + Duration::from_millis(100));

        let snap = ring.snapshot();
        assert_eq!(snap.len(), 2 * TS_PACKET_SIZE);
        assert_eq!(&snap[..TS_PACKET_SIZE], &p_kf);
        assert_eq!(&snap[TS_PACKET_SIZE..], &p_tail);
    }

    fn make_pes_rai_packet(stream_id: u8) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0u8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x41; // PUSI = 1
        pkt[2] = 0x00;
        pkt[3] = 0x30; // adaptation + payload
        pkt[4] = 0x01; // adaptation length 1
        pkt[5] = 0x40; // random_access_indicator = 1
        pkt[6] = 0x00;
        pkt[7] = 0x00;
        pkt[8] = 0x01;
        pkt[9] = stream_id;
        pkt
    }

    #[test]
    fn tracks_video_pes_timestamps_and_ignores_audio_rai_packets() {
        let audio_pkt = make_pes_rai_packet(0xC0);
        let video_pkt = make_pes_rai_packet(0xE0);

        assert!(!chunk_has_video_pes_packet(&audio_pkt));
        assert!(chunk_has_video_pes_packet(&video_pkt));

        let mut ring = TsRingBuffer::new(30, 1024 * 1024);
        let t0 = Instant::now();
        ring.push_bytes_at(&audio_pkt, t0);
        assert_eq!(ring.last_video_at(), None);
        assert_eq!(ring.stats().keyframe_chunks, 0);

        let t1 = t0 + Duration::from_secs(1);
        ring.push_bytes_at(&video_pkt, t1);
        assert_eq!(ring.last_video_at(), Some(t1));
        assert_eq!(ring.stats().keyframe_chunks, 1);

        ring.clear();
        assert_eq!(ring.last_video_at(), None);
    }
}

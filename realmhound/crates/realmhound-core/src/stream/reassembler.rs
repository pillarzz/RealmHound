//! TCP reassembler for reconstructing packet streams.

use super::connection::{Connection, ConnectionKey};
use super::metrics::CaptureMetrics;
use super::parser::TcpSegment;
use crate::capture::ROTMG_PORT;
use crate::crypto::{RotmgKeys, TickAligner};
use crate::protocol::{Packet, PacketHeader, PacketType};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Result of attempting to extract a packet from the buffer.
enum ExtractResult {
    /// Successfully extracted a packet
    Packet(Packet),
    /// Need more data to complete the packet
    NeedMoreData,
    /// Invalid header detected (possible stream corruption)
    InvalidHeader,
    /// Cipher not synced yet, waiting for alignment
    Unsynced,
    /// Cipher just synced on this packet; it was consumed without emitting
    /// (the cipher is already positioned past it). Keep extracting.
    SyncedSkip,
}

/// Manages TCP stream reassembly for multiple connections.
pub struct TcpReassembler {
    /// Active connections
    connections: HashMap<ConnectionKey, ConnectionData>,
    /// Connections to silently ignore (secondary game clients).
    ignored_connections: HashSet<ConnectionKey>,
    /// Recently closed connections (FIN/RST). Stray packets arriving shortly
    /// after a close should not create ghost mid-stream connections that evict
    /// real ones.
    recently_closed: HashMap<ConnectionKey, std::time::Instant>,
    /// Maximum number of concurrent connections
    max_connections: usize,
    /// Capture pipeline diagnostics.
    metrics: CaptureMetrics,
}

/// Data associated with a connection for reassembly.
struct ConnectionData {
    /// The connection state
    connection: Connection,
    /// Tick aligner for incoming packets (server → client)
    incoming_aligner: TickAligner,
    /// Tick aligner for outgoing packets (client → server)
    outgoing_aligner: TickAligner,
    /// Buffer for incoming data
    incoming_buffer: StreamBuffer,
    /// Buffer for outgoing data
    outgoing_buffer: StreamBuffer,
    /// Whether this connection has ever been fully synced (caught from SYN, or
    /// successfully mid-stream synced). Mid-stream ghosts that never sync
    /// should not affect the capture health indicator.
    was_ever_synced: bool,
    /// True if this connection was caught from SYN (fresh connection).
    is_fresh_syn: bool,
    /// Baseline outbound IPv4 TTL observed on the SYN packet.
    syn_ttl: Option<u8>,
    /// Outbound TTL samples for mid-stream connections (used to compute mode baseline).
    midstream_ttl_samples: Vec<u8>,
    /// Timestamp of the first outbound payload segment on a fresh SYN connection.
    first_outbound_payload_ts: Option<chrono::DateTime<chrono::Utc>>,
    /// True once an outgoing HELLO packet has been extracted on this connection.
    hello_emitted: bool,
    /// True once the "no HELLO within 3s" warning has been logged for this connection.
    hello_missing_logged: bool,
    /// Capture interface identifier bound when this connection was first seen
    /// (`0` = unbound / single-interface / legacy capture).
    bound_interface_id: u16,
}

impl ConnectionData {
    /// Minimum TTL drop below baseline required to classify an outbound packet
    /// as a DPI-desync decoy (4-hop margin avoids +/-1 OS/VPN quirks while
    /// catching `autottl` values far below OS defaults 64/128).
    const TTL_DECOY_MARGIN: u8 = 4;

    /// Check whether an outbound segment is an anti-DPI decoy (RFC 2385 MD5
    /// option or IPv4 TTL well below the connection's baseline).
    fn is_outbound_decoy(&mut self, segment: &TcpSegment) -> bool {
        if segment.has_md5sig {
            return true;
        }
        if let Some(syn_ttl) = self.syn_ttl {
            if segment.ttl < syn_ttl.saturating_sub(Self::TTL_DECOY_MARGIN) {
                return true;
            }
            return false;
        }
        // Mid-stream join: learn baseline as the mode of the first few outbound TTLs.
        if self.midstream_ttl_samples.len() < 5 && segment.ttl > 0 {
            self.midstream_ttl_samples.push(segment.ttl);
        }
        if self.midstream_ttl_samples.len() >= 3 {
            let baseline = mode_u8(&self.midstream_ttl_samples);
            if segment.ttl < baseline.saturating_sub(Self::TTL_DECOY_MARGIN) {
                return true;
            }
        }
        false
    }
}

/// Return the most frequent byte value in a non-empty slice (ties favor the larger value).
fn mode_u8(samples: &[u8]) -> u8 {
    let mut best_val = 0u8;
    let mut best_count = 0usize;
    for &v in samples {
        let count = samples.iter().filter(|&&x| x == v).count();
        if count > best_count || (count == best_count && v > best_val) {
            best_val = v;
            best_count = count;
        }
    }
    best_val
}

/// Competing first-segment probe on SYN-started outgoing streams.
///
/// Anti-DPI tools (`fake`, `multisplit`, `badsum`, etc.) may inject decoy
/// segments at `client_isn + 1` right before the real `HELLO`. Holding up to
/// [`Self::MAX_CANDIDATES`] competing segments before touching `data`,
/// `next_seq`, or RC4 lets us commit the first segment that forms a valid
/// 5-byte RotMG header — with a 2-second escape hatch back to tick resync.
struct HelloProbe {
    start_seq: u32,
    candidates: Vec<(u32, chrono::DateTime<chrono::Utc>, Vec<u8>)>,
    first_seen: Option<chrono::DateTime<chrono::Utc>>,
}

impl HelloProbe {
    const MAX_CANDIDATES: usize = 4;
    const TIMEOUT_MS: i64 = 2000;

    fn new(start_seq: u32) -> Self {
        Self {
            start_seq,
            candidates: Vec::new(),
            first_seen: None,
        }
    }
}

/// Outcome of feeding a segment into `StreamBuffer::add_segment_with_probe`.
enum SegmentAddOutcome {
    /// Segment processed normally.
    Normal { overlap_trimmed: u64 },
    /// HelloProbe is still collecting candidates / waiting for 5 header bytes.
    Probing,
    /// HelloProbe committed a valid first segment.
    ProbeCommitted { rejected: u64, overlap_trimmed: u64 },
    /// HelloProbe hit its timeout or candidate cap without finding a valid header;
    /// caller should reset the cipher aligner to unsynced for tick-based resync.
    ProbeEscaped { rejected: u64 },
}

/// Buffer for accumulating and reordering TCP segments.
struct StreamBuffer {
    /// Ordered data ready for processing
    data: Vec<u8>,
    /// Expected next sequence number
    next_seq: u32,
    /// Out-of-order segments waiting to be processed, keyed by sequence number.
    /// Each entry records the capture timestamp of its arriving segment so a
    /// stale gap can be skipped on age (not just on count).
    pending: BTreeMap<u32, (chrono::DateTime<chrono::Utc>, Vec<u8>)>,
    /// Flag to skip until first non-MTU packet (mid-stream joins)
    waiting_for_start: bool,
    /// Largest payload size seen on this direction (for VPN-aware MSS detection)
    max_seen_payload: usize,
    /// Active first-packet HELLO probe (SYN-started outgoing streams only)
    hello_probe: Option<HelloProbe>,
    /// Maximum buffer size to prevent memory exhaustion (1MB)
    max_buffer_size: usize,
    /// Counter for consecutive invalid packet headers (for detecting stream corruption)
    consecutive_invalid: u32,
}

impl StreamBuffer {
    /// Maximum buffer size (1MB) - prevents runaway memory usage
    const MAX_BUFFER_SIZE: usize = 1024 * 1024;

    /// Maximum consecutive invalid headers before resetting the stream
    const MAX_CONSECUTIVE_INVALID: u32 = 100;

    /// Maximum out-of-order segments to buffer before assuming a segment was
    /// permanently lost and skipping the gap. When the capture itself drops a
    /// segment (e.g. under VPN/high load), the real TCP endpoint has already
    /// ACKed it, so it is never retransmitted on the wire we observe. Without
    /// a skip, `pending` would grow forever and the stream would stall.
    const MAX_PENDING_SEGMENTS: usize = 64;

    /// Maximum age of the oldest pending (out-of-order) segment before the gap
    /// in front of it is assumed permanently lost and skipped. This bounds
    /// recovery latency on low-traffic directions (often outgoing), which may
    /// take a long time to accumulate [`Self::MAX_PENDING_SEGMENTS`] segments.
    const GAP_MAX_AGE_MS: i64 = 1000;

    /// Minimum IPv4 TCP MSS (RFC 879) used as a floor when learning per-direction
    /// MTU size on mid-stream joins, so small outgoing packets (30–100 bytes) are
    /// never mistaken for full-MTU segments.
    const MIN_LEARNED_MSS: usize = 536;

    /// Standard Ethernet TCP MSS (1500 MTU - 40 IP/TCP headers).
    const ETHERNET_MSS: usize = 1460;

    fn new() -> Self {
        Self {
            data: Vec::with_capacity(64 * 1024),
            next_seq: 0,
            pending: BTreeMap::new(),
            waiting_for_start: true,
            max_seen_payload: 0,
            hello_probe: None,
            max_buffer_size: Self::MAX_BUFFER_SIZE,
            consecutive_invalid: 0,
        }
    }

    /// Check whether a 5-byte unencrypted RotMG header is plausible.
    /// Returns `(is_plausible, is_hello)`.
    fn classify_rotmg_header(header: &[u8; 5]) -> (bool, bool) {
        let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if size < PacketHeader::SIZE || size > 65535 {
            return (false, false);
        }
        let pkt_type = PacketType::from_id(header[4]);
        let is_plausible = pkt_type != PacketType::Unknown;
        let is_hello = is_plausible && pkt_type == PacketType::Hello;
        (is_plausible, is_hello)
    }

    /// Try to assemble the first 5 bytes starting at `start_seq` from a candidate
    /// segment plus any contiguous segments already in `pending`.
    fn assemble_probe_header(
        start_seq: u32,
        cand_seq: u32,
        cand_bytes: &[u8],
        pending: &BTreeMap<u32, (chrono::DateTime<chrono::Utc>, Vec<u8>)>,
    ) -> Option<[u8; 5]> {
        let behind = start_seq.wrapping_sub(cand_seq);
        if behind >= 0x8000_0000 {
            return None;
        }
        let offset = behind as usize;
        if offset >= cand_bytes.len() {
            return None;
        }
        let mut buf = [0u8; 5];
        let mut filled = 0usize;
        let slice = &cand_bytes[offset..];
        let take = slice.len().min(5);
        buf[..take].copy_from_slice(&slice[..take]);
        filled += take;
        let mut cursor = start_seq.wrapping_add(take as u32);

        while filled < 5 {
            // Find a pending segment covering `cursor` (preferring smallest overlap).
            let mut best: Option<(usize, &[u8])> = None;
            for (&pseq, (_, pbytes)) in pending {
                let pbehind = cursor.wrapping_sub(pseq);
                if pbehind < 0x8000_0000 {
                    let poff = pbehind as usize;
                    if poff < pbytes.len() {
                        match best {
                            None => best = Some((poff, pbytes.as_slice())),
                            Some((best_off, _)) if poff < best_off => {
                                best = Some((poff, pbytes.as_slice()))
                            }
                            _ => {}
                        }
                    }
                }
            }
            let (poff, pbytes) = best?;
            let rem = &pbytes[poff..];
            let n = rem.len().min(5 - filled);
            buf[filled..filled + n].copy_from_slice(&rem[..n]);
            filled += n;
            cursor = cursor.wrapping_add(n as u32);
        }

        Some(buf)
    }

    /// Feed a segment through `HelloProbe` if active, otherwise into normal
    /// overlap-aware reassembly.
    fn add_segment_with_probe(
        &mut self,
        seq: u32,
        payload: &[u8],
        timestamp: chrono::DateTime<chrono::Utc>,
    ) -> SegmentAddOutcome {
        if payload.is_empty() {
            return SegmentAddOutcome::Normal { overlap_trimmed: 0 };
        }

        if let Some(mut probe) = self.hello_probe.take() {
            let start_seq = probe.start_seq;
            let behind = start_seq.wrapping_sub(seq);
            if behind < 0x8000_0000 {
                if (behind as usize) < payload.len() {
                    // Covers `start_seq`: record as a competing candidate.
                    probe.first_seen.get_or_insert(timestamp);
                    if probe.candidates.len() < HelloProbe::MAX_CANDIDATES {
                        probe.candidates.push((seq, timestamp, payload.to_vec()));
                    }
                } else {
                    // Strictly behind `start_seq`: ignore, keep probing.
                    self.hello_probe = Some(probe);
                    return SegmentAddOutcome::Probing;
                }
            } else {
                // Strictly ahead of `start_seq`: buffer in `pending` and re-evaluate
                // existing candidates (handles `multisplit` at split-pos 1..4).
                probe.first_seen.get_or_insert(timestamp);
                self.pending.insert(seq, (timestamp, payload.to_vec()));
            }

            // Evaluate candidates: prefer `Hello`, else first plausible known type.
            let mut chosen_hello: Option<usize> = None;
            let mut chosen_plausible: Option<usize> = None;
            for (idx, (cseq, _, cbytes)) in probe.candidates.iter().enumerate() {
                if let Some(hdr) =
                    Self::assemble_probe_header(start_seq, *cseq, cbytes, &self.pending)
                {
                    let (is_plausible, is_hello) = Self::classify_rotmg_header(&hdr);
                    if is_hello && chosen_hello.is_none() {
                        chosen_hello = Some(idx);
                        break;
                    }
                    if is_plausible && chosen_plausible.is_none() {
                        chosen_plausible = Some(idx);
                    }
                }
            }

            if let Some(idx) = chosen_hello.or(chosen_plausible) {
                let rejected = (probe.candidates.len().saturating_sub(1)) as u64;
                let (cseq, _, cbytes) = probe.candidates.swap_remove(idx);
                let offset = start_seq.wrapping_sub(cseq) as usize;
                let tail = &cbytes[offset..];
                self.data.extend_from_slice(tail);
                self.next_seq = start_seq.wrapping_add(tail.len() as u32);
                let mut overlap_trimmed = offset as u64;
                overlap_trimmed += self.flush_pending();
                return SegmentAddOutcome::ProbeCommitted {
                    rejected,
                    overlap_trimmed,
                };
            }

            // Check escape hatch: timeout elapsed OR candidate cap full with no
            // valid header (only escape on cap if at least one candidate had >=5
            // bytes or all candidates are complete enough to judge).
            let timed_out = probe
                .first_seen
                .map(|t| {
                    timestamp.signed_duration_since(t).num_milliseconds() >= HelloProbe::TIMEOUT_MS
                })
                .unwrap_or(false);
            let cap_exhausted = probe.candidates.len() >= HelloProbe::MAX_CANDIDATES;

            if timed_out || cap_exhausted {
                let rejected = probe.candidates.len() as u64;
                self.data.clear();
                self.waiting_for_start = true;
                self.consecutive_invalid = 0;
                return SegmentAddOutcome::ProbeEscaped { rejected };
            }

            self.hello_probe = Some(probe);
            return SegmentAddOutcome::Probing;
        }

        let (_, overlap_trimmed) = self.add_segment_overlap(seq, payload, timestamp);
        SegmentAddOutcome::Normal { overlap_trimmed }
    }

    /// Add a segment to the buffer, handling out-of-order and overlapping delivery.
    ///
    /// Overlap policy is **first-received wins** (trimming the already-received
    /// prefix), matching RFC TCP receiver behavior. Correctness under anti-DPI
    /// tools relies on decoy exclusion (SYN-TTL/MD5 filter + `HelloProbe`)
    /// running before segments enter this buffer.
    #[cfg(test)]
    fn add_segment(
        &mut self,
        seq: u32,
        payload: &[u8],
        timestamp: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        self.add_segment_overlap(seq, payload, timestamp).0
    }

    fn add_segment_overlap(
        &mut self,
        seq: u32,
        payload: &[u8],
        timestamp: chrono::DateTime<chrono::Utc>,
    ) -> (bool, u64) {
        if payload.is_empty() {
            return (false, 0);
        }

        // Track largest observed segment size on this direction for VPN MSS awareness.
        if payload.len() > self.max_seen_payload {
            self.max_seen_payload = payload.len();
        }

        // Skip full-MTU packets at mid-stream start (supports both 1460 Ethernet
        // and smaller VPN MTUs like 1380 WireGuard / 1240 WARP, with an RFC-879
        // 536-byte floor so small outgoing packets are never treated as full-MTU).
        if self.waiting_for_start {
            let is_full_mtu = payload.len() >= Self::ETHERNET_MSS
                || (self.max_seen_payload >= Self::MIN_LEARNED_MSS
                    && payload.len() >= self.max_seen_payload);
            if !is_full_mtu {
                self.waiting_for_start = false;
                self.next_seq = seq;
            } else {
                return (false, 0);
            }
        }

        let expected = self.next_seq;

        if seq == expected {
            // Safety check: prevent buffer from growing too large
            if self.data.len() + payload.len() > self.max_buffer_size {
                tracing::warn!(
                    "[CAPTURE] Stream buffer overflow ({} + {} > {}), clearing buffer",
                    self.data.len(),
                    payload.len(),
                    self.max_buffer_size
                );
                self.data.clear();
                self.pending.clear();
                self.waiting_for_start = true;
                return (false, 0);
            }
            // This is the next expected segment
            self.data.extend_from_slice(payload);
            self.next_seq = seq.wrapping_add(payload.len() as u32);
            let trimmed = self.flush_pending();
            (true, trimmed)
        } else if seq.wrapping_sub(expected) < 0x8000_0000 {
            // Future segment (ahead of `expected` in wrap-safe sequence space) -
            // buffer it. Overwriting an existing entry at the same `seq` favors
            // a real segment arriving after an earlier future decoy.
            self.pending.insert(seq, (timestamp, payload.to_vec()));
            (false, 0)
        } else {
            // Behind `expected`: check for partial overlap (e.g. DPI `seqovl`
            // or overlapping TCP retransmission).
            let behind = expected.wrapping_sub(seq) as usize;
            if behind < payload.len() {
                let tail = &payload[behind..];
                if self.data.len() + tail.len() > self.max_buffer_size {
                    tracing::warn!(
                        "Stream buffer overflow ({} + {} > {}), clearing buffer",
                        self.data.len(),
                        tail.len(),
                        self.max_buffer_size
                    );
                    self.data.clear();
                    self.pending.clear();
                    self.waiting_for_start = true;
                    return (false, 0);
                }
                self.data.extend_from_slice(tail);
                self.next_seq = expected.wrapping_add(tail.len() as u32);
                let mut trimmed = behind as u64;
                trimmed += self.flush_pending();
                (true, trimmed)
            } else {
                // Pure old/duplicate segment completely behind `expected`
                (false, 0)
            }
        }
    }

    /// Flush any pending segments that are now contiguous with or overlap `next_seq`.
    ///
    /// Uses wrap-safe relative sequence comparisons rather than `BTreeMap` numeric
    /// ordering, which is wrong across the 2^32 sequence wrap. Returns the total
    /// number of overlapping bytes trimmed while flushing.
    fn flush_pending(&mut self) -> u64 {
        let mut total_trimmed = 0u64;
        loop {
            // Find a pending entry covering `self.next_seq` (exact match preferred,
            // i.e. smallest `behind`).
            let next = self.next_seq;
            let mut chosen: Option<(u32, usize)> = None;
            for (&seq, (_, payload)) in &self.pending {
                let behind = next.wrapping_sub(seq);
                if behind < 0x8000_0000 {
                    let overlap = behind as usize;
                    if overlap < payload.len() {
                        match chosen {
                            None => chosen = Some((seq, overlap)),
                            Some((_, best_ovl)) if overlap < best_ovl => {
                                chosen = Some((seq, overlap))
                            }
                            _ => {}
                        }
                    }
                }
            }

            let Some((seq, overlap)) = chosen else {
                break;
            };
            if let Some((_, payload)) = self.pending.remove(&seq) {
                let tail = &payload[overlap..];
                self.data.extend_from_slice(tail);
                self.next_seq = self.next_seq.wrapping_add(tail.len() as u32);
                total_trimmed += overlap as u64;
            }
        }

        // Drop any entry that now sits completely behind `next_seq` using a
        // wrap-safe relative comparison: keep only segments strictly ahead of it.
        let next = self.next_seq;
        self.pending
            .retain(|&seq, _| seq.wrapping_sub(next) < 0x8000_0000);
        total_trimmed
    }

    fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Recover from a permanently-lost segment by skipping the gap.
    ///
    /// A gap is skipped when either:
    /// * out-of-order segments pile up past [`Self::MAX_PENDING_SEGMENTS`]
    ///   (high-traffic directions fill quickly), or
    /// * the oldest pending segment has been waiting longer than
    ///   [`Self::GAP_MAX_AGE_MS`] (so sparse, low-traffic directions still
    ///   recover promptly without first accumulating 64 segments).
    ///
    /// In both cases a segment was almost certainly dropped by the capture and
    /// will never arrive, so `next_seq` is advanced to the earliest buffered
    /// segment and the stream resumes instead of stalling (and leaking memory).
    ///
    /// Skipping discards bytes and breaks RotMG packet framing, so the caller
    /// MUST reset the cipher aligner afterwards to force a fresh tick-based
    /// resync. Returns the number of bytes skipped, or `None` if no skip was
    /// needed. `now` is the timestamp of the segment currently being processed.
    fn try_skip_gap(&mut self, now: chrono::DateTime<chrono::Utc>) -> Option<u32> {
        if self.pending.is_empty() {
            return None;
        }

        let count_exceeded = self.pending.len() > Self::MAX_PENDING_SEGMENTS;
        // Oldest pending entry = largest age relative to `now`.
        let age_exceeded = self
            .pending
            .values()
            .map(|(ts, _)| now.signed_duration_since(*ts).num_milliseconds())
            .max()
            .map(|age| age >= Self::GAP_MAX_AGE_MS)
            .unwrap_or(false);

        if !count_exceeded && !age_exceeded {
            return None;
        }

        let next = match self.pending.first_key_value() {
            Some((&seq, _)) => seq,
            None => return None,
        };

        // Pick the earliest pending segment by TCP sequence distance (wrap-safe)
        // rather than numeric value, in case the sequence space wrapped past 2^32.
        let next = self
            .pending
            .keys()
            .copied()
            .min_by_key(|&seq| seq.wrapping_sub(self.next_seq))
            .unwrap_or(next);

        let skipped = next.wrapping_sub(self.next_seq);
        tracing::debug!(
            "[CAPTURE] Gap-skip: {} pending segments (count_exceeded={}, age_exceeded={}), advancing seq {} -> {} ({} bytes lost), resyncing",
            self.pending.len(),
            count_exceeded,
            age_exceeded,
            self.next_seq,
            next,
            skipped
        );

        // The bytes already buffered before the hole form an incomplete packet
        // that can never be completed (its tail is in the lost gap). Drop them.
        self.data.clear();
        self.next_seq = next;
        self.consecutive_invalid = 0;
        self.flush_pending();
        Some(skipped)
    }

    /// Record an invalid header and return true if stream should be reset.
    fn record_invalid_header(&mut self) -> bool {
        self.consecutive_invalid += 1;
        if self.consecutive_invalid >= Self::MAX_CONSECUTIVE_INVALID {
            tracing::warn!(
                "[CAPTURE] Stream appears corrupted ({} consecutive invalid headers), resetting",
                self.consecutive_invalid
            );
            self.data.clear();
            self.pending.clear();
            self.waiting_for_start = true;
            self.consecutive_invalid = 0;
            true
        } else {
            false
        }
    }

    /// Record a valid packet extraction (resets invalid counter).
    fn record_valid_packet(&mut self) {
        self.consecutive_invalid = 0;
    }
}

impl TcpReassembler {
    /// Create a new TCP reassembler.
    pub fn new() -> Self {
        Self {
            connections: HashMap::new(),
            ignored_connections: HashSet::new(),
            recently_closed: HashMap::new(),
            max_connections: 10,
            metrics: CaptureMetrics::new(),
        }
    }

    /// Create a new TCP reassembler with custom max connections.
    pub fn with_max_connections(max_connections: usize) -> Self {
        Self {
            connections: HashMap::new(),
            ignored_connections: HashSet::new(),
            recently_closed: HashMap::new(),
            max_connections,
            metrics: CaptureMetrics::new(),
        }
    }

    /// Process a parsed TCP segment, returning any complete RotMG packets
    /// extracted from the stream.
    pub fn process_segment(&mut self, segment: &TcpSegment) -> Vec<Packet> {
        let (key, is_incoming) = ConnectionKey::from_packet(
            segment.src_ip,
            segment.src_port,
            segment.dst_ip,
            segment.dst_port,
            ROTMG_PORT,
        );

        // Skip connections that have been marked as ignored (secondary game clients)
        if self.ignored_connections.contains(&key) {
            return Vec::new();
        }

        // Drop obvious outbound decoys with RFC 2385 MD5 option even before SYN handling.
        if !is_incoming && segment.has_md5sig {
            self.metrics.record_decoy_drop();
            tracing::debug!("Dropped outbound MD5-option decoy on {}", key);
            return Vec::new();
        }

        // Handle connection lifecycle based on TCP flags
        if segment.flags.is_syn_only() {
            // In non-exclusive multi-interface capture, a bridged/virtual adapter
            // (Hyper-V/WSL) may deliver a duplicate copy of the exact same SYN on
            // a different interface_id. Drop the duplicate instead of resetting.
            if let Some(existing) = self.connections.get(&key) {
                if existing.bound_interface_id != 0
                    && segment.interface_id != 0
                    && existing.bound_interface_id != segment.interface_id
                    && existing.outgoing_buffer.next_seq == segment.sequence.wrapping_add(1)
                {
                    return Vec::new();
                }
            }
            // Only replace the specific connection, not all connections.
            // Multiple game clients create separate connections that coexist
            // until we identify which is the main account (via HELLO packet).
            if self.connections.remove(&key).is_some() {
                tracing::debug!(
                    "[CAPTURE] Replacing existing connection on new SYN: {}",
                    key
                );
            }
            self.recently_closed.remove(&key);
            tracing::debug!(
                "[CAPTURE] New connection (SYN): {} - cipher will be synced",
                key
            );
            self.create_fresh_connection(
                key,
                segment.sequence,
                0,
                segment.ttl,
                segment.mss,
                segment.interface_id,
            );
            return Vec::new();
        }

        // Per-connection interface binding (deduplicates flows visible on more
        // than one adapter, e.g. Hyper-V/WSL vEthernet bridges).
        if segment.interface_id != 0 {
            if let Some(existing) = self.connections.get(&key) {
                if existing.bound_interface_id != 0
                    && existing.bound_interface_id != segment.interface_id
                {
                    return Vec::new();
                }
            }
        }

        if segment.flags.is_syn_ack() {
            if let Some(conn_data) = self.connections.get_mut(&key) {
                conn_data.connection.establish(
                    conn_data.outgoing_buffer.next_seq,
                    segment.sequence.wrapping_add(1),
                );
                conn_data.incoming_buffer.next_seq = segment.sequence.wrapping_add(1);
                conn_data.incoming_buffer.waiting_for_start = false;
                if let Some(mss) = segment.mss {
                    conn_data.incoming_buffer.max_seen_payload =
                        conn_data.incoming_buffer.max_seen_payload.max(mss as usize);
                }
                // Mark incoming cipher as synced since we caught the connection start
                conn_data.incoming_aligner.mark_synced();
                tracing::debug!(
                    "[CAPTURE] Connection established (SYN-ACK): {} - incoming cipher synced",
                    key
                );
            }
            return Vec::new();
        }

        // Per-connection outbound decoy filter (SYN-TTL baseline + MD5 option).
        // Runs BEFORE `is_terminating()` so forged low-TTL FIN/RST cannot tear
        // down the real connection.
        if !is_incoming {
            if let Some(conn_data) = self.connections.get_mut(&key) {
                if conn_data.is_outbound_decoy(segment) {
                    self.metrics.record_decoy_drop();
                    tracing::debug!(
                        "Dropped outbound decoy on {} (ttl={}, syn_ttl={:?}, md5={})",
                        key,
                        segment.ttl,
                        conn_data.syn_ttl,
                        segment.has_md5sig
                    );
                    return Vec::new();
                }
            }
        }

        if segment.flags.is_terminating() {
            tracing::debug!("[CAPTURE] Connection closing: {}", key);
            self.connections.remove(&key);
            self.ignored_connections.remove(&key);
            let now = std::time::Instant::now();
            self.recently_closed
                .retain(|_, closed_at| now.saturating_duration_since(*closed_at).as_secs() < 5);
            self.recently_closed.insert(key, now);
            self.refresh_sync_state();
            return Vec::new();
        }

        // Get or create connection for data packets
        let conn_data = match self.connections.get_mut(&key) {
            Some(c) => c,
            None => {
                // Don't create ghost connections for stray packets after FIN/RST
                if let Some(closed_at) = self.recently_closed.get(&key) {
                    if closed_at.elapsed().as_secs() < 5 {
                        return Vec::new();
                    }
                    self.recently_closed.remove(&key);
                }
                tracing::debug!("[CAPTURE] Mid-stream join: {}", key);
                self.create_connection(key, 0, 0, segment.interface_id);
                match self.connections.get_mut(&key) {
                    Some(c) => c,
                    None => return Vec::new(),
                }
            }
        };

        // Skip empty payloads (pure ACKs)
        if segment.payload.is_empty() {
            return Vec::new();
        }

        // Record first outbound payload timestamp on fresh SYN connections for
        // the HELLO-missing diagnostic.
        if !is_incoming && conn_data.is_fresh_syn {
            conn_data
                .first_outbound_payload_ts
                .get_or_insert(segment.timestamp);
        }

        // Add data to appropriate buffer
        let (buffer, aligner) = if is_incoming {
            (
                &mut conn_data.incoming_buffer,
                &mut conn_data.incoming_aligner,
            )
        } else {
            (
                &mut conn_data.outgoing_buffer,
                &mut conn_data.outgoing_aligner,
            )
        };

        // Add segment to buffer (handles HelloProbe, out-of-order, and overlaps)
        match buffer.add_segment_with_probe(segment.sequence, &segment.payload, segment.timestamp) {
            SegmentAddOutcome::Normal { overlap_trimmed } => {
                if overlap_trimmed > 0 {
                    self.metrics.record_overlap_trimmed(overlap_trimmed);
                }
            }
            SegmentAddOutcome::Probing => {
                // Still collecting HELLO candidates; don't extract or gap-skip yet.
            }
            SegmentAddOutcome::ProbeCommitted {
                rejected,
                overlap_trimmed,
            } => {
                if rejected > 0 {
                    self.metrics.record_hello_candidates_rejected(rejected);
                    tracing::debug!(
                        "HelloProbe committed on {} (rejected {} competing candidates)",
                        key,
                        rejected
                    );
                }
                if overlap_trimmed > 0 {
                    self.metrics.record_overlap_trimmed(overlap_trimmed);
                }
            }
            SegmentAddOutcome::ProbeEscaped { rejected } => {
                if rejected > 0 {
                    self.metrics.record_hello_candidates_rejected(rejected);
                }
                aligner.reset();
                self.metrics.record_resync_start();
                tracing::warn!(
                    "HelloProbe escaped on {} after {} rejected candidates; falling back to tick resync",
                    key,
                    rejected
                );
            }
        }

        // If a segment was permanently lost (e.g. dropped by the capture under
        // VPN/high load), skip the gap so the stream resumes instead of
        // stalling. Skipping breaks framing, so force the cipher to resync.
        if buffer.hello_probe.is_none() {
            if let Some(bytes_lost) = buffer.try_skip_gap(segment.timestamp) {
                aligner.reset();
                self.metrics.record_gap_skip(bytes_lost);
                self.metrics.record_resync_start();
                tracing::debug!(
                    "[CAPTURE] Cipher aligner reset after gap-skip; awaiting tick resync"
                );
            }
        }

        // Extract complete packets
        let mut packets = Vec::new();
        let mut newly_synced = false;
        let mut saw_hello = false;
        loop {
            let was_synced = aligner.is_synced();
            match Self::try_extract_packet_ex(buffer, aligner, is_incoming, segment.timestamp, &key)
            {
                ExtractResult::Packet(packet) => {
                    buffer.record_valid_packet();
                    if !is_incoming && packet.header.packet_type == PacketType::Hello {
                        saw_hello = true;
                    }
                    packets.push(packet);
                }
                ExtractResult::NeedMoreData => break,
                ExtractResult::InvalidHeader => {
                    // Track invalid headers and reset if too many
                    if buffer.record_invalid_header() {
                        // Stream was reset due to corruption, reset aligner too
                        aligner.reset();
                        self.metrics.record_resync_start();
                        tracing::warn!("[CAPTURE] Cipher reset due to stream corruption");
                    }
                }
                ExtractResult::Unsynced => {
                    if was_synced {
                        // Tick validation failed => cipher just lost sync
                        self.metrics.record_resync_start();
                    }
                    self.metrics.record_unsynced_drop();
                    break;
                }
                ExtractResult::SyncedSkip => {
                    buffer.record_valid_packet();
                    self.metrics.record_resync_success();
                    newly_synced = true;
                }
            }
        }

        if let Some(cd) = self.connections.get_mut(&key) {
            if newly_synced {
                cd.was_ever_synced = true;
            }
            if saw_hello {
                cd.hello_emitted = true;
                self.metrics.set_hello_missing(false);
            } else if cd.is_fresh_syn && !cd.hello_emitted && !cd.hello_missing_logged {
                if let Some(first_ts) = cd.first_outbound_payload_ts {
                    if segment
                        .timestamp
                        .signed_duration_since(first_ts)
                        .num_milliseconds()
                        >= 3000
                    {
                        cd.hello_missing_logged = true;
                        self.metrics.set_hello_missing(true);
                        tracing::warn!(
                            "[CAPTURE] No HELLO on fresh connection {}: candidates_rejected={}, decoys_dropped={}, overlap_bytes_trimmed={}",
                            key,
                            self.metrics.hello_candidates_rejected,
                            self.metrics.decoy_segments_dropped,
                            self.metrics.overlap_bytes_trimmed
                        );
                    }
                }
            }
        }

        // Aggregate sync state across all active non-ignored connections
        self.refresh_sync_state();
        self.metrics.log_if_needed();

        packets
    }

    /// Recompute the aggregate sync state from all active connections.
    ///
    /// Only considers connections that have been synced at least once (caught
    /// from SYN or successfully mid-stream synced). Mid-stream ghost
    /// connections that never synced are excluded.
    fn refresh_sync_state(&mut self) {
        let relevant: Vec<_> = self
            .connections
            .values()
            .filter(|c| c.was_ever_synced)
            .collect();
        if relevant.is_empty() {
            self.metrics.update_sync_state(true, true);
        } else {
            let (all_in, all_out) = relevant.iter().fold((true, true), |(in_s, out_s), conn| {
                (
                    in_s && conn.incoming_aligner.is_synced(),
                    out_s && conn.outgoing_aligner.is_synced(),
                )
            });
            self.metrics.update_sync_state(all_in, all_out);
        }
    }

    /// Create a new connection entry for a fresh connection (caught from SYN).
    /// The cipher is synced from the start.
    fn create_fresh_connection(
        &mut self,
        key: ConnectionKey,
        client_seq: u32,
        server_seq: u32,
        syn_ttl: u8,
        syn_mss: Option<u16>,
        interface_id: u16,
    ) {
        // Remove old connections if at limit
        if self.connections.len() >= self.max_connections {
            if let Some(old_key) = self.connections.keys().next().copied() {
                tracing::debug!("[CAPTURE] Removing old connection: {}", old_key);
                self.connections.remove(&old_key);
            }
        }

        let mut incoming_buffer = StreamBuffer::new();
        let mut outgoing_buffer = StreamBuffer::new();
        incoming_buffer.next_seq = server_seq;
        let first_out_seq = client_seq.wrapping_add(1);
        outgoing_buffer.next_seq = first_out_seq;
        // SYN fixes the first payload's position; a later segment may arrive
        // first, but it must not be interpreted as a fresh packet header.
        outgoing_buffer.waiting_for_start = false;
        outgoing_buffer.hello_probe = Some(HelloProbe::new(first_out_seq));
        if let Some(mss) = syn_mss {
            outgoing_buffer.max_seen_payload = mss as usize;
        }

        // Use synced aligners since we caught the connection from the start
        let conn_data = ConnectionData {
            connection: Connection::new(key),
            incoming_aligner: TickAligner::new_synced(RotmgKeys::INCOMING),
            outgoing_aligner: TickAligner::new_synced(RotmgKeys::OUTGOING),
            incoming_buffer,
            outgoing_buffer,
            was_ever_synced: true,
            is_fresh_syn: true,
            syn_ttl: if syn_ttl > 0 { Some(syn_ttl) } else { None },
            midstream_ttl_samples: Vec::new(),
            first_outbound_payload_ts: None,
            hello_emitted: false,
            hello_missing_logged: false,
            bound_interface_id: interface_id,
        };

        self.connections.insert(key, conn_data);
    }

    /// Create a new connection entry for mid-stream join (cipher not synced).
    fn create_connection(
        &mut self,
        key: ConnectionKey,
        client_seq: u32,
        server_seq: u32,
        interface_id: u16,
    ) {
        // Remove old connections if at limit
        if self.connections.len() >= self.max_connections {
            if let Some(old_key) = self.connections.keys().next().copied() {
                tracing::debug!("[CAPTURE] Removing old connection: {}", old_key);
                self.connections.remove(&old_key);
            }
        }

        let mut incoming_buffer = StreamBuffer::new();
        let mut outgoing_buffer = StreamBuffer::new();
        incoming_buffer.next_seq = server_seq;
        outgoing_buffer.next_seq = client_seq;

        // Cipher NOT synced - mid-stream join will use tick alignment
        let conn_data = ConnectionData {
            connection: Connection::new(key),
            incoming_aligner: TickAligner::new(RotmgKeys::INCOMING),
            outgoing_aligner: TickAligner::new(RotmgKeys::OUTGOING),
            incoming_buffer,
            outgoing_buffer,
            was_ever_synced: false,
            is_fresh_syn: false,
            syn_ttl: None,
            midstream_ttl_samples: Vec::new(),
            first_outbound_payload_ts: None,
            hello_emitted: false,
            hello_missing_logged: false,
            bound_interface_id: interface_id,
        };

        self.connections.insert(key, conn_data);
    }

    /// Try to extract a complete RotMG packet from the buffer (extended version).
    /// Returns detailed result for better error handling.
    ///
    /// RotMG packet format:
    /// - 4 bytes: packet size (big-endian u32, includes header)
    /// - 1 byte: packet type ID
    /// - N bytes: payload (where N = size - 5)
    fn try_extract_packet_ex(
        buffer: &mut StreamBuffer,
        aligner: &mut TickAligner,
        is_incoming: bool,
        timestamp: chrono::DateTime<chrono::Utc>,
        key: &ConnectionKey,
    ) -> ExtractResult {
        // Need at least header size (5 bytes)
        if buffer.data.len() < PacketHeader::SIZE {
            return ExtractResult::NeedMoreData;
        }

        // Header is NOT encrypted - read packet size and type
        let packet_size = u32::from_be_bytes([
            buffer.data[0],
            buffer.data[1],
            buffer.data[2],
            buffer.data[3],
        ]) as usize;
        let packet_type = buffer.data[4];

        // Validate packet size
        if packet_size < PacketHeader::SIZE || packet_size > 65535 {
            tracing::debug!(
                "[CAPTURE] Invalid packet size {}, buffer may be misaligned (buffer len: {})",
                packet_size,
                buffer.data.len()
            );
            // Skip one byte and try to resync
            buffer.data.remove(0);
            return ExtractResult::InvalidHeader;
        }

        // Check if we have the complete packet
        if buffer.data.len() < packet_size {
            return ExtractResult::NeedMoreData;
        }

        // If cipher is not synced, attempt alignment using tick packets
        if !aligner.is_synced() {
            // Check alignment with this packet
            let synced =
                aligner.check_alignment(&buffer.data[..packet_size], packet_size, packet_type);

            if !synced {
                // Not synced yet - discard this packet and continue looking
                buffer.data.drain(..packet_size);
                return ExtractResult::Unsynced;
            }
            // Just synced ON this packet. The aligner has advanced the cipher
            // PAST this packet's payload, so it must NOT be decrypted or emitted
            // (doing so yields garbage and over-advances the cipher, desyncing
            // every following packet). Consume it and resume on the next packet.
            tracing::debug!("[CAPTURE] Cipher synchronized mid-stream!");
            buffer.data.drain(..packet_size);
            return ExtractResult::SyncedSkip;
        }

        // Cipher is synced. For tick packets, validate the running tick counter
        // using a non-destructive fork BEFORE decrypting. On drift the aligner
        // resets itself; drop this packet without emitting and await a fresh
        // tick-based resync (subsequent buffered packets keep their plaintext
        // headers, so re-sync can still collect the next two ticks).
        if !aligner.validate_synced_tick(&buffer.data[..packet_size], packet_type) {
            buffer.data.drain(..packet_size);
            return ExtractResult::Unsynced;
        }

        // Cipher is synced - we can decrypt properly
        let cipher = match aligner.cipher_mut() {
            Some(c) => c,
            None => return ExtractResult::Unsynced,
        };

        // Extract the complete packet
        let tcp_sequence = buffer.next_seq.wrapping_sub(buffer.data.len() as u32);
        let mut packet_data: Vec<u8> = buffer.data.drain(..packet_size).collect();

        // Only decrypt the payload (bytes 5+), NOT the header
        if packet_data.len() > PacketHeader::SIZE {
            cipher.apply(&mut packet_data[PacketHeader::SIZE..]);
        }

        // Parse header from data (header is unencrypted)
        let header = match PacketHeader::parse(&packet_data) {
            Some(h) => h,
            None => return ExtractResult::InvalidHeader,
        };

        // Extract payload (everything after the 5-byte header, now decrypted)
        let payload = packet_data[PacketHeader::SIZE..].to_vec();

        // Build packet with direction info
        let (src_ip, dst_ip, src_port, dst_port) = if is_incoming {
            (
                key.server_ip,
                key.client_ip,
                key.server_port,
                key.client_port,
            )
        } else {
            (
                key.client_ip,
                key.server_ip,
                key.client_port,
                key.server_port,
            )
        };

        ExtractResult::Packet(Packet {
            timestamp,
            incoming: is_incoming,
            header,
            payload,
            src_ip,
            dst_ip,
            src_port,
            dst_port,
            tcp_sequence,
        })
    }

    /// Get the number of active connections.
    pub fn connection_count(&self) -> usize {
        self.connections.len()
    }

    /// Get statistics about pending out-of-order segments.
    pub fn pending_segments(&self) -> usize {
        self.connections
            .values()
            .map(|c| c.incoming_buffer.pending_count() + c.outgoing_buffer.pending_count())
            .sum()
    }

    /// Access the capture pipeline diagnostics.
    pub fn metrics(&self) -> &CaptureMetrics {
        &self.metrics
    }

    /// Mutable access to metrics (for the processor to inject pcap/queue stats).
    pub fn metrics_mut(&mut self) -> &mut CaptureMetrics {
        &mut self.metrics
    }

    /// Mark a connection as ignored. All future packets will be silently dropped.
    /// Used for multi-client isolation.
    pub fn ignore_connection(&mut self, key: &ConnectionKey) {
        self.connections.remove(key);
        self.ignored_connections.insert(*key);
    }

    /// Clear the ignored connections set.
    pub fn clear_ignored(&mut self) {
        self.ignored_connections.clear();
    }

    /// Get the number of ignored connections.
    pub fn ignored_count(&self) -> usize {
        self.ignored_connections.len()
    }

    /// Clear all connections and ignored set.
    pub fn clear(&mut self) {
        // Log session summary if any traffic was processed
        let m = &self.metrics;
        if m.gap_skips == 0
            && m.packets_dropped_unsynced == 0
            && m.queue_drops == 0
            && m.decoy_segments_dropped == 0
            && m.hello_candidates_rejected == 0
            && m.overlap_bytes_trimmed == 0
        {
            if m.resyncs > 0 {
                tracing::debug!(
                    "[CAPTURE] Session ended | gap-skips: 0 (0 bytes) | resyncs: {}/{} ok | \
                     dropped: 0 pkts | total unsynced: {}ms | queue drops: 0",
                    m.resyncs_ok,
                    m.resyncs,
                    m.total_unsync_duration_ms(),
                );
            } else {
                tracing::debug!("[CAPTURE] Session ended");
            }
        } else {
            tracing::info!(
                "[CAPTURE] Session ended | gap-skips: {} ({} bytes) | resyncs: {}/{} ok | \
                 dropped: {} pkts | total unsynced: {}ms | queue drops: {} | \
                 decoys: {} | hello-rejected: {} | overlap-trimmed: {}B",
                m.gap_skips,
                m.gap_bytes_lost,
                m.resyncs_ok,
                m.resyncs,
                m.packets_dropped_unsynced,
                m.total_unsync_duration_ms(),
                m.queue_drops,
                m.decoy_segments_dropped,
                m.hello_candidates_rejected,
                m.overlap_bytes_trimmed,
            );
        }
        self.connections.clear();
        self.ignored_connections.clear();
        self.recently_closed.clear();
        self.metrics.reset();
    }
}

impl Default for TcpReassembler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::super::parser::TcpFlags;
    use super::*;
    use std::net::Ipv4Addr;

    fn make_segment(
        src_ip: [u8; 4],
        src_port: u16,
        dst_ip: [u8; 4],
        dst_port: u16,
        seq: u32,
        flags: TcpFlags,
        payload: &[u8],
    ) -> TcpSegment {
        TcpSegment {
            src_ip: Ipv4Addr::from(src_ip),
            dst_ip: Ipv4Addr::from(dst_ip),
            src_port,
            dst_port,
            sequence: seq,
            acknowledgment: 0,
            flags,
            ttl: 128,
            has_md5sig: false,
            mss: None,
            interface_id: 0,
            payload: payload.to_vec(),
            timestamp: chrono::Utc::now(),
        }
    }

    #[test]
    fn test_connection_tracking() {
        let mut reassembler = TcpReassembler::new();

        // Simulate SYN
        let syn_flags = TcpFlags {
            syn: true,
            ack: false,
            ..Default::default()
        };
        let syn = make_segment(
            [192, 168, 1, 100],
            12345,
            [1, 2, 3, 4],
            ROTMG_PORT,
            1000,
            syn_flags,
            &[],
        );
        let packets = reassembler.process_segment(&syn);
        assert!(packets.is_empty());
        assert_eq!(reassembler.connection_count(), 1);

        // Simulate RST (connection close)
        let rst_flags = TcpFlags {
            rst: true,
            ..Default::default()
        };
        let rst = make_segment(
            [192, 168, 1, 100],
            12345,
            [1, 2, 3, 4],
            ROTMG_PORT,
            1001,
            rst_flags,
            &[],
        );
        let packets = reassembler.process_segment(&rst);
        assert!(packets.is_empty());
        assert_eq!(reassembler.connection_count(), 0);
    }

    #[test]
    fn test_stream_buffer_ordering() {
        let mut buffer = StreamBuffer::new();
        buffer.waiting_for_start = false;
        buffer.next_seq = 100;

        // Add in-order segment
        assert!(buffer.add_segment(100, &[1, 2, 3, 4], chrono::Utc::now()));
        assert_eq!(buffer.data, vec![1, 2, 3, 4]);
        assert_eq!(buffer.next_seq, 104);

        // Add out-of-order segment (future)
        assert!(!buffer.add_segment(110, &[11, 12, 13], chrono::Utc::now()));
        assert_eq!(buffer.pending_count(), 1);

        // Add missing segment
        assert!(buffer.add_segment(104, &[5, 6, 7, 8, 9, 10], chrono::Utc::now()));

        // Both should now be in the buffer
        assert_eq!(buffer.data, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]);
        assert_eq!(buffer.pending_count(), 0);
        assert_eq!(buffer.next_seq, 113);
    }

    #[test]
    fn test_stream_buffer_duplicates() {
        let mut buffer = StreamBuffer::new();
        buffer.waiting_for_start = false;
        buffer.next_seq = 100;

        // Add segment
        assert!(buffer.add_segment(100, &[1, 2, 3, 4], chrono::Utc::now()));

        // Add duplicate (should be ignored)
        assert!(!buffer.add_segment(100, &[1, 2, 3, 4], chrono::Utc::now()));
        assert_eq!(buffer.data, vec![1, 2, 3, 4]);
    }

    #[test]
    fn test_mtu_skip_at_start() {
        let mut buffer = StreamBuffer::new();

        // Large packet should be skipped
        let large_payload = vec![0u8; 1460];
        assert!(!buffer.add_segment(100, &large_payload, chrono::Utc::now()));
        assert!(buffer.data.is_empty());
        assert!(buffer.waiting_for_start);

        // Small packet should trigger sync
        assert!(buffer.add_segment(200, &[1, 2, 3], chrono::Utc::now()));
        assert!(!buffer.waiting_for_start);
        assert_eq!(buffer.data, vec![1, 2, 3]);
        assert_eq!(buffer.next_seq, 203);
    }

    #[test]
    fn test_gap_skip_no_skip_below_threshold() {
        let mut buffer = StreamBuffer::new();
        buffer.waiting_for_start = false;
        buffer.next_seq = 100;

        // A few out-of-order segments (a real gap) should NOT trigger a skip.
        let now = chrono::Utc::now();
        for i in 0..10u32 {
            let seq = 1000 + i * 10;
            buffer.add_segment(seq, &[i as u8; 10], now);
        }
        assert_eq!(buffer.pending_count(), 10);
        assert!(buffer.try_skip_gap(now).is_none());
        // next_seq is untouched while we wait for the gap to be filled.
        assert_eq!(buffer.next_seq, 100);
    }

    #[test]
    fn test_gap_skip_recovers_after_lost_segment() {
        let mut buffer = StreamBuffer::new();
        buffer.waiting_for_start = false;
        buffer.next_seq = 100;

        // Simulate a permanently-lost segment at seq 100: every later segment
        // piles up in `pending` because the hole is never filled.
        let now = chrono::Utc::now();
        let count = StreamBuffer::MAX_PENDING_SEGMENTS as u32 + 5;
        for i in 0..count {
            let seq = 1000 + i * 10;
            buffer.add_segment(seq, &[1u8; 10], now);
        }
        assert_eq!(buffer.pending_count(), count as usize);

        // The pile-up triggers a gap-skip to the earliest buffered segment.
        assert!(buffer.try_skip_gap(now).is_some());
        assert_eq!(buffer.next_seq, 1000 + count * 10);
        assert_eq!(buffer.pending_count(), 0);
        // Stream resumed: the earliest buffered run was flushed into data.
        assert_eq!(buffer.data.len(), count as usize * 10);
    }

    #[test]
    fn test_gap_skip_age_based_recovery() {
        let mut buffer = StreamBuffer::new();
        buffer.waiting_for_start = false;
        buffer.next_seq = 100;

        // A single out-of-order segment forms a gap (seq 100 is missing).
        let arrived = chrono::Utc::now();
        assert!(!buffer.add_segment(1000, &[1u8; 10], arrived));
        assert_eq!(buffer.pending_count(), 1);

        // Far below the count threshold, but the gap has persisted past the age
        // threshold -> skip so a sparse direction still recovers.
        let now = arrived + chrono::Duration::milliseconds(StreamBuffer::GAP_MAX_AGE_MS + 50);
        assert!(buffer.try_skip_gap(now).is_some());
        assert_eq!(buffer.next_seq, 1010);
        assert_eq!(buffer.pending_count(), 0);
    }

    #[test]
    fn test_gap_skip_fresh_below_count_and_age_no_skip() {
        let mut buffer = StreamBuffer::new();
        buffer.waiting_for_start = false;
        buffer.next_seq = 100;

        let arrived = chrono::Utc::now();
        for i in 0..5u32 {
            buffer.add_segment(1000 + i * 10, &[i as u8; 10], arrived);
        }
        assert_eq!(buffer.pending_count(), 5);

        // Below the count threshold and still within the age window -> no skip.
        let now = arrived + chrono::Duration::milliseconds(StreamBuffer::GAP_MAX_AGE_MS - 100);
        assert!(buffer.try_skip_gap(now).is_none());
        assert_eq!(buffer.next_seq, 100);
    }

    #[test]
    fn test_flush_pending_across_seq_wrap() {
        let mut buffer = StreamBuffer::new();
        buffer.waiting_for_start = false;

        // Start next_seq just below the u32 wrap boundary.
        let base = u32::MAX - 4; // 0xFFFF_FFFB
        buffer.next_seq = base;

        let now = chrono::Utc::now();

        // Future segment B sits at base+5, which wraps around to 0. It must be
        // recognised as ahead of `base` (not behind) and buffered.
        let seq_b = base.wrapping_add(5);
        assert_eq!(seq_b, 0, "test setup: B straddles the wrap boundary");
        assert!(!buffer.add_segment(seq_b, &[9, 9, 9, 9], now));
        assert_eq!(buffer.pending_count(), 1);

        // In-order segment A fills the gap; flush must then pull B across the
        // wrap in the correct order despite its numerically-smaller key.
        assert!(buffer.add_segment(base, &[1, 2, 3, 4, 5], now));
        assert_eq!(buffer.data, vec![1, 2, 3, 4, 5, 9, 9, 9, 9]);
        assert_eq!(buffer.pending_count(), 0);
        assert_eq!(buffer.next_seq, seq_b.wrapping_add(4));
    }

    /// Build a wire-encoded RotMG packet (unencrypted 5-byte header + RC4-encrypted payload).
    fn encode_rotmg_packet(
        cipher: &mut crate::crypto::RC4Cipher,
        pkt_type: PacketType,
        payload: &[u8],
    ) -> Vec<u8> {
        let total_size = (PacketHeader::SIZE + payload.len()) as u32;
        let mut wire = Vec::with_capacity(total_size as usize);
        wire.extend_from_slice(&total_size.to_be_bytes());
        wire.push(pkt_type.id());
        let mut enc = payload.to_vec();
        cipher.apply(&mut enc);
        wire.extend_from_slice(&enc);
        wire
    }

    fn make_syn(seq: u32, ttl: u8) -> TcpSegment {
        let mut seg = make_segment(
            [192, 168, 1, 100],
            54321,
            [52, 1, 2, 3],
            ROTMG_PORT,
            seq,
            TcpFlags {
                syn: true,
                ..Default::default()
            },
            &[],
        );
        seg.ttl = ttl;
        seg
    }

    fn make_out_data(
        seq: u32,
        payload: &[u8],
        ttl: u8,
        ts: chrono::DateTime<chrono::Utc>,
    ) -> TcpSegment {
        let mut seg = make_segment(
            [192, 168, 1, 100],
            54321,
            [52, 1, 2, 3],
            ROTMG_PORT,
            seq,
            TcpFlags {
                ack: true,
                psh: true,
                ..Default::default()
            },
            payload,
        );
        seg.ttl = ttl;
        seg.timestamp = ts;
        seg
    }

    #[test]
    fn test_overlap_direct_and_out_of_order_and_wrap() {
        let now = chrono::Utc::now();

        // 1. Direct partial overlap (seqovl): first-received bytes win.
        let mut buf = StreamBuffer::new();
        buf.waiting_for_start = false;
        buf.next_seq = 100;
        assert_eq!(
            buf.add_segment_overlap(100, &[1, 2, 3, 4, 5], now),
            (true, 0)
        );
        // Overlapping segment starts at 102 with decoy bytes [99, 99, 99] in [102..105]
        // and real continuation [6, 7, 8] in [105..108].
        assert_eq!(
            buf.add_segment_overlap(102, &[99, 99, 99, 6, 7, 8], now),
            (true, 3)
        );
        assert_eq!(buf.data, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(buf.next_seq, 108);

        // 2. Out-of-order overlap (seqovl + disorder): [102..108] arrives first.
        let mut buf2 = StreamBuffer::new();
        buf2.waiting_for_start = false;
        buf2.next_seq = 100;
        assert_eq!(
            buf2.add_segment_overlap(102, &[99, 99, 99, 6, 7, 8], now),
            (false, 0)
        );
        assert_eq!(
            buf2.add_segment_overlap(100, &[1, 2, 3, 4, 5], now),
            (true, 3)
        );
        assert_eq!(buf2.data, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(buf2.pending_count(), 0);
        assert_eq!(buf2.next_seq, 108);

        // 3. Partial overlap across u32::MAX wrap boundary.
        let mut buf3 = StreamBuffer::new();
        buf3.waiting_for_start = false;
        let base = u32::MAX - 2; // 0xFFFF_FFFD
        buf3.next_seq = base;
        assert_eq!(
            buf3.add_segment_overlap(base, &[1, 2, 3, 4], now),
            (true, 0)
        );
        // next_seq is now 1; segment starts at u32::MAX (-2 behind next_seq) with len 5.
        assert_eq!(
            buf3.add_segment_overlap(u32::MAX, &[88, 88, 5, 6, 7], now),
            (true, 2)
        );
        assert_eq!(buf3.data, vec![1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(buf3.next_seq, 4);
    }

    #[test]
    fn test_learned_mss_midstream_vpn_and_small_outgoing() {
        let now = chrono::Utc::now();

        // WARP-like 1240-byte MTU: full segments skipped, smaller trailing segment syncs.
        let mut buf = StreamBuffer::new();
        let warp_full = vec![0xAA; 1240];
        assert!(!buf.add_segment(1000, &warp_full, now));
        assert!(buf.waiting_for_start);
        assert!(!buf.add_segment(2240, &warp_full, now));
        assert!(buf.waiting_for_start);
        assert!(buf.add_segment(3480, &[1, 2, 3, 4, 5], now));
        assert!(!buf.waiting_for_start);
        assert_eq!(buf.next_seq, 3485);

        // Quiet outgoing stream with 40-byte packets (< 536 RFC-879 floor) syncs immediately.
        let mut small_buf = StreamBuffer::new();
        let small = vec![0xBB; 40];
        assert!(small_buf.add_segment(500, &small, now));
        assert!(!small_buf.waiting_for_start);
        assert_eq!(small_buf.next_seq, 540);
    }

    #[test]
    fn test_hello_probe_rejects_fake_tls_and_zero_fake_then_emits_real_hello() {
        let mut reassembler = TcpReassembler::new();
        let now = chrono::Utc::now();

        // Fresh SYN (client ISN = 1000, first payload seq = 1001)
        reassembler.process_segment(&make_syn(1000, 128));

        // 1. Fake TLS ClientHello at seq=1001 with normal TTL (simulates badsum fooling)
        let fake_tls = [0x16, 0x03, 0x01, 0x02, 0x00, 0x01, 0x00, 0x01, 0xFC];
        assert!(reassembler
            .process_segment(&make_out_data(1001, &fake_tls, 128, now))
            .is_empty());

        // 2. Zero-filled fake at seq=1001 (zapret default unknown-protocol fake)
        let fake_zero = [0u8; 32];
        assert!(reassembler
            .process_segment(&make_out_data(1001, &fake_zero, 128, now))
            .is_empty());

        // 3. Real encrypted HELLO + follow-up packet
        let mut out_cipher = crate::crypto::RC4Cipher::new(RotmgKeys::OUTGOING);
        let hello_plain = b"fake-hello-payload-data";
        let hello_wire = encode_rotmg_packet(&mut out_cipher, PacketType::Hello, hello_plain);
        let next_plain = b"follow-up-move";
        let next_wire = encode_rotmg_packet(&mut out_cipher, PacketType::Move, next_plain);

        let pkts = reassembler.process_segment(&make_out_data(1001, &hello_wire, 128, now));
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].header.packet_type, PacketType::Hello);
        assert_eq!(pkts[0].payload, hello_plain);
        assert_eq!(reassembler.metrics().hello_candidates_rejected, 2);

        // Verify RC4 cipher stayed in sync for the next packet!
        let next_seq = 1001 + hello_wire.len() as u32;
        let pkts2 = reassembler.process_segment(&make_out_data(next_seq, &next_wire, 128, now));
        assert_eq!(pkts2.len(), 1);
        assert_eq!(pkts2[0].header.packet_type, PacketType::Move);
        assert_eq!(pkts2[0].payload, next_plain);
    }

    #[test]
    fn test_hello_probe_multisplit_with_interleaved_fake_and_seqovl() {
        let mut reassembler = TcpReassembler::new();
        let now = chrono::Utc::now();
        reassembler.process_segment(&make_syn(2000, 128));

        let mut out_cipher = crate::crypto::RC4Cipher::new(RotmgKeys::OUTGOING);
        let hello_plain = b"split-hello-payload";
        let hello_wire = encode_rotmg_packet(&mut out_cipher, PacketType::Hello, hello_plain);

        // Real fragment 1: first 2 bytes ([0x00, 0x00]) at seq=2001
        assert!(reassembler
            .process_segment(&make_out_data(2001, &hello_wire[..2], 128, now))
            .is_empty());

        // Interleaved fake TLS at seq=2001
        let fake_tls = [0x16, 0x03, 0x01, 0x00, 0x20, 0xAA, 0xBB];
        assert!(reassembler
            .process_segment(&make_out_data(2001, &fake_tls, 128, now))
            .is_empty());

        // Real fragment 2: bytes [2..] at seq=2003 (goes to `pending`, triggering
        // HelloProbe re-evaluation!)
        let pkts = reassembler.process_segment(&make_out_data(2003, &hello_wire[2..], 128, now));
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].header.packet_type, PacketType::Hello);
        assert_eq!(pkts[0].payload, hello_plain);
        assert_eq!(reassembler.metrics().hello_candidates_rejected, 1);
    }

    #[test]
    fn test_hello_probe_accepts_non_hello_known_type() {
        let mut reassembler = TcpReassembler::new();
        let now = chrono::Utc::now();
        reassembler.process_segment(&make_syn(3000, 128));

        let mut out_cipher = crate::crypto::RC4Cipher::new(RotmgKeys::OUTGOING);
        let ping_wire = encode_rotmg_packet(&mut out_cipher, PacketType::Ping, &[1, 2, 3, 4]);
        let pkts = reassembler.process_segment(&make_out_data(3001, &ping_wire, 128, now));
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].header.packet_type, PacketType::Ping);
        assert_eq!(pkts[0].payload, &[1, 2, 3, 4]);
    }

    #[test]
    fn test_hello_probe_escape_hatch_on_timeout_and_missing_hello_diagnostic() {
        let mut reassembler = TcpReassembler::new();
        let t0 = chrono::Utc::now();
        reassembler.process_segment(&make_syn(4000, 128));

        // Invalid garbage at t=0
        let garbage = [0xFF, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA];
        assert!(reassembler
            .process_segment(&make_out_data(4001, &garbage, 128, t0))
            .is_empty());
        assert_eq!(reassembler.metrics().resyncs, 0);

        // Past 2s HelloProbe timeout -> escape hatch fires, resets aligner
        let t2 = t0 + chrono::Duration::milliseconds(2500);
        assert!(reassembler
            .process_segment(&make_out_data(4001, &garbage, 128, t2))
            .is_empty());
        assert!(reassembler.metrics().resyncs >= 1);
        assert!(!reassembler.metrics().hello_missing_detected);

        // Past 3s without HELLO -> diagnostic flag set
        let t3 = t0 + chrono::Duration::milliseconds(3500);
        assert!(reassembler
            .process_segment(&make_out_data(4010, &garbage, 128, t3))
            .is_empty());
        assert!(reassembler.metrics().hello_missing_detected);
    }

    #[test]
    fn test_decoy_filter_syn_ttl_md5sig_and_forged_rst() {
        let mut reassembler = TcpReassembler::new();
        let now = chrono::Utc::now();

        // SYN with Windows default TTL=128
        reassembler.process_segment(&make_syn(5000, 128));
        assert_eq!(reassembler.connection_count(), 1);

        // Outbound autottl decoy (TTL=15, well below 128-4) -> dropped
        let decoy = make_out_data(5001, &[0x16, 0x03, 0x01, 0x00, 0x10], 15, now);
        assert!(reassembler.process_segment(&decoy).is_empty());
        assert_eq!(reassembler.metrics().decoy_segments_dropped, 1);

        // Outbound forged RST with low TTL=10 -> dropped, connection stays alive!
        let mut forged_rst = make_segment(
            [192, 168, 1, 100],
            54321,
            [52, 1, 2, 3],
            ROTMG_PORT,
            5001,
            TcpFlags {
                rst: true,
                ..Default::default()
            },
            &[],
        );
        forged_rst.ttl = 10;
        assert!(reassembler.process_segment(&forged_rst).is_empty());
        assert_eq!(reassembler.connection_count(), 1);
        assert_eq!(reassembler.metrics().decoy_segments_dropped, 2);

        // Outbound md5sig decoy with normal TTL=128 -> dropped
        let mut md5_decoy = make_out_data(5001, &[0x16, 0x03, 0x01, 0x00, 0x10], 128, now);
        md5_decoy.has_md5sig = true;
        assert!(reassembler.process_segment(&md5_decoy).is_empty());
        assert_eq!(reassembler.metrics().decoy_segments_dropped, 3);

        // Inbound packet with low TTL=3 is NOT dropped (only outbound is filtered)
        let mut syn_ack = make_segment(
            [52, 1, 2, 3],
            ROTMG_PORT,
            [192, 168, 1, 100],
            54321,
            9000,
            TcpFlags {
                syn: true,
                ack: true,
                ..Default::default()
            },
            &[],
        );
        syn_ack.ttl = 3;
        reassembler.process_segment(&syn_ack);
        assert_eq!(reassembler.metrics().decoy_segments_dropped, 3);

        // Real HELLO with TTL=128 succeeds cleanly!
        let mut out_cipher = crate::crypto::RC4Cipher::new(RotmgKeys::OUTGOING);
        let hello_wire = encode_rotmg_packet(&mut out_cipher, PacketType::Hello, b"real-hello");
        let pkts = reassembler.process_segment(&make_out_data(5001, &hello_wire, 128, now));
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].header.packet_type, PacketType::Hello);
        assert_eq!(pkts[0].payload, b"real-hello");
    }

    #[test]
    fn test_per_connection_interface_binding_dedup_and_vpn_switch() {
        let mut reassembler = TcpReassembler::new();
        let now = chrono::Utc::now();

        // Connection 1 arrives on interface 1 (e.g. Ethernet), and a duplicate copy
        // of the same SYN + HELLO arrives on interface 2 (e.g. Hyper-V bridge).
        let mut syn1 = make_syn(6000, 128);
        syn1.interface_id = 1;
        let mut syn1_dup = syn1.clone();
        syn1_dup.interface_id = 2;
        reassembler.process_segment(&syn1);
        reassembler.process_segment(&syn1_dup);
        assert_eq!(reassembler.connection_count(), 1);

        let mut out_cipher = crate::crypto::RC4Cipher::new(RotmgKeys::OUTGOING);
        let hello_wire = encode_rotmg_packet(&mut out_cipher, PacketType::Hello, b"conn1-hello");
        let mut data1 = make_out_data(6001, &hello_wire, 128, now);
        data1.interface_id = 1;
        let mut data1_dup = data1.clone();
        data1_dup.interface_id = 2;

        // Interface 1 delivers HELLO; interface 2 duplicate is dropped cleanly.
        assert_eq!(reassembler.process_segment(&data1).len(), 1);
        assert!(reassembler.process_segment(&data1_dup).is_empty());

        // FIN on interface 2 (unbound) does NOT close the connection; FIN on interface 1 does.
        let mut fin2 = make_segment(
            [192, 168, 1, 100],
            54321,
            [52, 1, 2, 3],
            ROTMG_PORT,
            6001 + hello_wire.len() as u32,
            TcpFlags {
                fin: true,
                ack: true,
                ..Default::default()
            },
            &[],
        );
        fin2.interface_id = 2;
        reassembler.process_segment(&fin2);
        assert_eq!(reassembler.connection_count(), 1);

        let mut fin1 = fin2.clone();
        fin1.interface_id = 1;
        reassembler.process_segment(&fin1);
        assert_eq!(reassembler.connection_count(), 0);

        // Connection 2 opens on interface 3 (e.g. hot-added VPN TUN adapter)
        // with a new client port -> freely binds to interface 3 and emits HELLO!
        let mut syn2 = make_segment(
            [10, 0, 0, 2],
            40000,
            [198, 51, 100, 2],
            ROTMG_PORT,
            7000,
            TcpFlags {
                syn: true,
                ..Default::default()
            },
            &[],
        );
        syn2.interface_id = 3;
        reassembler.process_segment(&syn2);

        let mut out_cipher2 = crate::crypto::RC4Cipher::new(RotmgKeys::OUTGOING);
        let hello2 = encode_rotmg_packet(&mut out_cipher2, PacketType::Hello, b"vpn-hello");
        let mut data2 = make_segment(
            [10, 0, 0, 2],
            40000,
            [198, 51, 100, 2],
            ROTMG_PORT,
            7001,
            TcpFlags {
                ack: true,
                psh: true,
                ..Default::default()
            },
            &hello2,
        );
        data2.interface_id = 3;
        let pkts2 = reassembler.process_segment(&data2);
        assert_eq!(pkts2.len(), 1);
        assert_eq!(pkts2[0].header.packet_type, PacketType::Hello);
        assert_eq!(pkts2[0].payload, b"vpn-hello");
    }
}

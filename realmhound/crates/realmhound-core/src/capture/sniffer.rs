//! Packet sniffer for capturing network traffic.

use super::{error::CaptureError, interface::NetworkInterface, ROTMG_PORT};
use pcap::{Active, Capture};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Capacity of the bounded capture queue, in packets.
///
/// At a few thousand packets/sec (typical under a VPN with smaller MTUs) this
/// gives roughly 1-2 seconds of cushion to absorb brief GUI-frame stalls before
/// the queue starts dropping. Large enough to ride out hitches, small enough to
/// bound worst-case memory if the consumer fully stalls.
pub const DEFAULT_QUEUE_CAPACITY: usize = 4096;

/// Maximum packet size captured by libpcap and accepted by the Linux helper protocol.
///
/// This is libpcap's maximum snapshot length for ordinary link-layer captures.
pub(crate) const MAX_CAPTURE_FRAME: usize = 262_144;

/// Packet framing, with stable identifiers used in `.rhcap` version 2 files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketFormat {
    /// Ethernet II, including VLAN-tagged frames.
    Ethernet,
    /// IP packets without a link-layer header.
    RawIp,
    /// DLT_NULL: a native-endian, four-byte address family followed by IP.
    Loopback,
    /// DLT_LOOP: a network-endian, four-byte address family followed by IP.
    LoopbackNetwork,
    /// Linux cooked capture v1 (the `any` device).
    LinuxSll,
    /// Linux cooked capture v2.
    LinuxSll2,
}

impl PacketFormat {
    /// Return the stable identifier used by capture protocols and files.
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::Ethernet => 0,
            Self::RawIp => 1,
            Self::Loopback => 2,
            Self::LoopbackNetwork => 3,
            Self::LinuxSll => 4,
            Self::LinuxSll2 => 5,
        }
    }

    /// Decode a stable identifier used by capture protocols and files.
    pub(crate) const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Ethernet),
            1 => Some(Self::RawIp),
            2 => Some(Self::Loopback),
            3 => Some(Self::LoopbackNetwork),
            4 => Some(Self::LinuxSll),
            5 => Some(Self::LinuxSll2),
            _ => None,
        }
    }

    fn from_linktype(linktype: pcap::Linktype) -> Result<Self, CaptureError> {
        match linktype {
            pcap::Linktype::ETHERNET => Ok(Self::Ethernet),
            // Windows reports DLT_RAW (12), whereas pcap's RAW constant is LINKTYPE_RAW (101).
            pcap::Linktype(12) | pcap::Linktype::RAW | pcap::Linktype::IPV4 => Ok(Self::RawIp),
            pcap::Linktype::NULL => Ok(Self::Loopback),
            pcap::Linktype::LOOP => Ok(Self::LoopbackNetwork),
            pcap::Linktype(113) => Ok(Self::LinuxSll),
            pcap::Linktype(276) => Ok(Self::LinuxSll2),
            _ => Err(CaptureError::UnsupportedLinkType(linktype.0)),
        }
    }
}

/// Configuration for the packet sniffer.
#[derive(Debug, Clone, PartialEq)]
pub struct SnifferConfig {
    /// Read timeout in milliseconds
    pub timeout_ms: i32,
    /// Buffer size in bytes
    pub buffer_size: i32,
    /// Whether to capture in promiscuous mode
    pub promiscuous: bool,
    /// BPF filter expression (auto-generated if None)
    pub filter: Option<String>,
}

impl Default for SnifferConfig {
    fn default() -> Self {
        Self {
            timeout_ms: 100,
            // 4MB per-adapter kernel capture buffer: holds tens of seconds of
            // RotMG traffic (even under VPNs with smaller MTUs) while keeping
            // non-exclusive multi-interface capture memory bounded on Windows
            // hosts with many virtual adapters (Docker/WSL/Hyper-V/VPNs).
            buffer_size: 4 * 1024 * 1024,
            promiscuous: false,
            filter: None,
        }
    }
}

/// Packet sniffer that captures RotMG traffic.
pub struct Sniffer {
    capture: Capture<Active>,
    interface_name: String,
    packet_format: PacketFormat,
    interface_id: u16,
}

/// Map a failure to open a capture device.
///
/// Windows surfaces a missing or admin-restricted Npcap from `Device::list`, so
/// a failure here really is about this one adapter. Elsewhere the kernel
/// capture devices are root-only by default and *every* interface fails here
/// instead, which is a setup problem rather than a bad adapter.
fn classify_open_error(name: &str, error: pcap::Error) -> CaptureError {
    #[cfg(not(windows))]
    {
        let text = error.to_string().to_ascii_lowercase();
        if text.contains("permission") || text.contains("operation not permitted") {
            return CaptureError::NpcapNotInstalled;
        }
    }

    CaptureError::InterfaceOpenFailed {
        name: name.to_string(),
        reason: error.to_string(),
    }
}

impl Sniffer {
    /// Create a new sniffer on the specified interface.
    ///
    /// # Errors
    ///
    /// Returns an error if the interface cannot be opened, its packet format
    /// is unsupported, or the filter cannot be applied.
    pub fn new(interface: &NetworkInterface, config: SnifferConfig) -> Result<Self, CaptureError> {
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut capture = Capture::from_device(interface.name.as_str())
            .map_err(|e| CaptureError::InterfaceOpenFailed {
                name: interface.name.clone(),
                reason: e.to_string(),
            })?
            .snaplen(MAX_CAPTURE_FRAME as i32)
            .timeout(config.timeout_ms)
            .buffer_size(config.buffer_size)
            .promisc(config.promiscuous)
            .open()
            .map_err(|e| classify_open_error(&interface.name, e))?;

        #[cfg(target_os = "linux")]
        if capture.get_datalink() == pcap::Linktype(113) {
            let _ = capture.set_datalink(pcap::Linktype(276));
        }

        let linktype = capture.get_datalink();
        let packet_format = PacketFormat::from_linktype(linktype)?;
        let mut sniffer = Self {
            capture,
            interface_name: interface.name.clone(),
            packet_format,
            interface_id: 0,
        };

        // Apply BPF filter for RotMG traffic
        let filter = config
            .filter
            .unwrap_or_else(|| format!("tcp port {ROTMG_PORT}"));
        sniffer.set_filter(&filter)?;

        tracing::debug!(
            "[CAPTURE] Capture format on {}: {:?} (link type {})",
            interface.display_name(),
            packet_format,
            linktype.0
        );
        Ok(sniffer)
    }

    /// Tag captured packets with a non-zero interface identifier for
    /// per-connection deduplication in multi-interface capture.
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn with_interface_id(mut self, id: u16) -> Self {
        self.interface_id = id;
        self
    }

    /// Set a BPF filter on the capture.
    fn set_filter(&mut self, filter: &str) -> Result<(), CaptureError> {
        self.capture
            .filter(filter, true)
            .map_err(|e| CaptureError::FilterFailed(e.to_string()))
    }

    /// Get the next packet from the capture.
    ///
    /// Returns `None` if the read timed out with no packet available.
    pub fn next_packet(&mut self) -> Result<Option<RawPacket>, CaptureError> {
        match self.capture.next_packet() {
            Ok(packet) => {
                let ts = packet.header.ts;
                let timestamp =
                    chrono::DateTime::from_timestamp(ts.tv_sec as i64, (ts.tv_usec * 1000) as u32)
                        .unwrap_or_default();
                Ok(Some(RawPacket {
                    timestamp,
                    packet_format: self.packet_format,
                    interface_id: self.interface_id,
                    #[cfg(feature = "latency-diagnostics")]
                    enqueued_at: None,
                    data: packet.data.to_vec(),
                }))
            }
            Err(pcap::Error::TimeoutExpired) => Ok(None),
            Err(e) => Err(CaptureError::CaptureError(e.to_string())),
        }
    }

    /// Get the name of the interface being captured.
    pub fn interface_name(&self) -> &str {
        &self.interface_name
    }

    /// Get capture statistics (received / dropped / interface-dropped counts).
    ///
    /// `dropped` counts packets dropped because the kernel capture buffer was
    /// full - a sign the consumer can't keep up or the buffer is too small.
    pub fn stats(&mut self) -> Option<pcap::Stat> {
        self.capture.stats().ok()
    }
}

/// Log pcap drop statistics when new drops are observed.
///
/// Packets dropped by the kernel capture buffer cause TCP stream gaps that
/// desync the cipher, so surfacing them helps diagnose flaky captures.
fn log_capture_stats(
    sniffer: &mut Sniffer,
    last_dropped: &mut u32,
    last_if_dropped: &mut u32,
    queue_dropped: u64,
    last_queue_dropped: &mut u64,
) {
    if let Some(stats) = sniffer.stats() {
        if stats.dropped > *last_dropped || stats.if_dropped > *last_if_dropped {
            tracing::warn!(
                "[CAPTURE] Capture drops detected: {} kernel-dropped, {} iface-dropped, {} received \
                 (the kernel capture buffer may be too small or the consumer too slow)",
                stats.dropped,
                stats.if_dropped,
                stats.received
            );
            *last_dropped = stats.dropped;
            *last_if_dropped = stats.if_dropped;
        }
    }
    if queue_dropped > *last_queue_dropped {
        tracing::warn!(
            "[CAPTURE] Capture queue overflow: {} packets dropped (oldest-first) because the GUI \
             consumer fell behind (queue capacity {})",
            queue_dropped,
            DEFAULT_QUEUE_CAPACITY
        );
        *last_queue_dropped = queue_dropped;
    }
}

/// A raw captured packet.
#[derive(Debug, Clone)]
pub struct RawPacket {
    /// Timestamp when the packet was captured
    pub timestamp: chrono::DateTime<chrono::Utc>,
    /// Framing of `data`, reported by the capture interface.
    pub packet_format: PacketFormat,
    /// Stable identifier for the capture interface that delivered this packet
    /// (`0` for single-interface, Linux `any`, or legacy `.rhcap` v1/v2 files).
    pub interface_id: u16,
    /// Monotonic timestamp recorded immediately before capture-queue insertion.
    #[cfg(feature = "latency-diagnostics")]
    pub enqueued_at: Option<std::time::Instant>,
    /// Raw packet data including headers
    pub data: Vec<u8>,
}

impl RawPacket {
    /// Get the timestamp as a Duration since Unix epoch.
    pub fn timestamp_duration(&self) -> Duration {
        Duration::from_secs(self.timestamp.timestamp() as u64)
            + Duration::from_nanos(self.timestamp.timestamp_subsec_nanos() as u64)
    }
}

/// Shared state of the bounded, drop-oldest capture queue.
struct QueueInner {
    buf: VecDeque<RawPacket>,
    capacity: usize,
    /// Total packets dropped because the queue was full.
    dropped: u64,
}

struct PacketQueue {
    inner: Mutex<QueueInner>,
    /// Signalled whenever a packet is pushed or the last producer drops, so a
    /// blocked `PacketReceiver::recv_timeout` can wake to drain or observe close.
    not_empty: Condvar,
    /// Number of live `PacketSender`s. When this reaches zero the capture has
    /// fully ended, which the consumer uses to detect disconnect.
    producers: AtomicUsize,
    /// Cleared when the `PacketReceiver` is dropped, signalling producers to stop.
    consumer_alive: AtomicBool,
}

/// Sending half of the bounded capture queue.
///
/// Pushing never blocks: when the queue is full the *oldest* packet is evicted
/// and counted, so the capture thread can keep draining pcap (blocking it would
/// stall libpcap and cause kernel-buffer drops). Cloning registers an additional
/// producer; the queue is considered closed once all senders have been dropped.
pub struct PacketSender {
    queue: Arc<PacketQueue>,
}

impl PacketSender {
    /// Push a packet, evicting the oldest if the queue is at capacity.
    ///
    /// Returns `Err(())` if the consumer has been dropped (capture should stop).
    pub fn send(&self, packet: RawPacket) -> Result<(), ()> {
        if !self.queue.consumer_alive.load(Ordering::Acquire) {
            return Err(());
        }
        #[cfg(feature = "latency-diagnostics")]
        let packet = {
            let mut packet = packet;
            packet.enqueued_at = Some(std::time::Instant::now());
            packet
        };
        let mut inner = self.queue.inner.lock().unwrap();
        if inner.buf.len() >= inner.capacity {
            inner.buf.pop_front();
            inner.dropped += 1;
        }
        inner.buf.push_back(packet);
        drop(inner);
        // Wake a consumer blocked in `recv_timeout`.
        self.queue.not_empty.notify_one();
        Ok(())
    }

    /// Total packets dropped so far due to a full queue.
    pub fn dropped(&self) -> u64 {
        self.queue.inner.lock().unwrap().dropped
    }
}

impl Clone for PacketSender {
    fn clone(&self) -> Self {
        self.queue.producers.fetch_add(1, Ordering::AcqRel);
        Self {
            queue: self.queue.clone(),
        }
    }
}

impl Drop for PacketSender {
    fn drop(&mut self) {
        // Decrement the producer count and notify under the queue lock so a
        // consumer parked in `recv_timeout` cannot miss the close transition.
        // The wait predicate reads `producers`, so the state change must be
        // synchronized with the same mutex the condvar uses: holding `inner`
        // here means the consumer either hasn't yet checked the predicate (and
        // will observe `producers == 0`) or is already parked (and will be woken).
        let _guard = self.queue.inner.lock().unwrap();
        self.queue.producers.fetch_sub(1, Ordering::AcqRel);
        self.queue.not_empty.notify_all();
    }
}

/// Result of draining the capture queue.
pub struct DrainResult {
    /// Packets drained (up to the requested maximum).
    pub packets: Vec<RawPacket>,
    /// True when all producers have exited and the queue is now empty,
    /// i.e. the capture has fully ended.
    pub closed: bool,
    /// Number of packets still buffered after this drain.
    pub queue_remaining: usize,
}

/// Receiving half of the bounded capture queue.
pub struct PacketReceiver {
    queue: Arc<PacketQueue>,
}

impl PacketReceiver {
    /// Drain up to `max` packets without blocking.
    ///
    /// The returned `closed` flag is computed while holding the queue lock and
    /// is only true once every producer has exited *and* the buffer is empty,
    /// so any buffered packets are always delivered before disconnect is reported.
    pub fn drain(&self, max: usize) -> DrainResult {
        let mut inner = self.queue.inner.lock().unwrap();
        let n = max.min(inner.buf.len());
        let packets: Vec<RawPacket> = inner.buf.drain(..n).collect();
        let closed = inner.buf.is_empty() && self.queue.producers.load(Ordering::Acquire) == 0;
        let queue_remaining = inner.buf.len();
        DrainResult {
            packets,
            closed,
            queue_remaining,
        }
    }

    /// Block until at least one packet is available, the capture closes, or
    /// `timeout` elapses, then drain up to `max` packets.
    ///
    /// Unlike [`drain`], this parks the calling thread on a `Condvar` instead of
    /// busy-polling, so a worker can sit idle until the capture thread pushes.
    /// The `closed` flag is only true once every producer has exited *and* the
    /// buffer is drained, so buffered packets are always delivered first.
    pub fn recv_timeout(&self, max: usize, timeout: Duration) -> DrainResult {
        let mut inner = self.queue.inner.lock().unwrap();
        if inner.buf.is_empty() && self.queue.producers.load(Ordering::Acquire) != 0 {
            let queue = &self.queue;
            let (guard, _) = queue
                .not_empty
                .wait_timeout_while(inner, timeout, |q| {
                    q.buf.is_empty() && queue.producers.load(Ordering::Acquire) != 0
                })
                .unwrap();
            inner = guard;
        }
        let n = max.min(inner.buf.len());
        let packets: Vec<RawPacket> = inner.buf.drain(..n).collect();
        let closed = inner.buf.is_empty() && self.queue.producers.load(Ordering::Acquire) == 0;
        let queue_remaining = inner.buf.len();
        DrainResult {
            packets,
            closed,
            queue_remaining,
        }
    }

    /// Total packets dropped by the queue (oldest evicted when full).
    pub fn dropped(&self) -> u64 {
        self.queue.inner.lock().unwrap().dropped
    }
}

impl Drop for PacketReceiver {
    fn drop(&mut self) {
        self.queue.consumer_alive.store(false, Ordering::Release);
    }
}

/// Create a bounded, drop-oldest capture queue with the given capacity.
///
/// The returned sender counts as the first producer; clone it for each capture
/// thread and drop the original once all threads have been spawned.
pub fn packet_channel(capacity: usize) -> (PacketSender, PacketReceiver) {
    let queue = Arc::new(PacketQueue {
        inner: Mutex::new(QueueInner {
            buf: VecDeque::with_capacity(capacity),
            capacity,
            dropped: 0,
        }),
        not_empty: Condvar::new(),
        producers: AtomicUsize::new(1),
        consumer_alive: AtomicBool::new(true),
    });
    (
        PacketSender {
            queue: queue.clone(),
        },
        PacketReceiver { queue },
    )
}

/// Handle for controlling a running capture.
#[derive(Clone)]
pub struct CaptureHandle {
    /// Flag to signal the capture loop to stop
    stop_flag: Arc<AtomicBool>,
    /// Display name of the interface most recently delivering RotMG traffic.
    active_interface: Arc<Mutex<Option<String>>>,
    #[cfg(target_os = "linux")]
    linux_child: Option<Arc<Mutex<std::process::Child>>>,
}

impl CaptureHandle {
    /// Create a new capture handle.
    fn new() -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
            active_interface: Arc::new(Mutex::new(None)),
            #[cfg(target_os = "linux")]
            linux_child: None,
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn with_linux_child(child: Arc<Mutex<std::process::Child>>) -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
            active_interface: Arc::new(Mutex::new(None)),
            linux_child: Some(child),
        }
    }

    /// Most recently active interface name (updates dynamically when VPN/TUN
    /// adapters take over traffic).
    pub fn active_interface(&self) -> Option<String> {
        self.active_interface.lock().ok().and_then(|g| g.clone())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn set_active_interface(&self, name: &str, format: PacketFormat) {
        record_active_interface(&self.active_interface, name, format);
    }

    /// Stop the capture loop.
    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        #[cfg(target_os = "linux")]
        if let Some(child) = &self.linux_child {
            if let Ok(mut child) = child.lock() {
                let _ = child.kill();
            }
        }
    }

    /// Check if stop has been requested.
    pub fn is_stopped(&self) -> bool {
        self.stop_flag.load(Ordering::SeqCst)
    }
}

/// Check whether a raw packet is an incoming non-RST RotMG server segment.
///
/// Used to detect which adapter is actually carrying live game traffic without
/// flapping on outbound TCP retransmissions from a dying pre-VPN socket.
pub(super) fn is_live_server_packet(packet: &RawPacket) -> bool {
    crate::stream::parse_tcp_segment(packet)
        .is_some_and(|seg| seg.src_port == ROTMG_PORT && !seg.flags.rst)
}

/// Update the active capture interface and log on initial detection or switch.
pub(super) fn record_active_interface(
    active_interface: &Mutex<Option<String>>,
    name: &str,
    format: PacketFormat,
) {
    if let Ok(mut active) = active_interface.lock() {
        match active.as_deref() {
            Some(prev) if prev == name => {}
            Some(prev) => {
                tracing::info!(
                    "[CAPTURE] Active interface changed: {} -> {} ({:?})",
                    prev,
                    name,
                    format
                );
                *active = Some(name.to_string());
            }
            None => {
                tracing::info!("[CAPTURE] Active interface: {} ({:?})", name, format);
                *active = Some(name.to_string());
            }
        }
    }
}

/// Start capturing packets in a background thread.
///
/// Returns a [`CaptureHandle`] to control the capture and a receiver for packets.
pub fn start_capture(
    interface: &NetworkInterface,
    config: SnifferConfig,
) -> Result<(CaptureHandle, PacketReceiver), CaptureError> {
    let mut sniffer = Sniffer::new(interface, config)?;
    tracing::info!(
        "[CAPTURE] Active interface: {} ({:?})",
        interface.display_name(),
        sniffer.packet_format
    );
    let handle = CaptureHandle::new();
    let stop_flag = handle.stop_flag.clone();

    // Bounded, drop-oldest queue: the capture thread never blocks (so the kernel
    // capture buffer doesn't drop), but worst-case memory stays bounded if the
    // GUI stalls.
    let (tx, rx) = packet_channel(DEFAULT_QUEUE_CAPACITY);

    // Spawn capture thread
    std::thread::spawn(move || {
        tracing::debug!("[CAPTURE] Capture thread started");

        let mut last_dropped = 0u32;
        let mut last_if_dropped = 0u32;
        let mut last_queue_dropped = 0u64;
        let mut packet_count = 0u64;
        while !stop_flag.load(Ordering::SeqCst) {
            match sniffer.next_packet() {
                Ok(Some(packet)) => {
                    if tx.send(packet).is_err() {
                        // Receiver dropped, stop capturing
                        tracing::warn!("[CAPTURE] Packet receiver dropped, stopping capture");
                        break;
                    }
                    packet_count += 1;
                    if packet_count % 5000 == 0 {
                        log_capture_stats(
                            &mut sniffer,
                            &mut last_dropped,
                            &mut last_if_dropped,
                            tx.dropped(),
                            &mut last_queue_dropped,
                        );
                    }
                }
                Ok(None) => {
                    // Timeout, continue loop
                }
                Err(e) => {
                    tracing::error!("[CAPTURE] Capture error: {}", e);
                    break;
                }
            }
        }

        tracing::debug!("[CAPTURE] Capture thread stopped");
    });

    Ok((handle, rx))
}

/// Start capturing packets across all interfaces (non-exclusive) with
/// background hot-add for newly appearing VPN/TUN adapters.
///
/// On Windows/macOS, all interfaces remain open into the shared queue (each
/// packet is tagged with a unique `interface_id` so the reassembler can bind
/// each TCP connection to its first-seen interface without losing traffic when
/// a VPN/TUN adapter toggles). A background thread polls
/// [`NetworkInterface::list_all`] every 5 seconds to hot-add new adapters
/// without restarting capture.
pub fn start_capture_auto_detect(
    interfaces: &[NetworkInterface],
    config: SnifferConfig,
) -> Result<
    (
        CaptureHandle,
        PacketReceiver,
        tokio::sync::oneshot::Receiver<String>,
    ),
    CaptureError,
> {
    #[cfg(target_os = "linux")]
    {
        // Linux captures on libpcap's `any` device so VPN and loopback traffic is
        // not missed; REALMHOUND_CAPTURE_INTERFACE narrows it to one interface.
        let _ = interfaces;
        return super::linux_helper::start(&config);
    }
    #[cfg(not(target_os = "linux"))]
    {
        use std::collections::HashSet;
        use std::sync::atomic::AtomicU16;

        if interfaces.is_empty() {
            return Err(CaptureError::NoInterfaces);
        }

        let handle = CaptureHandle::new();
        let stop_flag = handle.stop_flag.clone();
        let active_interface_name = handle.active_interface.clone();

        // Bounded, drop-oldest queue (see start_capture). The template `tx` keeps the
        // producer count >= 1 while threads are being spawned; each thread gets a clone
        // and the template is dropped afterwards so `closed` only fires once every
        // surviving capture thread has exited.
        let (tx, rx) = packet_channel(DEFAULT_QUEUE_CAPACITY);

        // Channel to report the first active interface detected (kept for callers
        // that await the initial detection; `handle.active_interface()` tracks
        // subsequent interface switches dynamically).
        let (detected_tx, detected_rx) = tokio::sync::oneshot::channel();
        let detected_tx = Arc::new(Mutex::new(Some(detected_tx)));
        let last_active_id = Arc::new(AtomicU16::new(0));
        let next_iface_id = Arc::new(AtomicU16::new(1));
        let open_interfaces: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));

        // Validate every interface's format before spawning capture threads.
        let mut sniffers = Vec::new();
        // Remembered so a machine that simply isn't set up for capture reports the
        // fix instead of a bare "no interfaces found".
        let mut setup_error = None;

        for interface in interfaces {
            // Windows VPN and loopback capture devices need not advertise an active IPv4 address.
            if !cfg!(windows) && !interface.is_likely_active() {
                tracing::debug!(
                    "[CAPTURE] Skipping interface {} (no active IPv4)",
                    interface.display_name()
                );
                continue;
            }

            match Sniffer::new(interface, config.clone()) {
                Ok(sniffer) => {
                    let iface_id = alloc_interface_id(&next_iface_id);
                    let sniffer = sniffer.with_interface_id(iface_id);
                    open_interfaces
                        .lock()
                        .unwrap()
                        .insert(interface.name.clone());
                    sniffers.push((
                        sniffer,
                        iface_id,
                        interface.name.clone(),
                        interface.display_name().to_string(),
                    ));
                }
                Err(e) => {
                    tracing::warn!(
                        "[CAPTURE] Failed to open {} for capture: {}",
                        interface.display_name(),
                        e
                    );
                    if matches!(e, CaptureError::NpcapNotInstalled) {
                        setup_error = Some(e);
                    }
                }
            }
        }

        if sniffers.is_empty() {
            return Err(setup_error.unwrap_or(CaptureError::NoInterfaces));
        }

        let count = sniffers.len();
        for (sniffer, iface_id, sys_name, display_name) in sniffers {
            spawn_interface_thread(
                sniffer,
                iface_id,
                sys_name,
                display_name,
                stop_flag.clone(),
                tx.clone(),
                detected_tx.clone(),
                active_interface_name.clone(),
                last_active_id.clone(),
                open_interfaces.clone(),
            );
        }

        // Background interface hot-add poller (runs off the UI thread): checks
        // `NetworkInterface::list_all()` every 5s and opens any newly appeared
        // VPN/TUN adapters without restarting existing sniffers.
        {
            let stop_flag = stop_flag.clone();
            let tx = tx.clone();
            let detected_tx = detected_tx.clone();
            let active_interface_name = active_interface_name.clone();
            let last_active_id = last_active_id.clone();
            let next_iface_id = next_iface_id.clone();
            let open_interfaces = open_interfaces.clone();
            let poll_config = config.clone();
            std::thread::spawn(move || {
                hot_add_interfaces_loop(
                    poll_config,
                    stop_flag,
                    tx,
                    detected_tx,
                    active_interface_name,
                    last_active_id,
                    next_iface_id,
                    open_interfaces,
                );
            });
        }

        // Drop the template sender so only the per-thread + poller clones keep the queue open.
        drop(tx);

        tracing::debug!(
            "[CAPTURE] Non-exclusive capture started on {} interfaces (with 5s hot-add polling)",
            count
        );

        Ok((handle, rx, detected_rx))
    }
}

/// Allocate a non-zero `u16` interface identifier (0 is reserved for legacy/single-interface).
#[cfg(not(target_os = "linux"))]
fn alloc_interface_id(counter: &std::sync::atomic::AtomicU16) -> u16 {
    loop {
        let id = counter.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

/// Spawn a non-exclusive capture thread for a single interface.
#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn spawn_interface_thread(
    sniffer: Sniffer,
    iface_id: u16,
    sys_name: String,
    display_name: String,
    stop_flag: Arc<AtomicBool>,
    tx: PacketSender,
    detected_tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<String>>>>,
    active_interface_name: Arc<Mutex<Option<String>>>,
    last_active_id: Arc<std::sync::atomic::AtomicU16>,
    open_interfaces: Arc<Mutex<std::collections::HashSet<String>>>,
) {
    tracing::debug!(
        "[CAPTURE] Started sniffer on {} (id={})",
        display_name,
        iface_id
    );
    std::thread::spawn(move || {
        capture_on_interface_non_exclusive(
            sniffer,
            iface_id,
            display_name,
            stop_flag,
            tx,
            detected_tx,
            active_interface_name,
            last_active_id,
        );
        if let Ok(mut set) = open_interfaces.lock() {
            set.remove(&sys_name);
        }
    });
}

/// Non-exclusive capture loop for a single interface.
#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn capture_on_interface_non_exclusive(
    mut sniffer: Sniffer,
    iface_id: u16,
    display_name: String,
    stop_flag: Arc<AtomicBool>,
    tx: PacketSender,
    detected_tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<String>>>>,
    active_interface_name: Arc<Mutex<Option<String>>>,
    last_active_id: Arc<std::sync::atomic::AtomicU16>,
) {
    let mut last_dropped = 0u32;
    let mut last_if_dropped = 0u32;
    let mut last_queue_dropped = 0u64;
    let mut packet_count = 0u64;

    while !stop_flag.load(Ordering::SeqCst) {
        match sniffer.next_packet() {
            Ok(Some(packet)) => {
                if last_active_id.load(Ordering::Relaxed) != iface_id
                    && is_live_server_packet(&packet)
                {
                    last_active_id.store(iface_id, Ordering::Relaxed);
                    record_active_interface(
                        &active_interface_name,
                        &display_name,
                        packet.packet_format,
                    );
                    if let Ok(mut guard) = detected_tx.lock() {
                        if let Some(ch) = guard.take() {
                            let _ = ch.send(display_name.clone());
                        }
                    }
                }

                if tx.send(packet).is_err() {
                    tracing::debug!(
                        "[CAPTURE] Packet receiver dropped; stopping sniffer on {}",
                        display_name
                    );
                    return;
                }
                packet_count += 1;
                if packet_count % 5000 == 0 {
                    log_capture_stats(
                        &mut sniffer,
                        &mut last_dropped,
                        &mut last_if_dropped,
                        tx.dropped(),
                        &mut last_queue_dropped,
                    );
                }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(
                    "[CAPTURE] Interface {} (id={}) capture ended: {}",
                    display_name,
                    iface_id,
                    e
                );
                return;
            }
        }
    }
    tracing::debug!(
        "[CAPTURE] Capture stopped on {} (id={})",
        display_name,
        iface_id
    );
}

/// Periodically poll for newly appeared network interfaces (e.g. VPN/TUN
/// adapters created after launch) and attach sniffers without restarting.
#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn hot_add_interfaces_loop(
    config: SnifferConfig,
    stop_flag: Arc<AtomicBool>,
    tx: PacketSender,
    detected_tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<String>>>>,
    active_interface_name: Arc<Mutex<Option<String>>>,
    last_active_id: Arc<std::sync::atomic::AtomicU16>,
    next_iface_id: Arc<std::sync::atomic::AtomicU16>,
    open_interfaces: Arc<Mutex<std::collections::HashSet<String>>>,
) {
    const POLL_INTERVAL_MS: u64 = 5000;
    const SLEEP_SLICE_MS: u64 = 250;

    while !stop_flag.load(Ordering::SeqCst) {
        let mut waited = 0;
        while waited < POLL_INTERVAL_MS {
            if stop_flag.load(Ordering::SeqCst) || !tx.queue.consumer_alive.load(Ordering::Acquire)
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(SLEEP_SLICE_MS));
            waited += SLEEP_SLICE_MS;
        }
        if stop_flag.load(Ordering::SeqCst) || !tx.queue.consumer_alive.load(Ordering::Acquire) {
            return;
        }

        let Ok(interfaces) = NetworkInterface::list_all() else {
            continue;
        };
        for interface in interfaces {
            if stop_flag.load(Ordering::SeqCst) {
                return;
            }
            if !cfg!(windows) && !interface.is_likely_active() {
                continue;
            }
            let already_open = open_interfaces
                .lock()
                .map(|set| set.contains(&interface.name))
                .unwrap_or(true);
            if already_open {
                continue;
            }
            match Sniffer::new(&interface, config.clone()) {
                Ok(sniffer) => {
                    let iface_id = alloc_interface_id(&next_iface_id);
                    let sniffer = sniffer.with_interface_id(iface_id);
                    if let Ok(mut set) = open_interfaces.lock() {
                        set.insert(interface.name.clone());
                    }
                    tracing::debug!(
                        "[CAPTURE] Hot-added newly appeared interface {} (id={})",
                        interface.display_name(),
                        iface_id
                    );
                    spawn_interface_thread(
                        sniffer,
                        iface_id,
                        interface.name.clone(),
                        interface.display_name().to_string(),
                        stop_flag.clone(),
                        tx.clone(),
                        detected_tx.clone(),
                        active_interface_name.clone(),
                        last_active_id.clone(),
                        open_interfaces.clone(),
                    );
                }
                Err(e) => {
                    tracing::debug!(
                        "[CAPTURE] Hot-add skipped {} ({})",
                        interface.display_name(),
                        e
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_format_codes_round_trip() {
        for (format, code) in [
            (PacketFormat::Ethernet, 0),
            (PacketFormat::RawIp, 1),
            (PacketFormat::Loopback, 2),
            (PacketFormat::LoopbackNetwork, 3),
            (PacketFormat::LinuxSll, 4),
            (PacketFormat::LinuxSll2, 5),
        ] {
            assert_eq!(format.code(), code);
            assert_eq!(PacketFormat::from_code(code), Some(format));
        }
        assert_eq!(PacketFormat::from_code(u8::MAX), None);
    }

    #[test]
    fn recognizes_supported_linktypes() {
        for (linktype, expected) in [
            (pcap::Linktype::ETHERNET, PacketFormat::Ethernet),
            (pcap::Linktype(12), PacketFormat::RawIp),
            (pcap::Linktype::RAW, PacketFormat::RawIp),
            (pcap::Linktype::IPV4, PacketFormat::RawIp),
            (pcap::Linktype::NULL, PacketFormat::Loopback),
            (pcap::Linktype::LOOP, PacketFormat::LoopbackNetwork),
            (pcap::Linktype(113), PacketFormat::LinuxSll),
            (pcap::Linktype(276), PacketFormat::LinuxSll2),
        ] {
            assert_eq!(PacketFormat::from_linktype(linktype).unwrap(), expected);
        }
    }

    #[test]
    fn rejects_unsupported_linktypes() {
        assert!(matches!(
            PacketFormat::from_linktype(pcap::Linktype(999)),
            Err(CaptureError::UnsupportedLinkType(999))
        ));
    }

    fn raw(byte: u8) -> RawPacket {
        RawPacket {
            timestamp: chrono::Utc::now(),
            packet_format: PacketFormat::Ethernet,
            interface_id: 0,
            #[cfg(feature = "latency-diagnostics")]
            enqueued_at: None,
            data: vec![byte],
        }
    }

    #[test]
    fn queue_delivers_in_order() {
        let (tx, rx) = packet_channel(8);
        tx.send(raw(1)).unwrap();
        tx.send(raw(2)).unwrap();
        let result = rx.drain(10);
        assert_eq!(result.packets.len(), 2);
        assert_eq!(result.packets[0].data, vec![1]);
        assert_eq!(result.packets[1].data, vec![2]);
        assert!(!result.closed); // sender still alive
        assert_eq!(tx.dropped(), 0);
    }

    #[test]
    fn queue_drops_oldest_on_overflow() {
        let (tx, rx) = packet_channel(2);
        tx.send(raw(1)).unwrap();
        tx.send(raw(2)).unwrap();
        tx.send(raw(3)).unwrap(); // evicts oldest (1)
        assert_eq!(tx.dropped(), 1);
        let result = rx.drain(10);
        assert_eq!(result.packets.len(), 2);
        assert_eq!(result.packets[0].data, vec![2]);
        assert_eq!(result.packets[1].data, vec![3]);
    }

    #[test]
    fn drain_respects_max() {
        let (tx, rx) = packet_channel(8);
        for i in 0..5 {
            tx.send(raw(i)).unwrap();
        }
        let first = rx.drain(3);
        assert_eq!(first.packets.len(), 3);
        assert_eq!(first.queue_remaining, 2);
        assert_eq!(rx.drain(10).packets.len(), 2);
    }

    #[cfg(feature = "latency-diagnostics")]
    #[test]
    fn send_stamps_enqueue_time_at_queue_boundary() {
        let (tx, rx) = packet_channel(1);
        let before = std::time::Instant::now();
        tx.send(raw(1)).unwrap();
        let packet = rx.drain(1).packets.pop().unwrap();
        assert!(packet.enqueued_at.is_some_and(|at| at >= before));
    }

    #[test]
    fn closed_only_after_all_producers_drop_and_drained() {
        let (tx, rx) = packet_channel(8);
        let tx2 = tx.clone();
        tx.send(raw(1)).unwrap();
        drop(tx);
        // One producer remains, so not closed even though buffer will empty.
        let r = rx.drain(10);
        assert_eq!(r.packets.len(), 1);
        assert!(!r.closed);
        drop(tx2);
        // All producers gone and buffer empty => closed.
        let r = rx.drain(10);
        assert!(r.packets.is_empty());
        assert!(r.closed);
    }

    #[test]
    fn buffered_packets_delivered_before_closed() {
        let (tx, rx) = packet_channel(8);
        tx.send(raw(42)).unwrap();
        drop(tx);
        // Last producer gone but a packet is still buffered: deliver it AND
        // report closed in the same drain.
        let r = rx.drain(10);
        assert_eq!(r.packets.len(), 1);
        assert_eq!(r.packets[0].data, vec![42]);
        assert!(r.closed);
    }

    #[test]
    fn send_fails_after_receiver_dropped() {
        let (tx, rx) = packet_channel(8);
        drop(rx);
        assert!(tx.send(raw(1)).is_err());
    }

    #[test]
    fn recv_timeout_returns_immediately_when_data_buffered() {
        let (tx, rx) = packet_channel(8);
        tx.send(raw(7)).unwrap();
        let start = std::time::Instant::now();
        let r = rx.recv_timeout(10, Duration::from_secs(5));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(r.packets.len(), 1);
        assert_eq!(r.packets[0].data, vec![7]);
        assert!(!r.closed);
    }

    #[test]
    fn recv_timeout_times_out_when_empty() {
        let (_tx, rx) = packet_channel(8);
        let start = std::time::Instant::now();
        let r = rx.recv_timeout(10, Duration::from_millis(50));
        assert!(start.elapsed() >= Duration::from_millis(40));
        assert!(r.packets.is_empty());
        assert!(!r.closed); // producer still alive
    }

    #[test]
    fn recv_timeout_wakes_on_send() {
        let (tx, rx) = packet_channel(8);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            tx.send(raw(9)).unwrap();
            tx // keep producer alive
        });
        let r = rx.recv_timeout(10, Duration::from_secs(5));
        assert_eq!(r.packets.len(), 1);
        assert_eq!(r.packets[0].data, vec![9]);
        let _tx = handle.join().unwrap();
    }

    #[test]
    fn recv_timeout_reports_closed_when_all_producers_drop() {
        let (tx, rx) = packet_channel(8);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(tx);
        });
        let r = rx.recv_timeout(10, Duration::from_secs(5));
        assert!(r.packets.is_empty());
        assert!(r.closed);
    }
}

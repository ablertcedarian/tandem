//! Bounded bytes in flight below the mux (SPEC §3): the scheduler's priorities only hold if
//! the transport does not buffer megabytes ahead of it. Owner: M5 wire track
//! (`docs/M5-INTERFACES.md` §1.4).
//!
//! Two tools, used together:
//!
//! - [`tune_tcp`] for sockets the process owns (relay WebSockets, both ends): `TCP_NOTSENT_LOWAT`
//!   keeps the kernel's unsent queue near [`NOTSENT_LOWAT`], so the socket reports "writable" only
//!   when little is waiting, and `TCP_NODELAY` stops Nagle from holding small control frames.
//! - [`DrainPacer`] for byte streams whose buffering we cannot see (the ssh stdio pipe, which
//!   feeds ssh's channel window of up to 2 MiB, then TCP; a unix socket bridged by `tandemd attach
//!   --stdio`): it caps the bytes written but not yet known to have reached the peer at
//!   about `drain rate × (min RTT + PROBE_GAP_MS + TARGET_QUEUE_MS) × 1.25`, so only some
//!   milliseconds of PTY or bulk bytes can sit ahead of an approval. The acknowledgement signal is a mux PING sent as a probe:
//!   the peer answers it only after reading every byte written before it, so its PONG marks all
//!   of those bytes as drained, and the spacing of PONGs gives the drain rate. Mux credit returns
//!   are not used: they are batched per channel (a quarter window) and withheld by slow
//!   consumers on purpose, so they lag what has actually crossed the pipe.
//!
//! The writer loops (`tandemd::link`, `tandem_client::link`) consult the pacer before pulling a
//! frame from the mux; when it says "full" they still pull control-class frames
//! (`Mux::poll_transmit_below(Priority::Control)`), which are small and are the point.

use std::collections::VecDeque;

/// Target unsent bytes in the kernel send queue (`TCP_NOTSENT_LOWAT`).
pub const NOTSENT_LOWAT: u32 = 16 * 1024;

/// Sets `TCP_NOTSENT_LOWAT` (Linux, Android, macOS, iOS) and `TCP_NODELAY` on a socket.
pub fn tune_tcp(socket: &tokio::net::TcpStream) -> std::io::Result<()> {
    socket.set_nodelay(true)?;
    set_notsent_lowat(socket, NOTSENT_LOWAT)
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
// `libc` exports this for Linux/Android only; Apple's <netinet/tcp.h> defines it as 0x201.
#[cfg(any(target_os = "linux", target_os = "android"))]
const TCP_NOTSENT_LOWAT: libc::c_int = libc::TCP_NOTSENT_LOWAT;
#[cfg(any(target_os = "macos", target_os = "ios"))]
const TCP_NOTSENT_LOWAT: libc::c_int = 0x201;

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
#[allow(unsafe_code)] // one setsockopt; no safe wrapper in std or tokio
fn set_notsent_lowat(socket: &tokio::net::TcpStream, bytes: u32) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let value = libc::c_int::try_from(bytes).unwrap_or(libc::c_int::MAX);
    // SAFETY: a valid, open socket fd owned by `socket` for the duration of the call, and a
    // pointer to a live c_int with its exact size.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_TCP,
            TCP_NOTSENT_LOWAT,
            std::ptr::from_ref(&value).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
fn set_notsent_lowat(_socket: &tokio::net::TcpStream, _bytes: u32) -> std::io::Result<()> {
    Ok(())
}

/// Reads back `TCP_NOTSENT_LOWAT` (tests).
#[cfg(target_os = "linux")]
#[allow(unsafe_code)] // one getsockopt
pub fn notsent_lowat(socket: &tokio::net::TcpStream) -> std::io::Result<u32> {
    use std::os::fd::AsRawFd;
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: valid fd; `value`/`len` are live and sized for a c_int.
    let rc = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_NOTSENT_LOWAT,
            std::ptr::from_mut(&mut value).cast(),
            &mut len,
        )
    };
    if rc == 0 {
        Ok(u32::try_from(value).unwrap_or(0))
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Smallest budget: the pre-M5 write high-water mark, so pacing never makes a fast local link
/// slower than it was.
pub const MIN_BUDGET: usize = crate::framed::WRITE_HIGH_WATER;
/// Largest budget, whatever the measured rate (a fast local socket).
pub const MAX_BUDGET: usize = 8 * 1024 * 1024;
/// Queueing delay the budget allows on top of one round trip and one probe interval.
pub const TARGET_QUEUE_MS: f64 = 5.0;
/// No probe while fewer bytes than this are outstanding: below it nothing needs pacing, and a
/// chatty idle stream would otherwise PING all the time.
pub const PROBE_THRESHOLD: u64 = 16 * 1024;
/// Spacing of probes while bytes are outstanding. Acknowledgements arrive this often, so the
/// budget must cover one interval besides the round trip (it does, see [`DrainPacer`]).
pub const PROBE_GAP_MS: u64 = 5;
/// Probes per budget's worth of bytes (at most this many are useful in flight; the mux allows
/// `tandem_mux::MAX_PROBES`, the same number).
pub const PROBE_SPACING: usize = 8;
/// Headroom over the measured bandwidth-delay product, so the pipe never runs dry while the
/// next acknowledgement is on its way.
const GAIN: f64 = 1.25;
/// Floor for the round trip.
const MIN_RTT_FLOOR_MS: f64 = 0.2;
/// Rate samples kept for the max filter (several probe intervals).
const RATE_SAMPLES: usize = 16;
/// Shortest span a rate sample is measured over. PONGs come back in clumps when something
/// below the pipe releases bytes in bursts (the relay's token bucket and splice credit): two
/// acknowledgements 0.1 ms apart once read as 50x the real drain rate, the max filter latched
/// onto it, and the budget sat at ~2 MB (`docs/perf/relay-latency.md`). Two probe gaps
/// average over those bursts.
const RATE_WINDOW_US: u64 = 2 * PROBE_GAP_MS * 1000;
/// Acknowledgements kept to find the start of a rate window.
const ACK_HISTORY: usize = 64;

/// Paces writes to a stream whose drain rate is unknown (see the module docs). All byte counts
/// are on-the-wire bytes as the frame writer encoded them.
///
/// The budget is `max rate × (min RTT + PROBE_GAP_MS + TARGET_QUEUE_MS) × 1.25`, clamped to
/// [`MIN_BUDGET`]..=[`MAX_BUDGET`]: enough to keep the pipe full between acknowledgements (so
/// throughput does not collapse), and about `TARGET_QUEUE_MS` of queue beyond that. While the
/// writer is held by the budget and each sample still beats the best rate by 25 %, the budget
/// doubles (start-up); once the rate plateaus, it follows the formula.
#[derive(Debug, Clone)]
pub struct DrainPacer {
    /// Bytes the writer may have outstanding (encoded, not yet acknowledged) right now.
    pub budget: usize,
    /// Probes in flight: (mux nonce, encoded-bytes mark, sent at µs).
    probes: VecDeque<(u64, u64, u64)>,
    last_probe_us: Option<u64>,
    /// Encoded bytes known to have reached the peer.
    acked: u64,
    /// Recent acknowledgements (µs, acked total), oldest first, for windowed rate samples.
    acks: VecDeque<(u64, u64)>,
    min_rtt_ms: Option<f64>,
    /// Recent delivery rates in bytes per millisecond.
    rates: VecDeque<f64>,
    /// The writer hit the budget since the last acknowledgement.
    limited: bool,
}

impl DrainPacer {
    /// Starts at [`MIN_BUDGET`], the pre-M5 high-water mark.
    pub fn new() -> Self {
        Self {
            budget: MIN_BUDGET,
            probes: VecDeque::new(),
            last_probe_us: None,
            acked: 0,
            acks: VecDeque::new(),
            min_rtt_ms: None,
            rates: VecDeque::new(),
            limited: false,
        }
    }

    /// Encoded bytes written but not yet acknowledged, given the writer's total.
    pub fn outstanding(&self, encoded_total: u64) -> u64 {
        encoded_total.saturating_sub(self.acked)
    }

    /// Whether non-control frames may be pulled now. Records being limited when not.
    pub fn may_send(&mut self, encoded_total: u64) -> bool {
        let ok = self.outstanding(encoded_total) < self.budget as u64;
        if !ok {
            self.limited = true;
        }
        ok
    }

    /// Whether the writer should send a probe PING now (it asks before every frame it pulls):
    /// at least [`PROBE_THRESHOLD`] is outstanding, and either a [`PROBE_SPACING`]th of the
    /// budget was written since the last probe's mark, or no probe is in flight, the last left
    /// [`PROBE_GAP_MS`] ago and new bytes are behind it. The byte spacing matters when the writer fills the
    /// whole budget in one burst: with a single probe at its end, nothing is acknowledged until
    /// the last byte drains, the pipe runs dry for a round trip, and throughput collapses to
    /// `budget / (budget / rate + rtt)`.
    pub fn want_probe(&self, now_us: u64, encoded_total: u64) -> bool {
        let covered = self.probes.back().map_or(self.acked, |p| p.1);
        if self.outstanding(encoded_total) < PROBE_THRESHOLD || encoded_total <= covered {
            return false;
        }
        let spaced = encoded_total - covered >= (self.budget / PROBE_SPACING) as u64;
        // The time rule only while nothing is in flight: probes sent by time during a burst
        // cover a few bytes each and use up the in-flight slots, so the rest of the burst goes
        // unacknowledged and the pipe oscillates between a long queue and running dry.
        spaced
            || (self.probes.is_empty()
                && self
                    .last_probe_us
                    .is_none_or(|t| now_us.saturating_sub(t) >= PROBE_GAP_MS * 1000))
    }

    /// Probe `nonce` (from `Mux::probe`) was queued after `encoded_total` bytes. Times are
    /// microseconds on the caller's monotonic clock: whole milliseconds would turn a 1.9 ms
    /// interval into 1 ms and the max filter would latch onto the doubled rate.
    pub fn probe_sent(&mut self, now_us: u64, nonce: u64, encoded_total: u64) {
        self.probes.push_back((nonce, encoded_total, now_us));
        self.last_probe_us = Some(now_us);
    }

    /// The PONG for probe `nonce` arrived. Unknown nonces (another connection's state, a
    /// keepalive) are ignored. The round trip is measured here, from the send time.
    pub fn on_probe_acked(&mut self, now_us: u64, nonce: u64) {
        let Some(pos) = self.probes.iter().position(|p| p.0 == nonce) else {
            return;
        };
        let Some((_, mark, sent)) = self.probes.drain(..=pos).next_back() else {
            return;
        };
        let rtt = (now_us.saturating_sub(sent) as f64 / 1000.0).max(MIN_RTT_FLOOR_MS);
        self.min_rtt_ms = Some(self.min_rtt_ms.map_or(rtt, |m: f64| m.min(rtt)));
        self.on_progress(now_us, mark);
    }

    /// Records that every byte up to the writer's `acked` total has reached the peer, by
    /// whatever signal, and recomputes the budget.
    pub fn on_progress(&mut self, now_us: u64, acked: u64) {
        if acked <= self.acked {
            return;
        }
        let prev_max = self.rates.iter().copied().fold(0.0, f64::max);
        let mut sample = None;
        // The newest acknowledgement at least a window old starts the sample.
        if let Some(&(t0, a0)) = self
            .acks
            .iter()
            .rev()
            .find(|(t, _)| now_us.saturating_sub(*t) >= RATE_WINDOW_US)
        {
            let dt = now_us.saturating_sub(t0) as f64 / 1000.0;
            let rate = (acked - a0) as f64 / dt;
            self.rates.push_back(rate);
            if self.rates.len() > RATE_SAMPLES {
                self.rates.pop_front();
            }
            sample = Some(rate);
        }
        // Before the first full window, only the first acknowledgement may double the budget:
        // doubling on each of a clump of early PONGs overshoots by the clump's size.
        let first = self.acks.is_empty();
        self.acked = acked;
        self.acks.push_back((now_us, acked));
        while self.acks.len() > ACK_HISTORY
            || self.acks.len() > 1
                && self
                    .acks
                    .get(1)
                    .is_some_and(|(t, _)| now_us.saturating_sub(*t) >= RATE_WINDOW_US)
        {
            self.acks.pop_front();
        }
        let max_rate = self.rates.iter().copied().fold(0.0, f64::max);
        let horizon =
            self.min_rtt_ms.unwrap_or(MIN_RTT_FLOOR_MS) + PROBE_GAP_MS as f64 + TARGET_QUEUE_MS;
        let mut budget = (max_rate * horizon * GAIN) as usize;
        let growing = sample.map_or(first, |r| r > prev_max * GAIN);
        if std::mem::take(&mut self.limited) && growing {
            // Held by the budget and the rate still climbs: the capacity is above what we
            // offered, grow like slow start.
            budget = budget.max(self.budget.saturating_mul(2));
        }
        self.budget = budget.clamp(MIN_BUDGET, MAX_BUDGET);
    }

    /// Bytes known delivered.
    pub fn acked(&self) -> u64 {
        self.acked
    }
}

impl Default for DrainPacer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pipe draining at `rate` bytes/ms behind a fixed round trip, acknowledged only by
    /// probes: the pacer must keep it nearly full (no collapse) while holding the queue near
    /// the target instead of everything the writer has. Utilisation and queue are measured
    /// over the second half, after start-up.
    fn simulate(rate: f64, rtt: f64, millis: u64) -> (f64, f64, DrainPacer) {
        let step = 0.1;
        let mut p = DrainPacer::new();
        let mut written: u64 = 0;
        let mut drained: f64 = 0.0;
        let mut nonce = 0u64;
        // (nonce, sent at, the time its PONG comes back) once the peer read past it.
        let mut inflight: VecDeque<(u64, u64, f64, f64)> = VecDeque::new();
        let mut max_queue_ms: f64 = 0.0;
        let mut half_drained: Option<f64> = None;
        let steps = (millis as f64 / step) as u64;
        for i in 0..steps {
            let now = i as f64 * step;
            let now_us = (now * 1000.0) as u64;
            drained = (drained + rate * step).min(written as f64);
            // A probe's PONG returns rtt after the peer drained past its mark.
            for e in inflight.iter_mut() {
                if e.3.is_nan() && drained >= e.1 as f64 {
                    e.3 = now + rtt;
                }
            }
            while let Some(&(n, _, _, back)) = inflight.front() {
                if back.is_nan() || now < back {
                    break;
                }
                inflight.pop_front();
                p.on_probe_acked(now_us, n);
            }
            // The link's fill loop: ask about a probe before every frame.
            loop {
                if p.want_probe(now_us, written) && inflight.len() < 8 {
                    nonce += 1;
                    p.probe_sent(now_us, nonce, written);
                    inflight.push_back((nonce, written, now, f64::NAN));
                }
                if !p.may_send(written) {
                    break;
                }
                written += 16 * 1024;
            }
            if now > millis as f64 / 2.0 {
                half_drained.get_or_insert(drained);
                max_queue_ms = max_queue_ms.max((written as f64 - drained) / rate);
            }
        }
        let steady = drained - half_drained.unwrap_or(0.0);
        (steady / (rate * millis as f64 / 2.0), max_queue_ms, p)
    }

    #[test]
    fn keeps_the_pipe_full_and_the_queue_short() {
        for (rate, rtt) in [
            (50_000.0, 1.0),
            (100_000.0, 0.3),
            (5_000.0, 20.0),
            (1_000.0, 2.0),
            (2_000.0, 150.0),
        ] {
            let (utilisation, queue_ms, p) = simulate(rate, rtt, 3_000);
            eprintln!("rate {rate} rtt {rtt}: utilisation {utilisation:.3} queue {queue_ms:.1} ms");
            assert!(
                utilisation > 0.9,
                "rate {rate} rtt {rtt}: utilisation {utilisation:.2} budget {}",
                p.budget
            );
            // Queue = budget minus what is in the pipe: about (gap + target) × gain, plus slack
            // for the start-up overshoot; never the writer's whole backlog.
            let bound = (rtt.max(1.0) + PROBE_GAP_MS as f64 + TARGET_QUEUE_MS) * GAIN * 1.6
                + MIN_BUDGET as f64 / rate;
            assert!(
                queue_ms < bound,
                "rate {rate} rtt {rtt}: queue {queue_ms:.1} ms vs {bound:.1} ms (budget {})",
                p.budget
            );
        }
    }

    #[test]
    fn stays_within_bounds_and_ignores_foreign_pongs() {
        let mut p = DrainPacer::new();
        p.on_probe_acked(5_000, 99);
        assert_eq!(p.budget, MIN_BUDGET);
        assert!(!p.want_probe(0, PROBE_THRESHOLD - 1));
        assert!(p.want_probe(0, PROBE_THRESHOLD));
        p.probe_sent(0, 1, PROBE_THRESHOLD);
        // Nothing new written since the probe: no second probe for the same bytes.
        assert!(!p.want_probe(100_000, PROBE_THRESHOLD));
        assert!(p.want_probe(100_000, 10 * PROBE_THRESHOLD));
        // Within the gap, only a budget's eighth of new bytes earns another probe.
        let eighth = (MIN_BUDGET / PROBE_SPACING) as u64;
        assert!(!p.want_probe(1_000, PROBE_THRESHOLD + eighth - 1));
        assert!(p.want_probe(1_000, PROBE_THRESHOLD + eighth));
        // A huge rate cannot push the budget past the cap.
        p.on_probe_acked(1_000, 1);
        p.probe_sent(2_000, 2, 1 << 40);
        p.on_probe_acked(3_000, 2);
        assert_eq!(p.budget, MIN_BUDGET, "no rate sample under one window");
        p.probe_sent(12_000, 3, 1 << 41);
        p.on_probe_acked(13_000, 3);
        assert_eq!(p.budget, MAX_BUDGET);
        // Slow drain: the budget falls back to the floor once old samples age out.
        let mut acked = 1u64 << 41;
        for t in 0..64u64 {
            acked += 10;
            p.probe_sent(10_000 + t * 100_000, 10 + t, acked);
            p.on_probe_acked(60_000 + t * 100_000, 10 + t);
        }
        assert_eq!(p.budget, MIN_BUDGET);
    }

    /// The relay case: the pipe drains at 6.25 B/µs on average but PONGs return in clumps
    /// (bytes released in 4 ms bursts). The budget must follow the average, not the bursts.
    #[test]
    fn clumped_acknowledgements_do_not_inflate_the_budget() {
        let mut p = DrainPacer::new();
        let mut acked = 0u64;
        let mut nonce = 0u64;
        for burst in 0..400u64 {
            let t0 = burst * 4_000;
            // 25 KB per 4 ms, acknowledged by four PONGs 50 µs apart.
            for k in 0..4u64 {
                acked += 6_250;
                nonce += 1;
                p.probe_sent(t0, nonce, acked);
                p.on_probe_acked(t0 + 3_000 + k * 50, nonce);
            }
        }
        // 6.25 B/µs x (0.2 + 5 + 5) ms x 1.25 = 80 KB; allow the window's slack.
        assert!(p.budget < 160 * 1024, "budget {}", p.budget);
    }

    #[tokio::test]
    async fn tune_tcp_sets_the_options() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (c, _) = tokio::join!(tokio::net::TcpStream::connect(addr), l.accept());
        let c = c.unwrap();
        tune_tcp(&c).unwrap();
        assert!(c.nodelay().unwrap());
        #[cfg(target_os = "linux")]
        assert_eq!(notsent_lowat(&c).unwrap(), NOTSENT_LOWAT);
    }
}

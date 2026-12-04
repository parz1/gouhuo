// SPDX-License-Identifier: GPL-3.0-or-later
//! Load-generator bots for measuring the server, hundreds per process.
//!
//! A full bot runs the production client runtime: capture, encoder, one
//! jitter buffer and decoder per talker, and several threads. That is the
//! right tool for testing calls, but on one machine those bots take the CPU
//! the server is supposed to be measured with. A light bot keeps what the
//! server sees and drops the rest:
//!
//! * the same TLS login, identity, channel and heartbeat (`client-core`);
//! * the same encrypted UDP datagrams, built with `protocol`: one Opus
//!   packet every 10 ms from a clip encoded once, keepalives every 2 s and a
//!   terminator at the end;
//! * received packets are authenticated and counted, never decoded.
//!
//! A few worker threads poll all sockets, so the cost per bot is two sockets
//! and the three control threads of `client-core`.
use crate::network::{Counters, Impairment, Schedule};
use crate::{enter_room, Config, Room};
use client_core::{Client, Event};
use latency_probe::netem::NetemConfig;
use protocol::{VoiceCipher, VoiceHeader, VoiceSequences, FLAG_KEEPALIVE, FLAG_TERMINATOR};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, RwLock};
use std::time::{Duration, Instant};
use voice_core::audio::FRAME_SAMPLES;
use voice_core::identity::Identity;

/// Each bot costs three `client-core` threads and two sockets here, and two
/// threads and one socket in the server.
pub const MAX_LIGHT_BOTS: usize = 2048;
pub const MAX_WORKERS: usize = 64;
/// Sockets are polled this often, which bounds send jitter and is the
/// resolution of the forwarding latency figures.
pub const TICK: Duration = Duration::from_millis(2);
const FRAME: Duration = Duration::from_millis(10);
const KEEPALIVE: Duration = voice_core::pipeline::KEEPALIVE_INTERVAL;
const EVENTS: Duration = Duration::from_millis(250);
const RING: usize = 256;
/// One bucket per millisecond; the last one also holds everything slower.
const LATENCY_BUCKETS: usize = 500;
const RUN: u8 = 0;
const DRAIN: u8 = 1;
const STOP: u8 = 2;

#[derive(Clone, Copy)]
pub struct LoadOptions {
    /// The first `speakers` bots transmit continuously; the rest listen.
    pub speakers: usize,
    pub workers: usize,
    /// How long to wait at the end for the server's heartbeat replies, which
    /// carry how many datagrams it accepted from each bot.
    pub settle: Duration,
    /// Pause between the last login and the measurement window. Logging in
    /// hundreds of users keeps the server busy and leaves a backlog of voice
    /// packets that would otherwise be counted as steady-state latency.
    pub warmup: Duration,
}

impl LoadOptions {
    pub fn new(cfg: &Config) -> Self {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        Self {
            speakers: if cfg.silent { 0 } else { cfg.count },
            // Leave half the machine to the server and the control threads.
            workers: cfg.count.div_ceil(128).clamp(1, (cores / 2).max(1)),
            settle: client_core::HEARTBEAT + Duration::from_millis(1500),
            warmup: Duration::from_secs(3),
        }
    }
}

/// Counters the reporting thread reads while a worker owns the bot.
struct Meter {
    voice_sent: AtomicU64,
    keepalives_sent: AtomicU64,
    late_frames: AtomicU64,
    voice_received: AtomicU64,
    bytes_received: AtomicU64,
    terminators_received: AtomicU64,
    keepalives_received: AtomicU64,
    down_dropped: AtomicU64,
    rejected: AtomicU64,
    receive_errors: AtomicU64,
    reconnects: AtomicU64,
    ended: AtomicBool,
    /// Datagrams of every kind on their way to the server.
    up: Arc<Counters>,
    /// Send time of recent voice packets: sequence in the top 16 bits,
    /// microseconds since the run started below. Receivers look it up.
    sent_at: [AtomicU64; RING],
}

impl Meter {
    fn new() -> Self {
        Self {
            voice_sent: AtomicU64::new(0),
            keepalives_sent: AtomicU64::new(0),
            late_frames: AtomicU64::new(0),
            voice_received: AtomicU64::new(0),
            bytes_received: AtomicU64::new(0),
            terminators_received: AtomicU64::new(0),
            keepalives_received: AtomicU64::new(0),
            down_dropped: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            receive_errors: AtomicU64::new(0),
            reconnects: AtomicU64::new(0),
            ended: AtomicBool::new(false),
            up: Arc::default(),
            sent_at: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

fn get(counter: &AtomicU64) -> u64 {
    counter.load(Ordering::Relaxed)
}

fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

struct Shared {
    epoch: Instant,
    phase: AtomicU8,
    /// Latency is only collected inside the measurement window.
    measuring: AtomicBool,
    /// Session → sender, so receivers can find when a packet was sent.
    senders: RwLock<HashMap<u32, Arc<Meter>>>,
    clip: Vec<Vec<u8>>,
    /// Worker ticks that started more than 10 ms late.
    overruns: AtomicU64,
}

impl Shared {
    fn micros(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }
}

#[derive(Default, Clone, Copy)]
struct Spread {
    sum: u64,
    count: u64,
    max: u64,
}

impl Spread {
    fn add(&mut self, micros: u64) {
        self.sum += micros;
        self.count += 1;
        self.max = self.max.max(micros);
    }
    fn merge(&mut self, other: Spread) {
        self.sum += other.sum;
        self.count += other.count;
        self.max = self.max.max(other.max);
    }
    fn mean_ms(self) -> Option<f64> {
        (self.count > 0).then(|| round3(self.sum as f64 / self.count as f64 / 1000.0))
    }
    fn max_ms(self) -> Option<f64> {
        (self.count > 0).then(|| round3(self.max as f64 / 1000.0))
    }
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// What one receiver saw of one talker.
struct Track {
    sender: Option<Arc<Meter>>,
    first: u32,
    last: u32,
    count: u64,
}

struct Scratch {
    datagram: [u8; 2048],
    plain: Vec<u8>,
    wire: Vec<u8>,
    latency: Vec<u64>,
}

struct Bot {
    index: usize,
    client: Client,
    events: mpsc::Receiver<Event>,
    socket: UdpSocket,
    server: SocketAddr,
    session: u32,
    sequences: Arc<VoiceSequences>,
    seal: VoiceCipher,
    open: VoiceCipher,
    room: Option<Room>,
    speaker: bool,
    cursor: usize,
    started: Instant,
    next_frame: Instant,
    next_keepalive: Instant,
    next_events: Instant,
    terminated: bool,
    impairment: Impairment,
    up: Option<Schedule>,
    down: Option<Schedule>,
    tracks: HashMap<u32, Track>,
    rtt: Spread,
    latency: Spread,
    meter: Arc<Meter>,
}

impl Bot {
    fn adopt_session(&mut self, shared: &Shared) {
        let (session, server, keys) = self.client.voice_endpoint_session();
        self.session = session;
        self.server = server;
        self.seal = VoiceCipher::new(keys.upstream.as_bytes());
        self.open = VoiceCipher::new(keys.downstream.as_bytes());
        self.sequences = Arc::clone(&keys.sequences);
        shared
            .senders
            .write()
            .unwrap()
            .insert(session, Arc::clone(&self.meter));
    }

    fn poll_events(&mut self, now: Instant, shared: &Shared) {
        let mut reconnected = false;
        for event in self.events.try_iter().take(256) {
            match event {
                Event::Reconnected { .. } => reconnected = true,
                Event::Disconnected(_) => self.meter.ended.store(true, Ordering::Relaxed),
                _ => {}
            }
        }
        if reconnected {
            // New keys and sequence space; the server must learn the address again.
            add(&self.meter.reconnects, 1);
            self.adopt_session(shared);
            self.next_keepalive = now;
        }
    }

    /// Hands one sealed datagram to the socket, or to the simulated uplink.
    fn transmit(&mut self, wire: &[u8]) -> bool {
        if let Some(up) = &mut self.up {
            let blocked = self.impairment.blocked(self.started.elapsed(), true);
            return up.push(wire, self.server, blocked);
        }
        let counters = &self.meter.up;
        add(&counters.accepted, 1);
        add(&counters.accepted_bytes, wire.len() as u64);
        if self.socket.send_to(wire, self.server).is_ok() {
            add(&counters.delivered, 1);
            add(&counters.delivered_bytes, wire.len() as u64);
            true
        } else {
            add(&counters.send_errors, 1);
            false
        }
    }

    fn keepalive(&mut self, shared: &Shared, scratch: &mut Scratch) {
        let Some(seq) = self.sequences.next(true) else {
            return self.meter.ended.store(true, Ordering::Relaxed);
        };
        let header = VoiceHeader {
            session: self.session,
            seq,
            // Comes back unchanged, so the reply measures one round trip.
            timestamp: shared.micros() as u32,
            flags: FLAG_KEEPALIVE,
        };
        let mut wire = std::mem::take(&mut scratch.wire);
        if self.seal.seal(header, &[], &mut wire).is_ok() && self.transmit(&wire) {
            add(&self.meter.keepalives_sent, 1);
        }
        scratch.wire = wire;
    }

    fn voice(&mut self, shared: &Shared, scratch: &mut Scratch, flags: u8) {
        let Some(seq) = self.sequences.next(false) else {
            return self.meter.ended.store(true, Ordering::Relaxed);
        };
        let header = VoiceHeader {
            session: self.session,
            seq,
            timestamp: self.sequences.advance_samples(FRAME_SAMPLES as u32),
            flags,
        };
        let payload: &[u8] = if flags == FLAG_TERMINATOR {
            &[]
        } else {
            let packet = &shared.clip[self.cursor];
            self.cursor = (self.cursor + 1) % shared.clip.len();
            packet
        };
        let mut wire = std::mem::take(&mut scratch.wire);
        if self.seal.seal(header, payload, &mut wire).is_ok() {
            self.meter.sent_at[seq as usize % RING].store(
                ((seq as u64 & 0xffff) << 48) | (shared.micros() & 0xffff_ffff_ffff),
                Ordering::Relaxed,
            );
            if self.transmit(&wire) && flags != FLAG_TERMINATOR {
                add(&self.meter.voice_sent, 1);
            }
        }
        scratch.wire = wire;
    }

    fn receive(&mut self, shared: &Shared, scratch: &mut Scratch) {
        for _ in 0..256 {
            let n = match self.socket.recv_from(&mut scratch.datagram) {
                Ok((n, from)) if from == self.server => n,
                Ok(_) => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    break
                }
                Err(_) => {
                    add(&self.meter.receive_errors, 1);
                    break;
                }
            };
            let Ok(header) = self.open.open(&scratch.datagram[..n], &mut scratch.plain) else {
                add(&self.meter.rejected, 1);
                continue;
            };
            if header.is_keepalive() {
                add(&self.meter.keepalives_received, 1);
                let rtt = (shared.micros() as u32).wrapping_sub(header.timestamp);
                if rtt < 10_000_000 {
                    self.rtt.add(rtt as u64);
                }
                continue;
            }
            if let Some(down) = &mut self.down {
                // Loss and outage only: delaying a packet that is merely
                // counted would not change what the server has to do.
                let blocked = self.impairment.blocked(self.started.elapsed(), false);
                if down.delay().is_none() || blocked {
                    add(&self.meter.down_dropped, 1);
                    continue;
                }
            }
            if header.is_terminator() {
                add(&self.meter.terminators_received, 1);
                continue;
            }
            add(&self.meter.voice_received, 1);
            add(&self.meter.bytes_received, n as u64);
            let track = self.tracks.entry(header.session).or_insert_with(|| Track {
                sender: shared.senders.read().unwrap().get(&header.session).cloned(),
                first: header.seq,
                last: header.seq,
                count: 0,
            });
            track.first = track.first.min(header.seq);
            track.last = track.last.max(header.seq);
            track.count += 1;
            if !shared.measuring.load(Ordering::Relaxed) {
                continue;
            }
            if let Some(sender) = &track.sender {
                let stamp = sender.sent_at[header.seq as usize % RING].load(Ordering::Relaxed);
                let sent = stamp & 0xffff_ffff_ffff;
                let now = shared.micros();
                if stamp >> 48 == header.seq as u64 & 0xffff && sent <= now {
                    let micros = now - sent;
                    self.latency.add(micros);
                    scratch.latency[(micros / 1000).min(LATENCY_BUCKETS as u64 - 1) as usize] += 1;
                }
            }
        }
    }

    fn step(&mut self, now: Instant, shared: &Shared, scratch: &mut Scratch) {
        if self.meter.ended.load(Ordering::Relaxed) {
            return;
        }
        if now >= self.next_events {
            self.next_events = now + EVENTS;
            self.poll_events(now, shared);
        }
        if shared.phase.load(Ordering::Relaxed) == RUN {
            if now >= self.next_keepalive {
                self.next_keepalive = now + KEEPALIVE;
                self.keepalive(shared, scratch);
            }
            if self.speaker && now >= self.next_frame {
                self.voice(shared, scratch, 0);
                self.next_frame += FRAME;
                // A stalled generator skips frames, like a real capture
                // device, instead of sending a burst the server never sees
                // from real clients.
                if let Some(behind) = now.checked_duration_since(self.next_frame) {
                    if behind > FRAME * 10 {
                        add(&self.meter.late_frames, (behind.as_millis() / 10) as u64);
                        self.next_frame = now + FRAME;
                    }
                }
            }
        } else if self.speaker && !self.terminated {
            self.terminated = true;
            self.voice(shared, scratch, FLAG_TERMINATOR);
        }
        if let Some(up) = &mut self.up {
            let blocked = self.impairment.blocked(self.started.elapsed(), true);
            up.deliver(&self.socket, blocked);
        }
        self.receive(shared, scratch);
    }

    /// Voice packets missing between the first and last one seen from each
    /// talker. Includes simulated uplink loss; misses a tail that never came.
    fn gaps(&self) -> u64 {
        self.tracks
            .values()
            .map(|t| ((t.last - t.first) as u64 + 1).saturating_sub(t.count))
            .sum()
    }
}

fn work(inbox: mpsc::Receiver<Bot>, shared: Arc<Shared>) -> (Vec<Bot>, Vec<u64>) {
    let mut bots: Vec<Bot> = Vec::new();
    let mut scratch = Scratch {
        datagram: [0; 2048],
        plain: Vec::with_capacity(protocol::MAX_DATAGRAM),
        wire: Vec::with_capacity(protocol::MAX_DATAGRAM),
        latency: vec![0; LATENCY_BUCKETS],
    };
    let mut next = Instant::now();
    while shared.phase.load(Ordering::Relaxed) != STOP {
        bots.extend(inbox.try_iter());
        let now = Instant::now();
        for bot in &mut bots {
            bot.step(now, &shared, &mut scratch);
        }
        next += TICK;
        let now = Instant::now();
        match next.checked_duration_since(now) {
            Some(left) => std::thread::sleep(left),
            None if now.duration_since(next) > FRAME => {
                add(&shared.overruns, 1);
                next = now;
            }
            None => {}
        }
    }
    bots.extend(inbox.try_iter());
    (bots, scratch.latency)
}

/// The clip as the Opus packets every speaker sends. Receivers never decode,
/// so sharing one encoder state between all bots changes nothing on the wire.
fn encode(samples: &[f32], gain: f32) -> io::Result<Vec<Vec<u8>>> {
    let mut encoder =
        voice_core::codec::VoiceEncoder::new().map_err(|e| io::Error::other(e.to_string()))?;
    let mut frame = [0.0f32; FRAME_SAMPLES];
    let mut cursor = 0;
    (0..samples.len().div_ceil(FRAME_SAMPLES))
        .map(|_| {
            for slot in &mut frame {
                *slot = samples[cursor] * gain;
                cursor = (cursor + 1) % samples.len();
            }
            encoder
                .encode(&frame)
                .map(<[u8]>::to_vec)
                .map_err(|e| io::Error::other(e.to_string()))
        })
        .collect()
}

/// Two sockets per bot quickly exceed the default soft limit of 256 (macOS)
/// or 1024 (Linux) descriptors.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // rlim_t is u64 here, but not on every Unix.
fn raise_file_limit(needed: u64) -> io::Result<()> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, exclusively borrowed rlimit for both calls.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if limit.rlim_cur as u64 >= needed {
        return Ok(());
    }
    let allowed = needed.min(limit.rlim_max as u64);
    limit.rlim_cur = allowed as libc::rlim_t;
    // SAFETY: as above.
    if allowed < needed || unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(io::Error::other(format!(
            "this many bots need {needed} open files; raise the limit (ulimit -n)"
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn raise_file_limit(_needed: u64) -> io::Result<()> {
    Ok(())
}

fn login(
    cfg: &Config,
    index: usize,
    speaker: bool,
    shared: &Shared,
    stop: &AtomicBool,
) -> io::Result<Bot> {
    let identity = Identity::generate()?;
    let (client, events) = Client::connect(
        &cfg.invite,
        &identity,
        &format!("{}-{}", cfg.name, index + 1),
    )
    .map_err(|e| io::Error::other(format!("bot {}: {}", index + 1, e.headline())))?;
    let prepared = (|| {
        let room = enter_room(&client, cfg, index, stop)?;
        let (session, server, keys) = client.voice_endpoint_session();
        let socket = voice_core::net::bind_voice_socket(if server.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        })?;
        socket.set_nonblocking(true)?;
        Ok::<_, io::Error>((room, session, server, keys, socket))
    })();
    let (room, session, server, keys, socket) = match prepared {
        Ok(prepared) => prepared,
        Err(e) => {
            client.disconnect();
            return Err(e);
        }
    };
    let mut impairment = cfg.impairment;
    impairment.netem.seed = impairment.netem.seed.wrapping_add(index as u64);
    let meter = Arc::new(Meter::new());
    let impaired = !impairment.is_clean();
    let now = Instant::now();
    let mut bot = Bot {
        index,
        client,
        events,
        socket,
        server,
        session,
        sequences: Arc::clone(&keys.sequences),
        seal: VoiceCipher::new(keys.upstream.as_bytes()),
        open: VoiceCipher::new(keys.downstream.as_bytes()),
        room,
        speaker,
        // Real talkers are not aligned: spread the clip and the 10 ms phase.
        cursor: index * 37 % shared.clip.len(),
        started: now,
        next_frame: now + Duration::from_millis(index as u64 * 7 % 10),
        next_keepalive: now,
        next_events: now,
        terminated: false,
        impairment,
        up: impaired.then(|| Schedule::new(impairment.netem, Arc::clone(&meter.up))),
        down: impaired.then(|| {
            Schedule::new(
                NetemConfig {
                    seed: impairment.netem.seed ^ 0x9e3779b97f4a7c15,
                    ..impairment.netem
                },
                Arc::default(),
            )
        }),
        tracks: HashMap::new(),
        rtt: Spread::default(),
        latency: Spread::default(),
        meter,
    };
    bot.adopt_session(shared);
    Ok(bot)
}

/// Sums over all bots, for the per-second rows and the measurement window.
#[derive(Default, Clone, Copy)]
struct Totals {
    voice_sent: u64,
    voice_received: u64,
    up_datagrams: u64,
    up_bytes: u64,
    down_bytes: u64,
    late_frames: u64,
    send_errors: u64,
    rejected: u64,
    alive: u64,
}

fn totals(meters: &[Arc<Meter>]) -> Totals {
    let mut t = Totals::default();
    for m in meters {
        t.voice_sent += get(&m.voice_sent);
        t.voice_received += get(&m.voice_received);
        t.up_datagrams += get(&m.up.delivered);
        t.up_bytes += get(&m.up.delivered_bytes);
        t.down_bytes += get(&m.bytes_received);
        t.late_frames += get(&m.late_frames);
        t.send_errors += get(&m.up.send_errors) + get(&m.receive_errors);
        t.rejected += get(&m.rejected);
        t.alive += u64::from(!m.ended.load(Ordering::Relaxed));
    }
    t
}

struct Reporter<'a> {
    tx: &'a mpsc::SyncSender<Value>,
    shared: &'a Shared,
    next: Duration,
    previous: (Duration, Totals),
}

impl Reporter<'_> {
    fn send(&self, value: Value) -> io::Result<()> {
        self.tx
            .send(value)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "diagnostic output closed"))
    }

    /// One aggregate row per second; per-bot rows only at the end, so the
    /// log stays small with hundreds of bots.
    fn tick(&mut self, meters: &[Arc<Meter>], phase: &str) -> io::Result<()> {
        let elapsed = self.shared.epoch.elapsed();
        if elapsed < self.next {
            return Ok(());
        }
        self.next = elapsed + Duration::from_secs(1);
        let now = totals(meters);
        let (before, was) = self.previous;
        let seconds = (elapsed - before).as_secs_f64().max(0.001);
        self.previous = (elapsed, now);
        self.send(json!({
            "event": "load_sample", "phase": phase, "elapsed_ms": elapsed.as_millis() as u64,
            "bots": meters.len(), "alive": now.alive,
            "voice_sent": now.voice_sent, "voice_received": now.voice_received,
            "sent_pps": ((now.voice_sent - was.voice_sent) as f64 / seconds).round(),
            "received_pps": ((now.voice_received - was.voice_received) as f64 / seconds).round(),
            "late_frames": now.late_frames, "send_errors": now.send_errors,
            "rejected": now.rejected,
            "worker_overruns": get(&self.shared.overruns),
        }))
    }
}

fn percentile(histogram: &[u64], fraction: f64) -> Option<u64> {
    let total: u64 = histogram.iter().sum();
    if total == 0 {
        return None;
    }
    let rank = ((total as f64 * fraction).ceil() as u64).max(1);
    let mut seen = 0;
    histogram
        .iter()
        .position(|n| {
            seen += n;
            seen >= rank
        })
        .map(|bucket| bucket as u64)
}

/// Runs `cfg.count` light bots: logs them in one after another, measures for
/// `cfg.seconds` once all are in their rooms, then reports and disconnects.
pub fn run_light(
    cfg: Config,
    options: LoadOptions,
    tx: mpsc::SyncSender<Value>,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    cfg.validate_up_to(MAX_LIGHT_BOTS)?;
    if cfg.echo
        || options.speakers > cfg.count
        || !(1..=MAX_WORKERS).contains(&options.workers)
        || options.settle > Duration::from_secs(60)
        || options.warmup > Duration::from_secs(60)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "light bots cannot echo; speakers must not exceed count; workers must be 1..64",
        ));
    }
    raise_file_limit(cfg.count as u64 * 2 + 64)?;
    let shared = Arc::new(Shared {
        epoch: Instant::now(),
        phase: AtomicU8::new(RUN),
        measuring: AtomicBool::new(false),
        senders: RwLock::default(),
        clip: encode(&cfg.samples, cfg.gain)?,
        overruns: AtomicU64::new(0),
    });
    let mut inboxes = Vec::new();
    let mut workers = Vec::new();
    for n in 0..options.workers {
        let (inbox, bots) = mpsc::channel();
        let shared = Arc::clone(&shared);
        inboxes.push(inbox);
        workers.push(
            std::thread::Builder::new()
                .name(format!("bot-load-{n}"))
                .spawn(move || work(bots, shared))?,
        );
    }
    let mut reporter = Reporter {
        tx: &tx,
        shared: &shared,
        next: Duration::ZERO,
        previous: (Duration::ZERO, Totals::default()),
    };
    let mut meters: Vec<Arc<Meter>> = Vec::new();
    let mut window = None;
    let outcome = (|| {
        for index in 0..cfg.count {
            let start_at = shared.epoch + cfg.ramp * index as u32;
            loop {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                reporter.tick(&meters, "ramp")?;
                let left = start_at.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                std::thread::sleep(left.min(Duration::from_millis(20)));
            }
            let speaker = index < options.speakers;
            let bot = login(&cfg, index, speaker, &shared, &stop)?;
            reporter.send(json!({
                "event": "connected", "light": true, "bot": index + 1, "session": bot.session,
                "channel": bot.client.roster().my_channel(), "speaker": speaker,
                "seed": bot.impairment.netem.seed,
            }))?;
            meters.push(Arc::clone(&bot.meter));
            let _ = inboxes[index % options.workers].send(bot);
        }
        let joined = shared.epoch.elapsed();
        while shared.epoch.elapsed() < joined + options.warmup {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            reporter.tick(&meters, "warmup")?;
            std::thread::sleep(Duration::from_millis(20));
        }
        let ready = shared.epoch.elapsed();
        let before: Vec<u64> = meters.iter().map(|m| get(&m.voice_sent)).collect();
        let start = totals(&meters);
        shared.measuring.store(true, Ordering::Relaxed);
        reporter.send(json!({
            "event": "load_ready", "elapsed_ms": ready.as_millis() as u64,
            "joined_ms": joined.as_millis() as u64, "bots": cfg.count,
            "speakers": options.speakers, "rooms": cfg.rooms, "workers": options.workers,
        }))?;
        while shared.epoch.elapsed() < ready + cfg.seconds && !stop.load(Ordering::Relaxed) {
            reporter.tick(&meters, "measure")?;
            std::thread::sleep(Duration::from_millis(20));
        }
        let seconds = (shared.epoch.elapsed() - ready).as_secs_f64();
        // Packets a bot sent inside the window, times the listeners in its room.
        let members = |index: usize| {
            cfg.count / cfg.rooms + usize::from(index % cfg.rooms < cfg.count % cfg.rooms)
        };
        let expected: u64 = meters
            .iter()
            .enumerate()
            .map(|(i, m)| (get(&m.voice_sent) - before[i]) * (members(i) as u64 - 1))
            .sum();
        let streams: usize = (0..options.speakers).map(|i| members(i) - 1).sum();
        window = Some((seconds, start, totals(&meters), expected, streams));
        Ok(())
    })();
    shared.measuring.store(false, Ordering::Relaxed);
    shared.phase.store(DRAIN, Ordering::Relaxed);
    // Speakers stop with a terminator; packets still in flight are collected.
    std::thread::sleep(Duration::from_millis(300));
    let received_after_drain = totals(&meters).voice_received;
    shared.phase.store(STOP, Ordering::Relaxed);
    drop(inboxes);
    let mut bots = Vec::new();
    let mut histogram = vec![0u64; LATENCY_BUCKETS];
    let mut panicked = false;
    for worker in workers {
        match worker.join() {
            Ok((owned, latency)) => {
                bots.extend(owned);
                for (total, n) in histogram.iter_mut().zip(latency) {
                    *total += n;
                }
            }
            Err(_) => panicked = true,
        }
    }
    bots.sort_by_key(|b| b.index);
    let report = (|| {
        let Some((seconds, start, end, expected, streams)) = window else {
            return Ok(());
        };
        // The server tells each client in its heartbeat reply how many of its
        // datagrams it accepted. Wait for the reply that covers the last one.
        let confirmed = |b: &Bot| b.client.server_udp_received() >= get(&b.meter.up.delivered);
        let deadline = Instant::now() + options.settle;
        while Instant::now() < deadline
            && !stop.load(Ordering::Relaxed)
            && !bots.iter().all(confirmed)
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        let (mut rtt, mut latency) = (Spread::default(), Spread::default());
        let (mut gaps, mut reconnects, mut ended, mut down_dropped) = (0, 0, 0, 0);
        let (mut up_sent, mut up_accepted, mut up_compared, mut up_dropped) = (0, 0, 0, 0);
        for bot in &bots {
            let m = &bot.meter;
            let sent = get(&m.up.delivered);
            let accepted = bot.client.server_udp_received();
            let alive = !m.ended.load(Ordering::Relaxed);
            rtt.merge(bot.rtt);
            latency.merge(bot.latency);
            gaps += bot.gaps();
            reconnects += get(&m.reconnects);
            ended += u64::from(!alive);
            down_dropped += get(&m.down_dropped);
            up_dropped += get(&m.up.dropped) + get(&m.up.overflow);
            // A reconnect restarts the server's count for that bot.
            if alive && get(&m.reconnects) == 0 {
                up_compared += 1;
                up_sent += sent;
                up_accepted += accepted.min(sent);
            }
            reporter.send(json!({
                "event": "load_bot", "bot": bot.index + 1, "session": bot.session,
                "channel": bot.room.as_ref().map(|r| r.id), "speaker": bot.speaker,
                "alive": alive, "reconnects": get(&m.reconnects),
                "voice_sent": get(&m.voice_sent), "keepalives_sent": get(&m.keepalives_sent),
                "datagrams_sent": sent, "server_udp_received": accepted,
                "voice_received": get(&m.voice_received), "talkers_heard": bot.tracks.len(),
                "sequence_gaps": bot.gaps(),
                "keepalives_received": get(&m.keepalives_received),
                "rejected": get(&m.rejected), "late_frames": get(&m.late_frames),
                "send_errors": get(&m.up.send_errors),
                "rtt_ms": bot.rtt.mean_ms(), "rtt_max_ms": bot.rtt.max_ms(),
                "latency_ms": bot.latency.mean_ms(), "latency_max_ms": bot.latency.max_ms(),
            }))?;
        }
        let received = received_after_drain - start.voice_received;
        let pct = |lost: u64, of: u64| (of > 0).then(|| round3(lost as f64 * 100.0 / of as f64));
        let mbps = |bytes: u64| round3(bytes as f64 * 8.0 / seconds / 1e6);
        reporter.send(json!({
            "event": "load_summary", "bots": cfg.count, "speakers": options.speakers,
            "rooms": cfg.rooms, "workers": options.workers, "window_s": round3(seconds),
            "forwarded_streams": streams,
            "voice_sent": end.voice_sent - start.voice_sent,
            "expected_deliveries": expected, "voice_received": received,
            "delivery_loss_pct": pct(expected.saturating_sub(received), expected),
            "sequence_gaps": gaps,
            "uplink_compared_bots": up_compared, "uplink_sent": up_sent,
            "uplink_accepted_by_server": up_accepted,
            "uplink_loss_pct": pct(up_sent - up_accepted, up_sent),
            "simulated_up_dropped": up_dropped, "simulated_down_dropped": down_dropped,
            "udp_ingress_mbps": mbps(end.up_bytes - start.up_bytes),
            "udp_egress_mbps": mbps(end.down_bytes - start.down_bytes),
            "latency_ms": latency.mean_ms(), "latency_max_ms": latency.max_ms(),
            "latency_p50_ms": percentile(&histogram, 0.50),
            "latency_p95_ms": percentile(&histogram, 0.95),
            "latency_p99_ms": percentile(&histogram, 0.99),
            "latency_resolution_ms": TICK.as_millis() as u64,
            "rtt_ms": rtt.mean_ms(), "rtt_max_ms": rtt.max_ms(),
            "late_frames": end.late_frames, "send_errors": end.send_errors,
            "rejected": end.rejected, "worker_overruns": get(&shared.overruns),
            "reconnects": reconnects, "ended": ended,
        }))
    })();
    // Creators delete their rooms first: everybody has stopped talking, so
    // being moved to the root channel no longer matters.
    // Ask for all deletions before waiting for any: confirming them one by
    // one takes minutes with a hundred rooms on a busy server.
    let created: Vec<(&Bot, u32)> = bots
        .iter()
        .filter_map(|b| Some((b, b.room.as_ref().filter(|r| r.created)?.id)))
        .filter(|_| !cfg.keep_room)
        .collect();
    for (bot, id) in &created {
        bot.client.delete_channel(*id);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline
        && created
            .iter()
            .any(|(bot, id)| bot.client.roster().channels.contains_key(id))
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    for bot in &bots {
        bot.client.disconnect();
    }
    if panicked {
        return Err(io::Error::other("load worker panicked"));
    }
    outcome.and(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clips_become_one_opus_packet_per_ten_milliseconds() {
        let clip = encode(&crate::audio::tone(), 1.0).unwrap();
        assert_eq!(clip.len(), 100);
        assert!(clip.iter().all(|p| p.len() > 2 && p.len() <= 400));
        // A clip that is not a whole number of frames wraps around.
        assert_eq!(encode(&vec![0.1; FRAME_SAMPLES + 1], 1.0).unwrap().len(), 2);
    }

    #[test]
    fn percentiles_read_the_millisecond_histogram() {
        let mut histogram = vec![0; LATENCY_BUCKETS];
        assert_eq!(percentile(&histogram, 0.5), None);
        histogram[1] = 98;
        histogram[40] = 2;
        assert_eq!(percentile(&histogram, 0.5), Some(1));
        assert_eq!(percentile(&histogram, 0.99), Some(40));
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
use std::net::{TcpListener, UdpSocket};
use std::sync::{atomic::AtomicBool, mpsc, Arc};
use std::time::{Duration, Instant};

use protocol::Invite;
use serde_json::Value;
use server::{conn::Hub, state::Server};
use test_bot::{network::Direction, run_bot, Config};
use transport::{server_config, ServerCert};

fn server() -> (String, Arc<Hub>) {
    server_with(Default::default())
}

fn server_with(config: server::state::Config) -> (String, Arc<Hub>) {
    let cert = ServerCert::generate().unwrap();
    let tls = Arc::new(server_config(&cert).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hub = Arc::new(Hub::new(
        Server::new(config),
        UdpSocket::bind("127.0.0.1:0").unwrap(),
    ));
    let voice = Arc::clone(&hub);
    std::thread::spawn(move || voice.run_voice());
    let accept = Arc::clone(&hub);
    std::thread::spawn(move || server::accept_loop(listener, tls, accept));
    let invite = Invite {
        host: addr.ip().to_string(),
        port: addr.port(),
        cert: cert.fingerprint(),
        code: None,
    };
    (invite.to_code().unwrap(), hub)
}

fn run(configs: Vec<Config>, hub: &Hub) -> Vec<Value> {
    run_beside(configs, hub, 0)
}

/// Like `run`, with `others` clients of the test itself still connected.
fn run_beside(configs: Vec<Config>, hub: &Hub, others: usize) -> Vec<Value> {
    let (tx, rx) = mpsc::sync_channel(1024);
    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = configs
        .into_iter()
        .enumerate()
        .map(|(index, cfg)| {
            let tx = tx.clone();
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || run_bot(cfg, index, tx, stop))
        })
        .collect();
    drop(tx);
    let reports: Vec<_> = rx.iter().collect();
    for worker in workers {
        worker.join().unwrap().unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while hub.user_count() != others && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        hub.user_count(),
        others,
        "bots must disconnect on completion"
    );
    reports
}

fn config(invite: &str, seconds: u64) -> Config {
    let mut cfg = Config::new(invite.into());
    cfg.room = Some("大厅".into());
    cfg.seconds = Duration::from_secs(seconds);
    cfg
}

#[test]
fn multiple_identities_exchange_real_encrypted_audio() {
    let (invite, hub) = server();
    let reports = run(vec![config(&invite, 3); 3], &hub);
    let sessions: std::collections::HashSet<_> = reports
        .iter()
        .filter(|r| r["event"] == "connected")
        .map(|r| r["session"].as_u64().unwrap())
        .collect();
    assert_eq!(sessions.len(), 3);
    let finished: Vec<_> = reports
        .iter()
        .filter(|r| r["event"] == "finished")
        .collect();
    assert_eq!(finished.len(), 3);
    for r in finished {
        assert_eq!(r["udp_ok"], true, "{r}");
        assert!(r["received"].as_u64().unwrap() > 20, "{r}");
        assert!(r["audible_frames"].as_u64().unwrap() > 20, "{r}");
        assert_eq!(r["generation"], 1);
    }
}

#[test]
fn keepalive_only_does_not_report_a_voice_sender() {
    let (invite, hub) = server();
    let mut receiver = config(&invite, 3);
    receiver.silent = true;
    let reports = run(vec![receiver], &hub);
    let finished = reports.iter().find(|r| r["event"] == "finished").unwrap();
    assert_eq!(finished["udp_ok"], true);
    assert!(finished["received"].as_u64().unwrap() > 0);
    assert_eq!(finished["speaking_sessions"], serde_json::json!([]));
}

#[test]
fn encrypted_silent_voice_still_reports_the_actual_sender() {
    let (invite, hub) = server();
    let mut sender = config(&invite, 3);
    sender.gain = 0.0;
    let mut receiver = config(&invite, 3);
    receiver.silent = true;
    let reports = run(vec![sender, receiver], &hub);
    let sender_session = reports
        .iter()
        .find(|r| r["event"] == "connected" && r["bot"] == 1)
        .unwrap()["session"]
        .as_u64()
        .unwrap();
    let samples: Vec<_> = reports
        .iter()
        .filter(|r| r["event"] == "sample" && r["bot"] == 2)
        .collect();
    assert!(samples.iter().any(|r| r["speaking_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|id| id.as_u64() == Some(sender_session))));
    assert!(samples.iter().all(|r| r["audible_frames"] == 0));
}

#[test]
fn echo_returns_audio_to_the_original_sender() {
    let (invite, hub) = server();
    let mut echo = config(&invite, 3);
    echo.echo = true;
    let reports = run(vec![config(&invite, 3), echo], &hub);
    for r in reports.iter().filter(|r| r["event"] == "finished") {
        assert!(r["received"].as_u64().unwrap() > 10, "{r}");
        assert!(r["audible_frames"].as_u64().unwrap() > 10, "{r}");
        assert_eq!(r["echo_overflow"], 0, "{r}");
    }
}

#[test]
fn upstream_outage_keeps_rendering_then_recovers_without_audio_retry_churn() {
    let (invite, hub) = server();
    let mut receiver = config(&invite, 25);
    receiver.silent = true;
    receiver.impairment.outage_at = Duration::from_secs(2);
    receiver.impairment.outage_for = Duration::from_secs(18);
    receiver.impairment.direction = Direction::Up;
    let reports = run(vec![config(&invite, 25), receiver], &hub);
    let reports: Vec<_> = reports.iter().filter(|r| r["bot"] == 2).collect();
    assert!(reports.iter().any(|r| r["action"] == "Lost"), "{reports:?}");
    assert!(
        !reports.iter().any(|r| r["action"] == "RetryVoice"),
        "{reports:?}"
    );
    assert!(
        !reports.iter().any(|r| r["event"] == "tcp_reconnected"),
        "{reports:?}"
    );
    assert!(
        reports.iter().any(|r| r["action"] == "Recovered"),
        "{reports:?}"
    );
    assert!(reports
        .iter()
        .any(|r| r["tcp_active"] == true && r["tcp_ok"] == true));
    let during: Vec<_> = reports
        .iter()
        .filter(|r| {
            r["event"] == "sample" && (5000..12000).contains(&r["elapsed_ms"].as_u64().unwrap())
        })
        .collect();
    assert!(during.len() >= 3);
    assert!(
        during.last().unwrap()["audible_frames"].as_u64().unwrap()
            > during.first().unwrap()["audible_frames"].as_u64().unwrap() + 100
    );
    let final_report = reports.iter().find(|r| r["event"] == "finished").unwrap();
    assert_eq!(final_report["udp_ok"], true, "{final_report}");
    assert_eq!(final_report["audio_opens"], 1, "{final_report}");
}

#[test]
fn unknown_room_still_disconnects() {
    let (invite, hub) = server();
    let mut cfg = config(&invite, 1);
    cfg.room = Some("does-not-exist".into());
    cfg.create_room = false;
    let (tx, _rx) = mpsc::sync_channel(32);
    assert!(run_bot(cfg, 0, tx, Arc::new(AtomicBool::new(false))).is_err());
    let deadline = Instant::now() + Duration::from_secs(3);
    while hub.user_count() != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(hub.user_count(), 0);
}

#[test]
fn cli_loops_wav_and_writes_private_jsonl_without_overwriting() {
    let (invite, hub) = server();
    let dir = std::env::temp_dir().join(format!(
        "gouhuo-bot-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let invite_file = dir.join("invite.txt");
    let wav_file = dir.join("voice.wav");
    let log = dir.join("bots.jsonl");
    std::fs::write(&invite_file, &invite).unwrap();
    // Real stereo PCM16 WAV at 8 kHz exercises mixing and 48 kHz resampling.
    let pcm: Vec<u8> = (0..8000)
        .flat_map(|i| {
            let sample =
                (((i as f64 * 440.0 * std::f64::consts::TAU / 8000.0).sin()) * 6000.0) as i16;
            [sample.to_le_bytes(), sample.to_le_bytes()].concat()
        })
        .collect();
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    for n in [1u16, 2] {
        wav.extend_from_slice(&n.to_le_bytes());
    }
    for n in [8000u32, 32000] {
        wav.extend_from_slice(&n.to_le_bytes());
    }
    for n in [4u16, 16] {
        wav.extend_from_slice(&n.to_le_bytes());
    }
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(&pcm);
    std::fs::write(&wav_file, wav).unwrap();
    let decoded = test_bot::audio::load_wav(&wav_file).unwrap();
    assert_eq!(decoded.len(), 48000);
    let command = || {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_gouhuo-bot"));
        cmd.arg("--invite-file")
            .arg(&invite_file)
            .args(["--count", "2", "--seconds", "3", "--room", "大厅", "--play"])
            .arg(&wav_file)
            .arg("--log")
            .arg(&log);
        cmd
    };
    let output = command().output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(!text.contains(&invite));
    let rows: Vec<Value> = text
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let finished: Vec<_> = rows.iter().filter(|r| r["event"] == "finished").collect();
    assert_eq!(finished.len(), 2);
    for r in finished {
        assert!(r["audible_frames"].as_u64().unwrap() > 20, "{r}");
    }
    assert!(!command().output().unwrap().status.success());
    assert_eq!(std::fs::read_to_string(&log).unwrap(), text);
    let listener_log = dir.join("listeners.jsonl");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_gouhuo-bot"))
        .arg("--invite-file")
        .arg(&invite_file)
        .args(["--count", "2", "--speakers", "1", "--seconds", "3"])
        .arg("--log")
        .arg(&listener_log)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rows: Vec<Value> = std::fs::read_to_string(&listener_log)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let receiver = rows
        .iter()
        .find(|r| r["event"] == "finished" && r["bot"] == 2)
        .unwrap();
    assert_eq!(receiver["sent"], 0);
    assert!(
        receiver["audible_frames"].as_u64().unwrap() > 20,
        "{receiver}"
    );
    let root = row(&rows, "connected")["channel"].clone();
    assert!(root.is_u64());
    // The command line from issue #20: no invitation among the arguments,
    // and a room that does not exist yet.
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_gouhuo-bot"))
        .env("GOUHUO_BOT_INVITE", &invite)
        .args(["--room", "match-1", "--count", "2", "--play"])
        .arg(&wav_file)
        .args(["--seconds", "2"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rows: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let joined: Vec<_> = rows.iter().filter(|r| r["event"] == "connected").collect();
    assert_eq!(joined.len(), 2);
    assert_eq!(joined[0]["channel"], joined[1]["channel"]);
    assert_ne!(joined[0]["channel"], root, "a new room, not the lobby");
    let light_log = dir.join("light.jsonl");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_gouhuo-bot"))
        .env("GOUHUO_BOT_INVITE_FILE", &invite_file)
        .args(["--light", "--room", "match", "--rooms", "2", "--count", "4"])
        .args(["--seconds", "1", "--log"])
        .arg(&light_log)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = std::fs::read_to_string(&light_log).unwrap();
    assert!(!text.contains(&invite));
    let summary: Value = text
        .lines()
        .map(|s| serde_json::from_str::<Value>(s).unwrap())
        .find(|r| r["event"] == "load_summary")
        .unwrap();
    assert_eq!(summary["forwarded_streams"], 4, "{summary}");
    assert!(
        summary["voice_received"].as_u64().unwrap() > 300,
        "{summary}"
    );
    std::fs::remove_file(&light_log).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while hub.user_count() != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(hub.user_count(), 0);
    std::fs::write(&wav_file, b"not a WAV").unwrap();
    assert!(test_bot::audio::load_wav(&wav_file).is_err());
    for path in [&invite_file, &wav_file, &log, &listener_log] {
        std::fs::remove_file(path).unwrap();
    }
    std::fs::remove_dir(dir).unwrap();
}

fn blocked_udp_falls_back_and_returns(direction: Direction) {
    let (invite, hub) = server();
    let mut blocked = config(&invite, 25);
    blocked.impairment.outage_at = Duration::ZERO;
    blocked.impairment.outage_for = Duration::from_secs(16);
    blocked.impairment.direction = direction;
    let reports = run(vec![blocked, config(&invite, 25)], &hub);
    for bot in [1, 2] {
        let middle: Vec<_> = reports
            .iter()
            .filter(|r| {
                r["bot"] == bot
                    && r["event"] == "sample"
                    && (12000..16000).contains(&r["elapsed_ms"].as_u64().unwrap())
            })
            .collect();
        assert!(middle.len() >= 3, "{reports:?}");
        assert!(
            middle.last().unwrap()["audible_frames"].as_u64().unwrap()
                > middle.first().unwrap()["audible_frames"].as_u64().unwrap() + 50,
            "TLS/UDP mixed peers must hear each other: {middle:?}"
        );
        let final_row = reports
            .iter()
            .find(|r| r["bot"] == bot && r["event"] == "finished")
            .unwrap();
        assert_eq!(final_row["udp_ok"], true, "{final_row}");
        assert_eq!(final_row["tcp_active"], false, "{final_row}");
        assert_eq!(final_row["audio_opens"], 1, "{final_row}");
        assert_eq!(final_row["generation"], 1, "{final_row}");
    }
    assert!(reports.iter().any(|r| r["bot"] == 1 && r["tcp_ok"] == true));
    assert!(!reports.iter().any(|r| r["event"] == "tcp_reconnected"
        || r["action"] == "RetryVoice"
        || r["action"] == "Reconnect"));
}

#[test]
fn blocked_both_directions_falls_back_and_returns_without_reopening_audio() {
    blocked_udp_falls_back_and_returns(Direction::Both);
}

#[test]
fn blocked_downlink_falls_back_and_returns_without_reopening_audio() {
    blocked_udp_falls_back_and_returns(Direction::Down);
}

/// A human-like observer: what the channel list looks like to other clients.
fn observer(invite: &str) -> client_core::Client {
    let identity = voice_core::identity::Identity::generate().unwrap();
    let (client, events) = client_core::Client::connect(invite, &identity, "observer").unwrap();
    // Dropping the receiver would stop the client from following the roster.
    std::mem::forget(events);
    client
}

fn rooms_named(client: &client_core::Client, prefix: &str) -> Vec<(String, usize)> {
    let roster = client.roster();
    roster
        .channels
        .values()
        .filter(|c| c.name.starts_with(prefix))
        .map(|c| (c.name.clone(), roster.users_in(c.id).len()))
        .collect()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_missing_named_room_is_created_shared_and_removed() {
    let (invite, hub) = server();
    let watcher = observer(&invite);
    let mut cfg = config(&invite, 3);
    cfg.room = Some("match-1".into());
    cfg.count = 3;
    cfg.ramp = Duration::from_millis(50);
    let rows = std::thread::scope(|scope| {
        let bots = scope.spawn(|| {
            let (tx, rx) = mpsc::sync_channel(1024);
            let stop = Arc::new(AtomicBool::new(false));
            let workers: Vec<_> = (0..3)
                .map(|index| {
                    let (cfg, tx, stop) = (cfg.clone(), tx.clone(), Arc::clone(&stop));
                    std::thread::spawn(move || {
                        std::thread::sleep(cfg.ramp * index as u32);
                        run_bot(cfg, index, tx, stop)
                    })
                })
                .collect();
            drop(tx);
            let rows: Vec<Value> = rx.iter().collect();
            for worker in workers {
                worker.join().unwrap().unwrap();
            }
            rows
        });
        wait_for("all bots in the created room", || {
            rooms_named(&watcher, "match-1") == [("match-1".to_owned(), 3)]
        });
        bots.join().unwrap()
    });
    let channels: std::collections::HashSet<_> = rows
        .iter()
        .filter(|r| r["event"] == "connected")
        .map(|r| r["channel"].as_u64().unwrap())
        .collect();
    assert_eq!(channels.len(), 1, "one room, not one copy per bot");
    for r in rows.iter().filter(|r| r["event"] == "finished") {
        assert!(r["audible_frames"].as_u64().unwrap() > 20, "{r}");
    }
    wait_for("the created room to be removed", || {
        rooms_named(&watcher, "match-1").is_empty()
    });
    watcher.disconnect();
    wait_for("everyone to leave", || hub.user_count() == 0);
}

#[test]
fn kept_rooms_stay_and_are_reused_by_the_next_run() {
    let (invite, hub) = server();
    let watcher = observer(&invite);
    let mut cfg = config(&invite, 1);
    cfg.room = Some("lobby-2".into());
    cfg.keep_room = true;
    run_beside(vec![cfg.clone()], &hub, 1);
    assert_eq!(rooms_named(&watcher, "lobby-2").len(), 1);
    // The room exists now, so a run that may not create rooms can join it.
    cfg.create_room = false;
    cfg.keep_room = false;
    run_beside(vec![cfg], &hub, 1);
    assert_eq!(
        rooms_named(&watcher, "lobby-2").len(),
        1,
        "a bot only removes rooms it created"
    );
    watcher.disconnect();
}

#[test]
fn a_guest_invitation_cannot_create_rooms_and_says_so() {
    // The server has a join code but does not require it: without the code
    // a client is a guest, and guests may not create channels.
    let (invite, hub) = server_with(server::state::Config {
        invite_code: Some("letmein".into()),
        ..Default::default()
    });
    let mut cfg = config(&invite, 1);
    cfg.room = Some("match-1".into());
    let (tx, _rx) = mpsc::sync_channel(32);
    let error = run_bot(cfg.clone(), 0, tx, Arc::new(AtomicBool::new(false))).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    wait_for("the guest to leave", || hub.user_count() == 0);
    // Existing channels still work for guests.
    cfg.room = Some("大厅".into());
    run(vec![cfg], &hub);
}

fn light(cfg: Config, options: test_bot::light::LoadOptions) -> (Vec<Value>, std::io::Result<()>) {
    let (tx, rx) = mpsc::sync_channel(4096);
    let result = test_bot::light::run_light(cfg, options, tx, Arc::new(AtomicBool::new(false)));
    (rx.iter().collect(), result)
}

fn row<'a>(rows: &'a [Value], event: &str) -> &'a Value {
    rows.iter()
        .find(|r| r["event"] == event)
        .unwrap_or_else(|| panic!("no {event} row in {rows:?}"))
}

#[test]
fn light_bots_load_several_rooms_and_account_for_every_packet() {
    let (invite, hub) = server();
    let watcher = observer(&invite);
    let mut cfg = config(&invite, 3);
    cfg.room = Some("load".into());
    cfg.count = 6;
    cfg.rooms = 2;
    cfg.ramp = Duration::from_millis(20);
    let mut options = test_bot::light::LoadOptions::new(&cfg);
    // Bots 1..4 talk: two talkers and one listener in each room.
    options.speakers = 4;
    options.workers = 2;
    let (rows, result) = light(cfg, options);
    result.unwrap();
    let summary = row(&rows, "load_summary");
    assert_eq!(summary["forwarded_streams"], 8, "{summary}");
    let sent = summary["voice_sent"].as_u64().unwrap();
    assert!((1000..=1300).contains(&sent), "4 talkers x 3 s: {summary}");
    let expected = summary["expected_deliveries"].as_u64().unwrap();
    assert_eq!(expected, sent * 2);
    let received = summary["voice_received"].as_u64().unwrap();
    assert!(received.abs_diff(expected) <= expected / 50, "{summary}");
    // Clean loopback: the server accepted every datagram it was sent.
    assert_eq!(summary["uplink_compared_bots"], 6, "{summary}");
    assert_eq!(
        summary["uplink_sent"], summary["uplink_accepted_by_server"],
        "{summary}"
    );
    assert_eq!(summary["sequence_gaps"], 0, "{summary}");
    assert_eq!(summary["rejected"], 0, "{summary}");
    assert_eq!(summary["ended"], 0, "{summary}");
    assert!(
        summary["latency_p99_ms"].as_u64().unwrap() < 100,
        "{summary}"
    );
    assert!(summary["rtt_ms"].as_f64().unwrap() < 100.0, "{summary}");
    let bots: Vec<_> = rows.iter().filter(|r| r["event"] == "load_bot").collect();
    assert_eq!(bots.len(), 6);
    for bot in bots {
        // A talker hears the other talker in its room, a listener both.
        let talkers = if bot["speaker"] == true { 1 } else { 2 };
        assert_eq!(bot["talkers_heard"], talkers, "{bot}");
        assert!(bot["keepalives_received"].as_u64().unwrap() >= 1, "{bot}");
    }
    assert_eq!(rows.iter().filter(|r| r["event"] == "connected").count(), 6);
    assert!(rows.iter().any(|r| r["event"] == "load_sample"));
    wait_for("load rooms to be removed", || {
        rooms_named(&watcher, "load").is_empty()
    });
    watcher.disconnect();
    wait_for("everyone to leave", || hub.user_count() == 0);
}

#[test]
fn light_bots_apply_the_seeded_loss_to_their_own_traffic() {
    let (invite, hub) = server();
    let mut cfg = config(&invite, 2);
    cfg.count = 3;
    cfg.impairment.netem.loss = 0.2;
    cfg.impairment.netem.owd_ms = 20.0;
    cfg.impairment.netem.jitter_ms = 5.0;
    let mut options = test_bot::light::LoadOptions::new(&cfg);
    options.settle = Duration::ZERO;
    // The drop counters cover the whole run; without a warm-up the run is
    // the measured window plus a few milliseconds of logins.
    options.warmup = Duration::ZERO;
    let (rows, result) = light(cfg, options);
    result.unwrap();
    let summary = row(&rows, "load_summary");
    let sent = summary["voice_sent"].as_u64().unwrap();
    let dropped = summary["simulated_up_dropped"].as_u64().unwrap();
    // Every frame is offered; about a fifth is dropped before the socket.
    assert!(dropped > sent / 10 && dropped < sent / 2, "{summary}");
    assert!(summary["simulated_down_dropped"].as_u64().unwrap() > 0);
    assert!(summary["sequence_gaps"].as_u64().unwrap() > 0, "{summary}");
    assert!(
        summary["latency_p50_ms"].as_u64().unwrap() >= 15,
        "{summary}"
    );
    assert_eq!(summary["rejected"], 0, "{summary}");
    wait_for("everyone to leave", || hub.user_count() == 0);
}

#[test]
fn a_full_bot_decodes_what_a_light_bot_sends() {
    let (invite, hub) = server();
    let mut listener = config(&invite, 4);
    listener.silent = true;
    let mut talker = config(&invite, 3);
    talker.count = 1;
    let options = test_bot::light::LoadOptions {
        settle: Duration::ZERO,
        ..test_bot::light::LoadOptions::new(&talker)
    };
    let (rows, load) = std::thread::scope(|scope| {
        let full = scope.spawn(|| run_beside(vec![listener], &hub, 0));
        std::thread::sleep(Duration::from_millis(300));
        let (load, result) = light(talker, options);
        result.unwrap();
        (full.join().unwrap(), load)
    });
    let finished = row(&rows, "finished");
    assert!(
        finished["audible_frames"].as_u64().unwrap() > 100,
        "{finished}"
    );
    let session = row(&load, "connected")["session"].as_u64().unwrap();
    assert!(rows.iter().any(|r| r["speaking_sessions"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id.as_u64() == Some(session)))));
    // Nobody else talks, so the light bot hears nothing but its keepalives.
    assert_eq!(row(&load, "load_summary")["voice_received"], 0);
}

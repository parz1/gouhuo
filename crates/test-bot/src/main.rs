// SPDX-License-Identifier: GPL-3.0-or-later
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use test_bot::light::{run_light, LoadOptions, MAX_LIGHT_BOTS, MAX_WORKERS};
use test_bot::{audio, network::Direction, run_bot, Config, MAX_BOTS};

const HELP: &str = "gouhuo-bot [invite] [options]
  gouhuo-bot --room match-1 --count 8 --play voice.wav
The invitation is the first of: the argument, --invite-file, $GOUHUO_BOT_INVITE,
the file named by $GOUHUO_BOT_INVITE_FILE.
  --invite-file FILE       Read an invitation without placing it in shell history
  --room NAME_OR_ID        Join this channel; a missing name is created, and
                           removed again when the bots leave
  --rooms K                Spread bots round-robin over NAME-1 .. NAME-K, 1..127
  --no-create-room         Fail instead of creating a missing room
  --keep-room              Leave rooms created by this run on the server
  --count N                Independent bots, 1..256, or 1..2048 with --light
                           (default 1)
  --ramp-ms N              Delay between bot starts, 0..1000 (default 100, or
                           20 with --light)
  --speakers N             Only first N bots transmit; others receive (default all)
  --seconds N              Duration per connected bot, 0<N<=86400 (default 60);
                           with --light, counted once every bot has joined
  --name PREFIX            Nickname prefix (default bot)
  --play FILE.wav          Loop 16-bit PCM WAV, mono/stereo, 8–96 kHz
  --echo                   Echo received mixed audio with ~200 ms delay; count=1
  --silent                 Receive only (mutually exclusive with play/echo)
  --gain N                 Input gain 0..1 (default 1)
  --light                  Server load test: real login and encrypted UDP, but
                           received audio is counted instead of decoded
  --workers N              Threads driving the light bots, 1..64
  --warmup-seconds N       Light bots: pause between the last login and the
                           measured window, 0..60 (default 3)
  --loss PERCENT           Loss per direction, 0..100
  --delay-ms N             One-way delay, 0..5000
  --jitter-ms N            Gaussian jitter stddev, 0..5000
  --seed N                 Repeat random decisions for the same input packet stream
  --outage-at N            UDP outage start in seconds after bot voice startup
  --outage-seconds N       Outage duration; TCP stays connected
  --outage-direction up|down|both (default both)
  --log FILE.jsonl         New diagnostic file; otherwise JSONL goes to stdout
  --help                   Show this help
No microphone, speaker, GUI or persisted identity is used.";

const INVITE_ENV: &str = "GOUHUO_BOT_INVITE";
const INVITE_FILE_ENV: &str = "GOUHUO_BOT_INVITE_FILE";

struct Args {
    cfg: Config,
    log: Option<PathBuf>,
    speakers: Option<usize>,
    /// Set for `--light`: one load generator instead of `count` full bots.
    light: Option<LoadOptions>,
}

fn invalid(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, text)
}
fn duration(value: &str) -> io::Result<Duration> {
    let n = value
        .parse::<f64>()
        .map_err(|_| invalid("invalid duration"))?;
    if !n.is_finite() || !(0.0..=86400.0).contains(&n) {
        return Err(invalid(
            "duration must be finite and within 0..86400 seconds",
        ));
    }
    Ok(Duration::from_secs_f64(n))
}

fn read_invite(path: &Path) -> io::Result<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(65537)
        .read_to_string(&mut text)?;
    if text.len() > 65536 {
        return Err(invalid("invitation file exceeds 64 KiB"));
    }
    Ok(text.trim().to_owned())
}

fn parse(args: impl IntoIterator<Item = String>) -> io::Result<Args> {
    parse_with(args, |name| std::env::var(name).ok())
}

fn parse_with(
    args: impl IntoIterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
) -> io::Result<Args> {
    let mut cfg = Config::new(String::new());
    let mut args = args.into_iter();
    let mut log = None;
    let mut invite_file = None;
    let mut play = None;
    let mut ramp = None;
    let mut speakers = None;
    let mut light = false;
    let mut workers = None;
    let mut warmup = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--echo" => cfg.echo = true,
            "--silent" => cfg.silent = true,
            "--light" => light = true,
            "--keep-room" => cfg.keep_room = true,
            "--no-create-room" => cfg.create_room = false,
            _ if !flag.starts_with('-') && cfg.invite.is_empty() => cfg.invite = flag,
            _ => {
                let value = args.next().ok_or_else(|| invalid("missing option value"))?;
                match flag.as_str() {
                    "--invite-file" => invite_file = Some(PathBuf::from(value)),
                    "--room" => cfg.room = Some(value),
                    "--rooms" => {
                        cfg.rooms = value.parse().map_err(|_| invalid("invalid room count"))?
                    }
                    "--count" => cfg.count = value.parse().map_err(|_| invalid("invalid count"))?,
                    "--speakers" => {
                        speakers = Some(
                            value
                                .parse::<usize>()
                                .map_err(|_| invalid("invalid speaker count"))?,
                        )
                    }
                    "--warmup-seconds" => warmup = Some(duration(&value)?),
                    "--workers" => {
                        workers = Some(
                            value
                                .parse::<usize>()
                                .map_err(|_| invalid("invalid worker count"))?,
                        )
                    }
                    "--ramp-ms" => {
                        let ms = value.parse::<u64>().map_err(|_| invalid("invalid ramp"))?;
                        if ms > 1000 {
                            return Err(invalid("ramp must be within 0..1000 ms"));
                        }
                        ramp = Some(Duration::from_millis(ms));
                    }
                    "--seconds" => cfg.seconds = duration(&value)?,
                    "--name" => cfg.name = value,
                    "--play" => play = Some(PathBuf::from(value)),
                    "--gain" => cfg.gain = value.parse().map_err(|_| invalid("invalid gain"))?,
                    "--loss" => {
                        cfg.impairment.netem.loss =
                            value.parse::<f64>().map_err(|_| invalid("invalid loss"))? / 100.0
                    }
                    "--delay-ms" => {
                        cfg.impairment.netem.owd_ms =
                            value.parse().map_err(|_| invalid("invalid delay"))?
                    }
                    "--jitter-ms" => {
                        cfg.impairment.netem.jitter_ms =
                            value.parse().map_err(|_| invalid("invalid jitter"))?
                    }
                    "--seed" => {
                        cfg.impairment.netem.seed =
                            value.parse().map_err(|_| invalid("invalid seed"))?
                    }
                    "--outage-at" => cfg.impairment.outage_at = duration(&value)?,
                    "--outage-seconds" => cfg.impairment.outage_for = duration(&value)?,
                    "--outage-direction" => {
                        cfg.impairment.direction = match value.as_str() {
                            "up" => Direction::Up,
                            "down" => Direction::Down,
                            "both" => Direction::Both,
                            _ => return Err(invalid("outage direction must be up, down or both")),
                        }
                    }
                    "--log" => log = Some(PathBuf::from(value)),
                    _ => return Err(invalid("unknown option; use --help")),
                }
            }
        }
    }
    if let Some(path) = invite_file {
        if !cfg.invite.is_empty() {
            return Err(invalid("choose an invitation or --invite-file"));
        }
        cfg.invite = read_invite(&path)?;
    } else if cfg.invite.is_empty() {
        // `gouhuo-bot --room match-1 --count 8 --play voice.wav` names no
        // server: the invitation is a secret, so it comes from the environment.
        if let Some(invite) = env(INVITE_ENV).filter(|s| !s.trim().is_empty()) {
            cfg.invite = invite.trim().to_owned();
        } else if let Some(path) = env(INVITE_FILE_ENV).filter(|s| !s.is_empty()) {
            cfg.invite = read_invite(Path::new(&path))?;
        }
    }
    if cfg.invite.is_empty() {
        return Err(invalid(
            "an invitation is required: pass it, use --invite-file or set GOUHUO_BOT_INVITE",
        ));
    }
    if play.is_some() && (cfg.echo || cfg.silent) {
        return Err(invalid("play, echo and silent are mutually exclusive"));
    }
    if let Some(path) = play {
        cfg.samples = audio::load_wav(&path)?;
    }
    cfg.ramp = ramp.unwrap_or(Duration::from_millis(if light { 20 } else { 100 }));
    if !(1..=if light { MAX_LIGHT_BOTS } else { MAX_BOTS }).contains(&cfg.count) {
        return Err(invalid(
            "count must be within 1..256, or 1..2048 with --light",
        ));
    }
    if light && cfg.echo {
        return Err(invalid("light bots do not decode audio and cannot echo"));
    }
    // The light count limit is checked above; everything else is shared.
    Config {
        count: cfg.count.min(MAX_BOTS),
        ..cfg.clone()
    }
    .validate()?;
    if cfg.rooms > cfg.count {
        return Err(invalid("rooms must not exceed count"));
    }
    if speakers.is_some_and(|n| n == 0 || n > cfg.count) || (speakers.is_some() && cfg.silent) {
        return Err(invalid(
            "speakers must be within 1..count and cannot accompany silent",
        ));
    }
    if workers.is_some_and(|n| !light || !(1..=MAX_WORKERS).contains(&n)) {
        return Err(invalid("workers must be within 1..64 and needs --light"));
    }
    if warmup.is_some_and(|d| !light || d > Duration::from_secs(60)) {
        return Err(invalid("warm-up must be within 0..60 s and needs --light"));
    }
    let light = light.then(|| {
        let mut options = LoadOptions::new(&cfg);
        options.speakers = speakers.unwrap_or(options.speakers);
        options.workers = workers.unwrap_or(options.workers);
        options.warmup = warmup.unwrap_or(options.warmup);
        options
    });
    Ok(Args {
        cfg,
        log,
        speakers,
        light,
    })
}

fn run(args: Args) -> io::Result<()> {
    let mut output: Box<dyn Write> = match args.log {
        Some(path) => Box::new(
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)?,
        ),
        None => Box::new(io::stdout()),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::sync_channel(1024);
    let mut workers = Vec::new();
    let epoch = std::time::Instant::now();
    if let Some(options) = args.light {
        let (cfg, tx, stop) = (args.cfg.clone(), tx.clone(), Arc::clone(&stop));
        workers.push(std::thread::spawn(move || {
            let result = run_light(cfg, options, tx.clone(), Arc::clone(&stop));
            if let Err(e) = &result {
                stop.store(true, Ordering::Relaxed);
                let _ = tx.send(serde_json::json!({"event":"error", "error":e.to_string()}));
            }
            result
        }));
    }
    let full_bots = if args.light.is_some() {
        0
    } else {
        args.cfg.count
    };
    for index in 0..full_bots {
        let mut cfg = args.cfg.clone();
        if args.speakers.is_some_and(|n| index >= n) {
            cfg.silent = true;
        }
        let tx = tx.clone();
        let stop = Arc::clone(&stop);
        let start_at = epoch + args.cfg.ramp * index as u32;
        workers.push(std::thread::spawn(move || {
            while std::time::Instant::now() < start_at {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                std::thread::sleep(
                    start_at
                        .saturating_duration_since(std::time::Instant::now())
                        .min(Duration::from_millis(20)),
                );
            }
            let result = run_bot(cfg, index, tx.clone(), Arc::clone(&stop));
            if let Err(e) = &result {
                stop.store(true, Ordering::Relaxed);
                let _ = tx.send(
                    serde_json::json!({"event":"error", "bot":index + 1, "error":e.to_string()}),
                );
            }
            result
        }));
    }
    drop(tx);
    let mut write_result = Ok(());
    for message in &rx {
        write_result = (|| {
            serde_json::to_writer(&mut output, &message)?;
            writeln!(output)?;
            output.flush()
        })();
        if write_result.is_err() {
            stop.store(true, Ordering::Relaxed);
            break;
        }
    }
    drop(rx); // Unblocks producers if output failed.
    let mut bot_result = Ok(());
    for worker in workers {
        match worker.join() {
            Ok(Err(e)) => bot_result = Err(e),
            Err(_) => bot_result = Err(io::Error::other("bot worker panicked")),
            _ => {}
        }
    }
    write_result.and(bot_result)
}

fn main() -> std::process::ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.iter().any(|s| s == "--help" || s == "-h") {
        println!("{HELP}");
        return std::process::ExitCode::SUCCESS;
    }
    match parse(args).and_then(run) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("gouhuo-bot: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(options: &[&str], invite: Option<&str>) -> io::Result<Args> {
        let invite = invite.map(str::to_owned);
        parse_with(options.iter().map(|s| s.to_string()), |name| {
            invite.clone().filter(|_| name == INVITE_ENV)
        })
    }

    #[test]
    fn invalid_cli_values_never_start_a_session() {
        for options in [
            vec!["--seconds", "NaN"],
            vec!["--seconds", "-1"],
            vec!["--count", "0"],
            vec!["--count", "257"],
            vec!["--light", "--count", "2049"],
            vec!["--ramp-ms", "1001"],
            vec!["--speakers", "0"],
            vec!["--speakers", "2"],
            vec!["--silent", "--speakers", "1"],
            vec!["--loss", "101"],
            vec!["--jitter-ms", "inf"],
            vec!["--echo", "--count", "2"],
            vec!["--echo", "--silent"],
            vec!["--echo", "--light"],
            vec!["--rooms", "2"],
            vec!["--room", "a", "--rooms", "0"],
            vec!["--room", "a", "--rooms", "3", "--count", "2"],
            vec!["--room", "a", "--rooms", "128", "--count", "200", "--light"],
            vec!["--workers", "2"],
            vec!["--light", "--workers", "65"],
            vec!["--warmup-seconds", "1"],
            vec!["--light", "--warmup-seconds", "61"],
            vec!["--unknown", "x"],
            vec!["--count"],
        ] {
            assert!(
                parsed(&options, Some("unused-invite")).is_err(),
                "{options:?}"
            );
        }
    }

    #[test]
    fn the_command_line_from_the_issue_needs_only_an_invitation_in_the_environment() {
        let line = ["--room", "match-1", "--count", "8"];
        assert!(parsed(&line, None).is_err());
        assert!(parsed(&line, Some("  ")).is_err());
        let args = parsed(&line, Some(" gouhuo://j/abc\n")).unwrap();
        assert_eq!(args.cfg.invite, "gouhuo://j/abc");
        assert_eq!(args.cfg.room.as_deref(), Some("match-1"));
        assert_eq!((args.cfg.count, args.cfg.rooms), (8, 1));
        assert!(args.cfg.create_room && !args.cfg.keep_room && args.light.is_none());
        assert_eq!(args.cfg.ramp, Duration::from_millis(100));
        // An explicit invitation wins over the environment.
        let args = parsed(&["gouhuo://j/explicit", "--room", "a"], Some("ignored")).unwrap();
        assert_eq!(args.cfg.invite, "gouhuo://j/explicit");
    }

    #[test]
    fn light_mode_lifts_the_bot_limit_and_spreads_rooms() {
        let args = parsed(
            &[
                "--light",
                "--count",
                "400",
                "--room",
                "match",
                "--rooms",
                "50",
                "--speakers",
                "100",
                "--no-create-room",
                "--keep-room",
            ],
            Some("x"),
        )
        .unwrap();
        let options = args.light.unwrap();
        assert_eq!((options.speakers, args.cfg.rooms), (100, 50));
        assert!(options.workers >= 1);
        assert_eq!(args.cfg.ramp, Duration::from_millis(20));
        assert!(!args.cfg.create_room && args.cfg.keep_room);
        assert_eq!(
            test_bot::room_name(&args.cfg, 51).as_deref(),
            Some("match-2")
        );
        let silent = parsed(&["--light", "--silent", "--count", "3"], Some("x")).unwrap();
        assert_eq!(silent.light.unwrap().speakers, 0);
    }
}

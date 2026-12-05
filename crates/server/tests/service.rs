// SPDX-License-Identifier: MPL-2.0
#![cfg(unix)]

//! 真的把 `gouhuo-server` 起起来，当成一个 Unix 服务来对待：发信号停它、
//! 看它在磁盘上留下的文件是什么权限。
//!
//! 这些都是进程级的行为（信号屏蔽字、umask），在测试进程里调函数测不出来，
//! 也不该在测试进程里改 —— 所以每个用例起一个子进程。

use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 等服务端起来 / 停下最多等多久。本机上正常是几十毫秒；这个值只防挂死。
const WAIT: Duration = Duration::from_secs(20);

struct RunningServer {
    child: Child,
    port: u16,
    /// 启动横幅里的邀请链接（第一条 `gouhuo://`）。
    invite: String,
    stderr: Receiver<String>,
    /// **必须一直留着。** 丢掉它，读线程就退出并关掉管道，服务端接下来的
    /// `println!`（横幅还没打完）会撞上已关闭的管道而 panic，以 101 退出 ——
    /// 测试就会时灵时不灵。
    _stdout: Receiver<String>,
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 用完就删的数据目录位置。**不预先创建** —— 「目录是服务端自己建的」
/// 正是要测的情况之一。
struct DataDir(PathBuf);

impl DataDir {
    fn new(name: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Self(std::env::temp_dir().join(format!(
            "gouhuo-service-test-{name}-{}-{unique}",
            std::process::id()
        )))
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for DataDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 找一个 TCP 和 UDP 此刻都空着的端口。
///
/// 用例是并行跑的，而系统很乐意把刚放手的端口再发给下一个来要的 ——
/// 所以这个进程里发出去过的端口不再发第二次。别的进程仍然可能抢走它，
/// 那种情况由 [`start`] 换一个端口重来。
fn free_port() -> u16 {
    static HANDED_OUT: Mutex<Vec<u16>> = Mutex::new(Vec::new());
    loop {
        let tcp = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = tcp.local_addr().unwrap().port();
        if UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).is_err() {
            continue;
        }
        let mut handed_out = HANDED_OUT.lock().unwrap();
        if !handed_out.contains(&port) {
            handed_out.push(port);
            return port;
        }
    }
}

fn lines(source: impl Read + Send + 'static) -> Receiver<String> {
    let (sender, receiver) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(source).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    receiver
}

/// 起服务端，等到它打出邀请链接（这时两个端口都已经绑好了）。
///
/// `wrapper` 非空时通过 `sh -c <wrapper>` 起，脚本里用 `exec "$0"` 换成服务端 ——
/// 用来在启动前改信号的处置方式。
fn start(data: &DataDir, wrapper: Option<&str>) -> RunningServer {
    let binary = env!("CARGO_BIN_EXE_gouhuo-server");
    let existed = data.0.exists();
    for _ in 0..5 {
        let port = free_port();
        let mut command = match wrapper {
            Some(script) => {
                let mut command = Command::new("sh");
                command.args(["-c", script, binary]);
                command
            }
            None => Command::new(binary),
        };
        let mut child = command
            .env("GOUHUO_PORT", port.to_string())
            .env("GOUHUO_DATA", &data.0)
            .env("GOUHUO_HOST", "127.0.0.1")
            .env_remove("GOUHUO_INVITE")
            .env_remove("GOUHUO_WEB_LISTEN")
            .env_remove("GOUHUO_JOIN_URL")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = lines(child.stdout.take().unwrap());
        let stderr = lines(child.stderr.take().unwrap());

        let deadline = Instant::now() + WAIT;
        let invite = loop {
            match stdout.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(line) => {
                    if let Some(at) = line.find("gouhuo://") {
                        break Some(line[at..].trim().to_string());
                    }
                }
                Err(_) => break None,
            }
        };
        if let Some(invite) = invite {
            return RunningServer {
                child,
                port,
                invite,
                stderr,
                _stdout: stdout,
            };
        }
        // 没起来：端口在放手之后被抢了就换一个，别的原因直接报。
        let _ = child.kill();
        let _ = child.wait();
        let errors: Vec<String> = stderr.try_iter().collect();
        assert!(
            errors.iter().any(|line| line.contains("绑不上")),
            "服务端没起来：{errors:?}"
        );
        // 没绑上的那次已经建过数据了。调用方要的是「全新目录上的第一次启动」
        // 的话，重来之前得把它清掉，不然重来的那次就成了「第二次启动」。
        if !existed {
            let _ = std::fs::remove_dir_all(&data.0);
        }
    }
    panic!("连着五次都没找到能绑的端口");
}

impl RunningServer {
    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .args([&format!("-{name}"), &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success(), "kill -{name} 失败");
    }

    /// 等它自己退出。超时就是测试失败（Drop 会把它杀掉）。
    fn wait_for_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "发了信号之后 {WAIT:?} 还没退出");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn accepts_connections(&self) -> bool {
        TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).is_ok()
    }

    fn stderr_so_far(&self) -> String {
        self.stderr.try_iter().collect::<Vec<_>>().join("\n")
    }

    /// 发信号，断言它是**自己以 0 退出**的（而不是被信号杀掉的），
    /// 并且说了是哪个信号。
    fn stops_cleanly_on(mut self, name: &str) {
        self.signal(name);
        let status = self.wait_for_exit();
        // 进程退了，管道那头就关了：读到关为止，不然最后一行可能还在管道里。
        let mut stderr = Vec::new();
        let deadline = Instant::now() + WAIT;
        while let Ok(line) = self
            .stderr
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            stderr.push(line);
        }
        let stderr = stderr.join("\n");
        assert_eq!(
            status.code(),
            Some(0),
            "收到 SIG{name} 应以 0 退出，实际 {status:?}；stderr：{stderr}"
        );
        assert!(
            stderr.contains(&format!("SIG{name}")),
            "没说收到了哪个信号：{stderr}"
        );
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .permissions()
        .mode()
        & 0o7777
}

fn wal_is_empty(data: &DataDir) -> bool {
    std::fs::metadata(data.file("gouhuo.db-wal")).map_or(true, |meta| meta.len() == 0)
}

#[test]
fn sigterm_stops_the_server_with_exit_code_zero() {
    let data = DataDir::new("sigterm");
    let server = start(&data, None);
    assert!(server.accepts_connections());
    // 启动时写过存档（管理员链接），日志里有东西 —— 不然下面那条断言是空的。
    assert!(!wal_is_empty(&data), "启动后写前日志应该有内容");

    server.stops_cleanly_on("TERM");

    // 停机时把日志并回了主库：只拷 gouhuo.db 一个文件也是完整的。
    assert!(wal_is_empty(&data), "停机后写前日志应该是空的");
}

#[test]
fn sigterm_reports_a_busy_checkpoint_and_leaves_committed_data_recoverable() {
    let data = DataDir::new("checkpoint-busy");
    let mut server = start(&data, None);
    let path = data.file("gouhuo.db");
    let reader = rusqlite::Connection::open(&path).unwrap();
    reader.execute_batch("BEGIN; SELECT * FROM meta;").unwrap();
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer
        .execute(
            "INSERT INTO meta (key, value) VALUES ('checkpoint-test', 42)",
            [],
        )
        .unwrap();
    drop(writer);

    server.signal("TERM");
    assert_eq!(server.wait_for_exit().code(), Some(1));
    let log = server.stderr.iter().collect::<Vec<_>>().join("\n");
    assert!(log.contains("WAL"), "{log}");
    assert!(!wal_is_empty(&data));
    drop(reader);
    let db = rusqlite::Connection::open(&path).unwrap();
    let value: i64 = db
        .query_row(
            "SELECT value FROM meta WHERE key='checkpoint-test'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(value, 42);
}

#[test]
fn sigint_stops_the_server_with_exit_code_zero() {
    let data = DataDir::new("sigint");
    start(&data, None).stops_cleanly_on("INT");
}

#[test]
fn sighup_stops_the_server_with_exit_code_zero() {
    let data = DataDir::new("sighup");
    start(&data, None).stops_cleanly_on("HUP");
}

/// `nohup gouhuo-server &` 的人明说了不要 SIGHUP。接管信号时不能把它
/// 又「捡回来」。
#[test]
fn a_signal_ignored_by_the_launcher_stays_ignored() {
    let data = DataDir::new("nohup");
    let server = start(&data, Some(r#"trap '' HUP; exec "$0""#));

    server.signal("HUP");
    std::thread::sleep(Duration::from_millis(500));
    let mut server = server;
    assert!(
        server.child.try_wait().unwrap().is_none(),
        "被启动者忽略的 SIGHUP 不该停掉服务端"
    );
    assert!(server.accepts_connections());

    server.stops_cleanly_on("TERM");
}

#[test]
fn a_restart_after_a_signal_keeps_the_certificate_and_invite() {
    let data = DataDir::new("restart");
    let first = start(&data, None);
    let before = protocol::Invite::parse(&first.invite).unwrap();
    assert_eq!(before.port, first.port);
    assert!(before.code.is_some());
    first.stops_cleanly_on("TERM");

    let second = start(&data, None);
    let after = protocol::Invite::parse(&second.invite).unwrap();
    // 端口是每次现找的，会不一样；指纹和邀请码必须一样 ——
    // 变了的话，之前发出去的邀请链接就全废了。
    assert_eq!(after.cert, before.cert, "重启之后证书指纹变了");
    assert_eq!(after.code, before.code, "重启之后邀请码变了");
    second.stops_cleanly_on("TERM");
}

#[test]
fn a_fresh_data_directory_is_private_to_the_running_account() {
    let data = DataDir::new("fresh");
    let server = start(&data, None);

    assert_eq!(mode(&data.0), 0o700, "数据目录");
    for name in [
        "server.key.der",
        "server.cert.der",
        "invite-code.txt",
        "gouhuo.db",
    ] {
        assert_eq!(mode(&data.file(name)), 0o600, "{name}");
    }
    // SQLite 的旁文件在不在取决于时机，在的话也不能松。
    for name in ["gouhuo.db-wal", "gouhuo.db-shm"] {
        let path = data.file(name);
        if path.exists() {
            assert_eq!(mode(&path), 0o600, "{name}");
        }
    }
    server.stops_cleanly_on("TERM");
}

/// 旧版本按默认 umask 建出来的数据目录：私钥和邀请码是 0644。
#[test]
fn files_left_readable_by_an_older_version_are_tightened_on_startup() {
    let data = DataDir::new("upgrade");
    // 先让服务端建一份真数据，再把权限放松成旧版本的样子。
    start(&data, None).stops_cleanly_on("TERM");
    let private = ["server.key.der", "invite-code.txt", "gouhuo.db"];
    for name in private {
        std::fs::set_permissions(data.file(name), std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    std::fs::set_permissions(&data.0, std::fs::Permissions::from_mode(0o755)).unwrap();
    let key_before = std::fs::read(data.file("server.key.der")).unwrap();

    let server = start(&data, None);
    for name in private {
        assert_eq!(mode(&data.file(name)), 0o600, "{name}");
    }
    // 目录是用户的（可能是他特意放在某个共享位置的），不替他改。
    assert_eq!(mode(&data.0), 0o755, "已有的数据目录不该被改权限");
    assert_eq!(
        std::fs::read(data.file("server.key.der")).unwrap(),
        key_before
    );
    let stderr = server.stderr_so_far();
    assert!(
        stderr.contains("server.key.der"),
        "收紧权限应该说一声：{stderr}"
    );
    server.stops_cleanly_on("TERM");
}

#[test]
fn an_unwritable_data_location_names_the_path() {
    let parent = DataDir::new("readonly-parent");
    std::fs::create_dir_all(&parent.0).unwrap();
    // 一个普通文件挡在路上：不管是不是 root 跑测试，都建不出目录。
    std::fs::write(parent.file("blocker"), b"").unwrap();
    let wanted = parent.file("blocker").join("data");

    let output = Command::new(env!("CARGO_BIN_EXE_gouhuo-server"))
        .env("GOUHUO_PORT", free_port().to_string())
        .env("GOUHUO_DATA", &wanted)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&wanted.display().to_string()) && stderr.contains("GOUHUO_DATA"),
        "报错里应该有路径和怎么改：{stderr}"
    );
}

/// 发布流程（release.yml）在解压出来的静态二进制上跑 `packaging/linux/smoke.sh`。
/// 那个脚本只在打标签时才真的执行 —— 在这里拿本机编的二进制跑一遍，
/// 它坏了就能在发版之前知道，而不是在发版当中。
#[test]
fn the_release_smoke_script_passes_against_this_build() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/linux/smoke.sh");
    assert!(script.is_file(), "{} 不见了", script.display());
    for _ in 0..5 {
        let output = match Command::new("bash")
            .arg(&script)
            .arg(env!("CARGO_BIN_EXE_gouhuo-server"))
            .env("GOUHUO_SMOKE_PORT", free_port().to_string())
            .env_remove("GOUHUO_INVITE")
            .env_remove("GOUHUO_WEB_LISTEN")
            .env_remove("GOUHUO_JOIN_URL")
            .stdin(Stdio::null())
            .output()
        {
            Ok(output) => output,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("这台机器没有 bash，跳过发布试跑脚本");
                return;
            }
            Err(e) => panic!("起不了 bash：{e}"),
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.success() {
            return;
        }
        // 端口在放手之后被抢了就换一个，别的失败直接报。
        assert!(
            stderr.contains("绑不上"),
            "smoke.sh 失败（{:?}）：\n{stderr}",
            output.status
        );
    }
    panic!("连着五次都没找到能绑的端口");
}

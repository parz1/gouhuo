// SPDX-License-Identifier: MPL-2.0

//! 篝火服务端。
//!
//! # 开箱即用
//!
//! 痛点之一是「装完还要读文档」。所以这个二进制**不带配置文件也能跑**：
//! 第一次启动自己生成证书和邀请码，然后把一条邀请链接打在屏幕上 ——
//! 把那一行发给朋友，就完事了。
//!
//! 要调的东西全走环境变量，没有配置文件格式要学：
//!
//! | 变量 | 作用 | 默认 |
//! |---|---|---|
//! | `GOUHUO_PORT` | 监听端口 | `20800` |
//! | `GOUHUO_DATA` | 数据目录（证书、邀请码、频道存档） | `./gouhuo-data` |
//! | `GOUHUO_HOST` | 写进邀请链接的地址 | 自动探测的局域网地址 |
//! | `GOUHUO_INVITE` | 邀请码；设成空串表示不要邀请码 | 首次启动随机生成 |
//! | `GOUHUO_MAX_USERS` | 人数上限 | `20` |
//! | `GOUHUO_WEB_LISTEN` | 加入页 HTTP 监听（供 HTTPS 代理使用） | 不启用 |
//! | `GOUHUO_JOIN_URL` | 对外 HTTPS 加入页地址 | 不打印浏览器邀请 |
//! | `GOUHUO_NAME` | 加入页显示的服务器名 | `朋友的篝火` |
//!
//! # 管理员
//!
//! 还没有管理员的时候，启动时会多打一条**管理员链接**。自己用它连进去就成了
//! 管理员（按公钥记进存档），链接随即作废。管理员身份丢了（重装系统又没导出
//! 身份）的话，带上 `--new-admin-link` 启动，会再发一条。
//!
//! # 在 Linux 上当服务跑
//!
//! 收到 SIGTERM / SIGINT / SIGHUP 会把存档收好再以 0 退出（收存档失败时返回 1），所以 systemd 的
//! `stop`、`docker stop`（哪怕它是容器里的 1 号进程）都是立刻、干净地停。
//! 数据目录和里面的文件只有运行账号能读（0700 / 0600）。见 `server::service`。

use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use protocol::control::Role;
use protocol::Invite;
use server::conn::Hub;
use server::service;
use server::state::{Config, Server};
use server::store::Store;
use transport::{server_config, ServerCert};

/// 默认端口。TCP 和 UDP 用同一个号 —— 用户只需要记住一个数，
/// 转发端口时也只转一次。
///
/// # 为什么不在 49152 以上
///
/// 「动态/私有段」听起来正是给自定义服务用的，其实**恰恰相反**：那是各系统
/// 的临时端口段，谁都可以在里面抢。Windows 上更糟，Hyper-V / WSL / Docker
/// 会在那段里成片地做保留 —— 本机实测 UDP 的 49409–49908 一整片都被占了，
/// 绑上去直接 WSAEACCES。而 Mumble 的 64738 正落在这一片里。
///
/// 所以要挑一个在**所有**系统的临时端口段之下的号：
/// - Linux 临时段 32768–60999
/// - Windows / macOS 临时段 49152–65535
///
/// 取交集就是「小于 32768」。再避开 1024 以下（要 root）和常见游戏/服务端口，
/// 落在 20800。
const DEFAULT_PORT: u16 = protocol::DEFAULT_PORT;

/// 存档文件名，放在数据目录下。
const STORE_FILE: &str = "gouhuo.db";

/// 看门狗多久扫一次。比 `IDLE_TIMEOUT` 小一个数量级就够了。
const SWEEP_INTERVAL: Duration = Duration::from_secs(3);

/// 数据目录里不该被别的账号读到的文件：TLS 私钥、邀请码、存档
/// （里面有管理员链接）和 SQLite 给存档配的两个旁文件。
const PRIVATE_FILES: [&str; 5] = [
    "server.key.der",
    "invite-code.txt",
    STORE_FILE,
    "gouhuo.db-wal",
    "gouhuo.db-shm",
];

fn main() {
    // 这两行必须最先跑：信号屏蔽字要在起任何线程之前设好（之后的线程才会继承），
    // umask 要在建任何文件之前设好。非 Unix 平台上都是空操作。
    #[cfg(unix)]
    let stop = service::StopSignals::block();
    service::harden_process();

    let running = match start() {
        Ok(running) => running,
        Err(e) => fail(e),
    };
    #[cfg(unix)]
    if let Err(e) = stop.and_then(|stop| stop_on_signal(stop, Arc::clone(&running.hub))) {
        fail(e);
    }
    server::accept_loop(running.listener, running.tls_config, running.hub);
}

fn fail(e: io::Error) -> ! {
    eprintln!("启动失败：{e}");
    std::process::exit(1);
}

/// 起好了、只差开始接连接的服务端。
struct Running {
    listener: TcpListener,
    tls_config: Arc<rustls::ServerConfig>,
    hub: Arc<Hub>,
}

/// 等停机信号，到了就把存档收好、以 0 退出。
///
/// 不通知在线的人：连接随进程一起断，客户端把「没说再见就断了」当成网络问题
/// 自动重连（见协议里 `Goodbye` 的说明）—— 对「服务器重启」正是想要的行为。
#[cfg(unix)]
fn stop_on_signal(stop: service::StopSignals, hub: Arc<Hub>) -> io::Result<()> {
    use std::io::Write;

    std::thread::Builder::new()
        .name("gouhuo-signal".into())
        .spawn(move || {
            // 这个线程里**不能 panic**：它死了，停机信号就再也没人接了。
            // 所以不用 println!（终端没了的时候它会 panic），写不出去就算了。
            let mut log = io::stderr();
            let code = match stop.wait() {
                Ok(signal) => {
                    let _ = writeln!(log, "收到 {signal}，正在停止");
                    0
                }
                Err(e) => {
                    let _ = writeln!(log, "等不了停机信号（{e}），退出");
                    1
                }
            };
            match hub.checkpoint_store() {
                Ok(_state) => std::process::exit(code),
                Err(e) => {
                    let _ = writeln!(log, "停止前收存档失败：{e}");
                    std::process::exit(1);
                }
            }
        })?;
    Ok(())
}

#[cfg(feature = "web")]
use server::web;

/// 编译时没带加入页（`--no-default-features`）的替身。
///
/// 不设 `GOUHUO_WEB_LISTEN` / `GOUHUO_JOIN_URL` 的话这里一个函数都不会被调到；
/// 设了就明说这个二进制里没有，而不是悄悄不起 —— 那样管理员会对着一个
/// 打不开的域名查半天防火墙。
#[cfg(not(feature = "web"))]
mod web {
    use std::io;
    use std::net::SocketAddr;

    pub struct JoinPage;

    fn missing<T>() -> io::Result<T> {
        Err(io::Error::other(
            "这个服务端编译时没带加入页。去掉 GOUHUO_WEB_LISTEN 和 GOUHUO_JOIN_URL，\
             或者换一个带加入页的版本（编译时不要加 --no-default-features）",
        ))
    }

    impl JoinPage {
        pub fn new(_invite: &protocol::Invite, _name: &str) -> io::Result<Self> {
            missing()
        }
    }

    pub fn spawn(_address: SocketAddr, _page: JoinPage) -> io::Result<()> {
        missing()
    }

    pub fn browser_invite(_base: &str, _code: Option<&str>) -> io::Result<String> {
        missing()
    }
}

fn start() -> io::Result<Running> {
    let port = env_parse("GOUHUO_PORT", DEFAULT_PORT)?;
    let max_users = env_parse("GOUHUO_MAX_USERS", 20usize)?;
    let web_address = std::env::var("GOUHUO_WEB_LISTEN")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<SocketAddr>().map_err(|_| {
                io::Error::other("GOUHUO_WEB_LISTEN 应是 IP:端口，例如 127.0.0.1:20801")
            })
        })
        .transpose()?;
    let join_url = std::env::var("GOUHUO_JOIN_URL")
        .ok()
        .filter(|s| !s.is_empty());
    if let Some(url) = &join_url {
        web::browser_invite(url, None)?;
        if web_address.is_none() {
            return Err(io::Error::other(
                "设置 GOUHUO_JOIN_URL 时还需设置 GOUHUO_WEB_LISTEN",
            ));
        }
    }
    let data_dir =
        PathBuf::from(std::env::var("GOUHUO_DATA").unwrap_or_else(|_| "./gouhuo-data".to_string()));
    fs::create_dir_all(&data_dir).map_err(|e| {
        io::Error::other(format!(
            "建不了数据目录 {}：{e}\n  换一个运行账号能写的位置：GOUHUO_DATA=路径",
            data_dir.display()
        ))
    })?;
    // 新建的文件靠 umask（见 main）；这里管旧版本留下来的、别的账号也能读的那些。
    for name in PRIVATE_FILES {
        let path = data_dir.join(name);
        match service::tighten_private_file(&path) {
            Ok(false) => {}
            Ok(true) => eprintln!(
                "{} 原先别的账号也能读，已改成只有运行账号能读写",
                path.display()
            ),
            Err(e) => eprintln!(
                "⚠ {} 别的账号也能读，而且改不了它的权限（{e}）。手动执行：chmod 600 {}",
                path.display(),
                path.display()
            ),
        }
    }

    let (cert, cert_is_new) = ServerCert::load_or_create(&data_dir)?;
    let (invite_code, code_is_new) = load_or_create_invite_code(&data_dir)?;

    let config = Config {
        max_users,
        require_invite: invite_code.is_some(),
        invite_code: invite_code.clone(),
        admin_keys: Vec::new(),
    };
    // 存档打不开就**不起来**，不带着一个空库悄悄跑：那样管理员会以为频道全没了，
    // 而第一次有人建频道时，旧库就被新数据盖过去，真的找不回来了。
    let store_path = data_dir.join(STORE_FILE);
    let mut store = Store::open(&store_path).map_err(|e| {
        io::Error::other(format!(
            "{e}\n存档在 {}。实在修不好的话，把它挪走再启动 —— \
             服务能起来，但所有频道要重建。",
            store_path.display()
        ))
    })?;
    let mut saved = store.load().map_err(io::Error::other)?;
    let restored_channels = saved.channels.len();

    // 没有管理员、也没有还没用掉的管理员链接：发一条。要了新的（身份丢了）也发。
    // 旧的那条会被覆盖掉，只有最新这条有效。
    let has_admin = saved.roles.iter().any(|(_, role)| *role == Role::Admin);
    let wants_new_link = std::env::args().any(|arg| arg == "--new-admin-link");
    if wants_new_link || (!has_admin && saved.admin_claim.is_none()) {
        let code = random_code()?;
        store.save_admin_claim(&code).map_err(io::Error::other)?;
        saved.admin_claim = Some(code);
    }
    let server = Server::restore(config, saved);
    let admin_claim = server.admin_claim().map(str::to_string);

    // 先绑好两个 socket 再往下走：端口被占的话要在打印邀请链接**之前**失败，
    // 不然用户会拿着一条根本连不上的链接去找人。
    let listener =
        TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).map_err(|e| bind_error("TCP", port, e))?;
    let voice =
        UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).map_err(|e| bind_error("UDP", port, e))?;
    // 默认 8 KB 的接收缓冲在 20 人同时说话时会溢出（M1 量过）。
    voice_core::net::set_recv_buffer(&voice, voice_core::net::DEFAULT_RECV_BUFFER)?;

    let tls_config = Arc::new(server_config(&cert).map_err(io::Error::other)?);
    let hub = Arc::new(Hub::with_store(server, voice, store));

    let host_is_set = std::env::var_os("GOUHUO_HOST").is_some();
    let host = std::env::var("GOUHUO_HOST").unwrap_or_else(|_| local_address());
    let invite = Invite {
        host: host.clone(),
        port,
        cert: cert.fingerprint(),
        code: invite_code,
    };
    // 在 Hub 拿走 server 之前把管理员链接取出来。
    let admin_invite = admin_claim.map(|code| Invite {
        code: Some(code),
        ..invite.clone()
    });
    if let Some(address) = web_address {
        let name = std::env::var("GOUHUO_NAME").unwrap_or_else(|_| "朋友的篝火".into());
        web::spawn(address, web::JoinPage::new(&invite, &name)?)?;
    }
    print_banner(
        &invite,
        admin_invite.as_ref(),
        cert_is_new,
        code_is_new,
        host_is_set,
        &data_dir,
        restored_channels,
    )?;
    if let Some(address) = web_address {
        println!("  加入页 HTTP 监听 {address}（公网访问请使用 HTTPS 反向代理）");
    }
    if let Some(url) = join_url {
        println!("  浏览器加入页：{url}");
        println!("  浏览器邀请（仅分享给朋友，含加入码）：");
        println!(
            "      {}",
            web::browser_invite(&url, invite.code.as_deref())?
        );
        println!();
    }

    server::spawn_watchdog(Arc::clone(&hub), SWEEP_INTERVAL)?;

    {
        let hub = Arc::clone(&hub);
        std::thread::Builder::new()
            .name("gouhuo-voice".into())
            .spawn(move || hub.run_voice())?;
    }

    Ok(Running {
        listener,
        tls_config,
        hub,
    })
}

/// 读邀请码，没有就生成一个。返回 `(码, 是不是新生成的)`。
///
/// `GOUHUO_INVITE` 设成空串表示**不要邀请码**，谁都能进 —— 局域网开黑时有用。
fn load_or_create_invite_code(dir: &Path) -> io::Result<(Option<String>, bool)> {
    if let Ok(from_env) = std::env::var("GOUHUO_INVITE") {
        let trimmed = from_env.trim().to_string();
        return Ok(if trimmed.is_empty() {
            (None, false)
        } else {
            (Some(trimmed), false)
        });
    }

    let path = dir.join("invite-code.txt");
    if let Ok(existing) = fs::read_to_string(&path) {
        let trimmed = existing.trim().to_string();
        if !trimmed.is_empty() {
            return Ok((Some(trimmed), false));
        }
    }

    let code = random_code()?;
    fs::write(&path, format!("{code}\n"))?;
    Ok((Some(code), true))
}

/// 一个随机码，给邀请链接和管理员链接用。
///
/// 10 字节 = 80 位。这些码是公网上能被猜的东西，长度得够 —— 尤其是管理员链接，
/// 猜中了就是整个服务器。
fn random_code() -> io::Result<String> {
    let mut raw = [0u8; 10];
    getrandom::fill(&mut raw).map_err(|e| io::Error::other(format!("拿不到随机数: {e}")))?;
    Ok(protocol::base32::encode(&raw))
}

fn print_banner(
    invite: &Invite,
    admin_invite: Option<&Invite>,
    cert_is_new: bool,
    code_is_new: bool,
    host_is_set: bool,
    data_dir: &Path,
    restored_channels: usize,
) -> io::Result<()> {
    let link = invite.to_url().map_err(io::Error::other)?;

    println!();
    println!("  篝火服务端已启动");
    println!("  监听 {}:{}", Ipv4Addr::UNSPECIFIED, invite.port);
    println!("  数据目录 {}", data_dir.display());
    if restored_channels > 0 {
        println!("  从存档恢复了 {restored_channels} 个频道");
    }
    println!("  证书指纹 {}", invite.cert.to_grouped_hex());
    if cert_is_new {
        println!("           （新生成的。换机器时把数据目录一起搬走，");
        println!("             否则指纹会变，老邀请链接全部失效）");
    }
    println!();
    println!("  把这一行发给朋友，他们粘进篝火就能进来：");
    println!();
    println!("      {link}");
    println!();
    if let Some(admin) = admin_invite {
        let admin_link = admin.to_url().map_err(io::Error::other)?;
        println!("  管理员链接（只给自己用！用它连进去就成了管理员，用过一次就作废）：");
        println!();
        println!("      {admin_link}");
        println!();
    }
    if invite.code.is_none() {
        println!("  ⚠ 没设邀请码：任何知道地址和指纹的人都能进。");
    } else if code_is_new {
        println!("  邀请码是首次启动随机生成的，存在 invite-code.txt 里。");
    }
    // 自己设了地址就别再劝人去设了 —— Docker 部署时日志里看到这句会以为没设对。
    if host_is_set {
    } else if invite.host == "127.0.0.1" {
        println!("  ⚠ 没探测到局域网地址，链接里写的是本机回环地址。");
        println!("    让外面的人连进来，要设 GOUHUO_HOST 成你的公网 IP 或域名。");
    } else {
        println!(
            "  链接里写的是局域网地址 {}。要给外网的朋友用的话，",
            invite.host
        );
        println!("  设 GOUHUO_HOST 成你的公网 IP 或域名，并把端口转发过来。");
    }
    println!();
    Ok(())
}

/// 猜一个能写进邀请链接的本机地址。
///
/// 用「连一个外部地址然后看内核选了哪张网卡」这个办法 —— UDP 的 connect
/// 不发任何包，纯粹是让路由表做一次选择。比枚举网卡靠谱：有虚拟机、
/// VPN、Docker 的机器上网卡能有七八张，挑错了链接就是废的。
fn local_address() -> String {
    let probe = || -> io::Result<IpAddr> {
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        sock.connect(SocketAddr::from(([223, 5, 5, 5], 53)))?;
        Ok(sock.local_addr()?.ip())
    };
    match probe() {
        Ok(ip) if !ip.is_loopback() && !ip.is_unspecified() => ip.to_string(),
        // 没网也要能起来 —— 局域网开黑经常就是没有外网的。
        _ => "127.0.0.1".to_string(),
    }
}

/// 把绑端口的失败翻译成人话。
///
/// 默认情况下这类报错只有一句「以一种访问权限不允许的方式……」，而真正的原因
/// （端口被系统保留了、或者被别的程序占了）一个字都没提。用户装完就卡在这里，
/// 又正好是「装完还要读文档」那条痛点。
fn bind_error(which: &str, port: u16, e: io::Error) -> io::Error {
    let mut lines = vec![format!("{which} 绑不上 {port} 端口：{e}")];
    match e.kind() {
        io::ErrorKind::AddrInUse => {
            lines.push(format!("{port} 端口已经被别的程序占了。"));
        }
        io::ErrorKind::PermissionDenied if cfg!(windows) => {
            lines.push(format!(
                "{port} 端口被系统保留了 —— Hyper-V / WSL / Docker 会成片地占用端口。"
            ));
            lines.push("看看被占了哪些：".into());
            lines.push(format!(
                "    netsh int ipv4 show excludedportrange protocol={}",
                which.to_lowercase()
            ));
        }
        io::ErrorKind::PermissionDenied => {
            lines.push(format!("没权限绑 {port} 端口。1024 以下要 root。"));
        }
        _ => {}
    }
    lines.push("换一个端口：GOUHUO_PORT=别的数字".into());
    io::Error::other(lines.join(
        "
  ",
    ))
}

fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> io::Result<T> {
    match std::env::var(name) {
        Ok(raw) => raw
            .trim()
            .parse()
            .map_err(|_| io::Error::other(format!("{name} 的值 `{raw}` 看不懂"))),
        Err(_) => Ok(default),
    }
}

// SPDX-License-Identifier: MPL-2.0

//! 在一台 Unix 主机上当长期服务跑（systemd、Docker、nohup）要守的几条规矩。
//!
//! 这些都是「Windows 上双击就行、Linux 上会咬人」的地方：
//!
//! - **停机信号**。不处理 SIGTERM 的话，容器里的 1 号进程根本收不到它
//!   （内核对 1 号进程丢弃没人处理的信号），`docker stop` 要干等 10 秒再强杀。
//!   见 [`StopSignals`]。
//! - **数据文件的权限**。数据目录里有 TLS 私钥、邀请码和管理员链接；按默认
//!   umask 建出来是 0644，同一台机器上的任何账号都读得到。见
//!   [`harden_process`] 和 [`tighten_private_file`]。
//! - **文件描述符上限**。一条连接占好几个描述符（socket 的几个副本加两个
//!   就绪事件队列），默认的软上限 1024 在人数上限调大之后不够用。见
//!   [`harden_process`] 和 [`accept_backoff`]。
//!
//! 非 Unix 平台上这里的函数全是空操作：Windows 的行为一行都不变。

use std::io;
use std::path::Path;
use std::time::Duration;

/// 进程启动时调一次，**在建任何文件之前**。
///
/// Unix 上做两件事，都只影响本进程：
///
/// 1. umask 设成 077 —— 之后建的数据目录是 0700、文件是 0600，包括
///    SQLite 自己建的 `-wal` / `-shm`。
/// 2. 把文件描述符软上限提到硬上限（封顶 [`FD_LIMIT_TARGET`]）。提不上去
///    不算错，照旧用原来的上限。
pub fn harden_process() {
    #[cfg(unix)]
    {
        // SAFETY: umask 只改本进程的文件创建掩码，不会失败。
        unsafe { libc::umask(0o077) };
        raise_fd_limit();
    }
}

/// 想要的文件描述符软上限。
#[cfg(unix)]
pub const FD_LIMIT_TARGET: u64 = 65_536;

/// macOS 的硬上限常写成无穷大，实际能设到的最多是 `OPEN_MAX`。
#[cfg(unix)]
const FD_LIMIT_FALLBACK: u64 = 10_240;

/// 把文件描述符软上限尽量提高，返回提完之后的软上限。
///
/// 只升不降；硬上限不碰（那需要特权，也不该由一个语音服务端决定）。
#[cfg(unix)]
pub fn raise_fd_limit() -> Option<u64> {
    // SAFETY: rlimit 是纯数据结构，两个调用只读写这一个局部变量。
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return None;
        }
        let before = limit.rlim_cur as u64;
        for wanted in [FD_LIMIT_TARGET, FD_LIMIT_FALLBACK] {
            let wanted = wanted.min(limit.rlim_max as u64);
            if wanted <= before {
                break;
            }
            limit.rlim_cur = wanted as libc::rlim_t;
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == 0 {
                return Some(wanted);
            }
        }
        Some(before)
    }
}

/// 把一个已有的私密文件收紧成只有属主能读写。返回是不是真的改了。
///
/// 新文件靠 [`harden_process`] 的 umask；这个函数管的是**旧版本留下来的**
/// 那些 0644 的私钥和存档。文件不存在、不是普通文件（符号链接指到别处的
/// 不替人改）、或者本来就够紧，都返回 `Ok(false)`。
pub fn tighten_private_file(path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        let mode = meta.permissions().mode();
        if !meta.is_file() || mode & 0o077 == 0 {
            return Ok(false);
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o700))?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(false)
    }
}

/// `accept` 出了这个错之后该歇多久再试；`None` = 不用歇。
///
/// 描述符或内存用完时，`accept` 会**立刻**再失败一次 —— 不歇的话接连接的
/// 线程就是一个占满一个核、每秒刷几万行日志的死循环，而此刻唯一能让它恢复的
/// 事情（别的连接断开、释放描述符）反而被它抢着 CPU。
pub fn accept_backoff(error: &io::Error) -> Option<Duration> {
    #[cfg(unix)]
    {
        const EXHAUSTED: [i32; 4] = [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM];
        error
            .raw_os_error()
            .is_some_and(|code| EXHAUSTED.contains(&code))
            .then_some(Duration::from_millis(100))
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        None
    }
}

/// 停机信号：SIGTERM（systemd、`docker stop`、`kill`）、SIGINT（Ctrl+C）、
/// SIGHUP（终端关了）。
///
/// # 用法
///
/// **在起任何线程之前** [`StopSignals::block`]，然后在一个专门的线程里
/// [`StopSignals::wait`]，返回了就收尾退出。
///
/// # 为什么是「屏蔽 + sigwait」而不是信号处理函数
///
/// 信号处理函数里几乎什么都不能做（不能上锁、不能分配内存），而停机要做的
/// 恰恰是上锁把存档收好。屏蔽之后用 `sigwait` 在普通线程里同步地等，
/// 等到了想做什么都行。屏蔽字会被之后起的所有线程继承，所以必须最先调。
///
/// 另外还装了一个空的处理函数：容器里的 1 号进程，内核会丢掉处置方式是
/// 「默认」的信号。装一个处理函数，这条就不沾边了。
///
/// 启动时处置方式已经是「忽略」的信号（`nohup` 之于 SIGHUP、shell 后台任务
/// 之于 SIGINT）不接管 —— 那是启动它的人明说了不要的。
#[cfg(unix)]
pub struct StopSignals {
    set: libc::sigset_t,
    /// 一个都没接管（全被启动者忽略了）：`sigwait` 不能等空集。
    empty: bool,
}

#[cfg(unix)]
const STOP_SIGNALS: [(libc::c_int, &str); 3] = [
    (libc::SIGTERM, "SIGTERM"),
    (libc::SIGINT, "SIGINT"),
    (libc::SIGHUP, "SIGHUP"),
];

#[cfg(unix)]
extern "C" fn stop_signal_placeholder(_signal: libc::c_int) {}

#[cfg(unix)]
impl StopSignals {
    /// 接管停机信号。**必须在起任何线程之前调**，见类型文档。
    pub fn block() -> io::Result<Self> {
        // SAFETY: sigset_t / sigaction 都是纯数据结构，先清零再由 libc 初始化；
        // 处理函数是空的，自然是异步信号安全的。
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            let mut empty = true;
            for (signal, _) in STOP_SIGNALS {
                let mut current: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(signal, std::ptr::null(), &mut current) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if current.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                libc::sigaddset(&mut set, signal);
                empty = false;
            }
            // 先屏蔽、再换处理函数：反过来的话，两步之间到的信号会被空函数吞掉。
            let rc = libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            if rc != 0 {
                return Err(io::Error::from_raw_os_error(rc));
            }
            for (signal, _) in STOP_SIGNALS {
                if libc::sigismember(&set, signal) != 1 {
                    continue;
                }
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction =
                    stop_signal_placeholder as extern "C" fn(libc::c_int) as libc::sighandler_t;
                libc::sigemptyset(&mut action.sa_mask);
                action.sa_flags = libc::SA_RESTART;
                if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(Self { set, empty })
        }
    }

    /// 阻塞到收到一个停机信号，返回它的名字。
    pub fn wait(&self) -> io::Result<&'static str> {
        if self.empty {
            loop {
                std::thread::park();
            }
        }
        loop {
            let mut signal: libc::c_int = 0;
            // SAFETY: set 是 block() 里初始化好的，signal 是有效的输出位置。
            let rc = unsafe { libc::sigwait(&self.set, &mut signal) };
            if rc == libc::EINTR {
                continue;
            }
            if rc != 0 {
                return Err(io::Error::from_raw_os_error(rc));
            }
            return Ok(STOP_SIGNALS
                .iter()
                .find(|(known, _)| *known == signal)
                .map_or("停机信号", |(_, name)| name));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gouhuo-service-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    }

    fn file_with_mode(path: &Path, mode: u32) {
        std::fs::write(path, b"secret").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_world_readable_private_file_is_tightened_to_its_owner() {
        let dir = temp_dir("tighten");
        let key = dir.join("server.key.der");
        file_with_mode(&key, 0o644);

        assert!(tighten_private_file(&key).unwrap());
        assert_eq!(mode(&key), 0o600);
        // 第二次没东西可改。
        assert!(!tighten_private_file(&key).unwrap());
        assert_eq!(std::fs::read(&key).unwrap(), b"secret");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tightening_never_adds_permissions() {
        let dir = temp_dir("never-adds");
        let read_only = dir.join("invite-code.txt");
        file_with_mode(&read_only, 0o444);

        assert!(tighten_private_file(&read_only).unwrap());
        assert_eq!(mode(&read_only), 0o400);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_files_directories_and_symlinks_are_left_alone() {
        let dir = temp_dir("left-alone");
        assert!(!tighten_private_file(&dir.join("nope")).unwrap());

        let sub = dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!tighten_private_file(&sub).unwrap());
        assert_eq!(mode(&sub), 0o755);

        // 指到别处的符号链接：不替人改那个文件。
        let target = dir.join("elsewhere");
        file_with_mode(&target, 0o644);
        let link = dir.join("gouhuo.db");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(!tighten_private_file(&link).unwrap());
        assert_eq!(mode(&target), 0o644);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_resource_exhaustion_pauses_the_accept_loop() {
        for code in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
            assert!(accept_backoff(&io::Error::from_raw_os_error(code)).is_some());
        }
        // 对端在握手前跑掉是家常便饭，不该让所有人等。
        for code in [libc::ECONNABORTED, libc::EINTR, libc::ECONNRESET] {
            assert!(accept_backoff(&io::Error::from_raw_os_error(code)).is_none());
        }
        assert!(accept_backoff(&io::Error::other("不是系统错误")).is_none());
    }

    #[test]
    fn the_descriptor_limit_is_only_ever_raised() {
        let current = || {
            // SAFETY: 只读写这一个局部变量。
            unsafe {
                let mut limit: libc::rlimit = std::mem::zeroed();
                assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
                (limit.rlim_cur as u64, limit.rlim_max as u64)
            }
        };
        let (before, hard_before) = current();
        let reported = raise_fd_limit().unwrap();
        let (after, hard_after) = current();

        assert_eq!(reported, after);
        assert!(after >= before);
        assert!(after <= hard_after);
        assert_eq!(hard_after, hard_before);
        // 硬上限允许的话，至少到了保底那一档。
        assert!(after >= FD_LIMIT_FALLBACK.min(hard_after));
    }
}

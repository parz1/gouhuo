# 无界面测试机器人

`gouhuo-bot` 是 issue #20 的实现，用真实 TLS 认证、加密 UDP 和客户端运行层测试多人语音。每个机器人使用独立的临时身份，不打开麦克风或扬声器，也不保存身份。机器人和压测脚本在 Windows、Linux 和 macOS 上运行；各平台实际验证到什么程度见文末。

issue 里的命令行可以原样使用，邀请码从环境变量读取：

```bash
export GOUHUO_BOT_INVITE='gouhuo://j/…'      # PowerShell：$env:GOUHUO_BOT_INVITE = 'gouhuo://j/…'
gouhuo-bot --room match-1 --count 8 --play voice.wav
```

邀请码按以下顺序取第一个：命令行第一个参数、`--invite-file 文件`、环境变量 `GOUHUO_BOT_INVITE`、环境变量 `GOUHUO_BOT_INVITE_FILE` 指向的文件。邀请码等同于进入服务器的凭据，放在文件或环境变量里可以避免它出现在命令历史和进程列表中。从源码运行：

```bash
cargo run --release -p test-bot -- --invite-file invite.txt --room match-1 --count 8 --seconds 60 --log bots.jsonl
```

默认循环发送合成扫频音。`--play voice.wav` 可改为循环录音：16 位 PCM WAV，8–96 kHz，最多 10 MiB、300 秒，多声道会混为单声道并重采样至 48 kHz。所有机器人共享解码后的录音。

## 房间

`--room` 接受频道名称或 ID；省略时留在服务端默认频道。名称对应的频道不存在时，由第一个机器人创建，其余机器人等它出现后加入，退出时再由创建者删除（创建者会等其他机器人离开，最长约“启动间隔 × 数量 + 2 秒”）。

- 创建频道需要“成员”角色，即带加入码的邀请。访客邀请只能进已有频道，此时会报错退出。
- `--no-create-room`：频道不存在就报错，不创建。`--keep-room`：退出时保留本次创建的频道。
- 进程被强制结束时来不及删除，频道会留在服务器上（服务端会存档频道）；下次用同一名称运行会直接加入它，但不会删除它，因为只有创建者本人或频道管理员能删。
- 同名频道有多个时必须用 ID。两个 `gouhuo-bot` 进程同时创建同一个名称会产生两个同名频道，请先建好频道或只用一个进程。
- `--rooms K` 把机器人轮流分到 `名称-1` … `名称-K`（第 i 个机器人进第 `i mod K` 个），K 为 1–127（服务端最多 128 个频道，含根频道）。因为是轮流分配，`--speakers K×S` 恰好让每个房间有 S 个发言者。

`--count` 为 1–256（`--light` 时 1–2048），默认运行 60 秒，结束后断开连接。默认每隔 100 ms 启动一个机器人，避免同时登录触发服务端 32 条待认证连接的保护。`--ramp-ms 0` 可专门测试突发登录，最大间隔 1000 ms。`--speakers 2` 只让前两个机器人发声，其余仅收听；省略则所有机器人同时发声。64 人全发声需要在机器人端持续解码 4032 条音频流，同机负载会干扰服务端测量——测服务端请用下面的 `--light`。

## 回声机器人

回声测试只启动一个机器人：

```bash
cargo run --release -p test-bot -- --invite-file invite.txt --room match-1 --echo --gain 0.5 --seconds 60
```

它将收到的混音延迟约 200 ms 后发回。真人加入同一频道即可听到回声。不要在同一频道启动多个回声机器人，以免互相反馈。`--silent` 仅接收，不能与 `--play` 或 `--echo` 一起使用。

## 模拟丢包、抖动、单向中断和重连

`--loss 5 --delay-ms 30 --jitter-ms 10 --seed 42` 分别表示每个方向 5% 丢包、30 ms 单向延迟、标准差 10 ms 的高斯抖动。延迟截在 0–5000 ms，各方向最多排队 512 包。丢包与抖动复用 latency-probe 的 netem（配置与随机数发生器）；同一输入包序列与种子可重放随机决策，真实网络调度和包到达时间仍会变化。只有 UDP 受影响，TCP 控制连接始终不受干扰。

在一个终端启动正常发送者，在另一个终端启动以下接收者：

```bash
cargo run --release -p test-bot -- --invite-file invite.txt --silent --seconds 30 --outage-at 2 --outage-seconds 18 --outage-direction up --log outage.jsonl
```

从语音启动后第 2 秒到第 20 秒，接收者的上行 UDP 全部丢弃，下行和 TCP 继续通行。这覆盖“还听得到队友，但服务器收不到我的保活”的恢复路径。运行层应报告失联、执行有限的 TCP 重连，并在中断结束后恢复；纯 UDP 故障期间不应反复重开音频。中断方向可选 `up`、`down`、`both`。

## 压测服务端：`--light`

完整机器人跑的是生产客户端运行层：采集、编码、每个说话人一条抖动缓冲和一个解码器，外加若干线程。它适合测通话本身，但在同一台机器上会把本该留给服务端的 CPU 用掉。`--light` 机器人只保留服务端看得见的部分：

- 登录、身份、频道、心跳与完整机器人完全相同（`client-core`）；
- 发出的加密 UDP 数据报与真实客户端相同（直接用 `protocol` 封包）：每 10 ms 一个 Opus 包（录音只编码一次，所有机器人共用），每 2 秒一个保活包，结束时发终止包；
- 收到的包只做验签解密和计数，不解码、不进抖动缓冲。

所有套接字由少量工作线程每 2 ms 轮询一次，每个机器人的开销是两个套接字和 `client-core` 的三个控制线程。完整机器人能正常解码 `--light` 机器人发出的声音，测试里有这一条。

```bash
gouhuo-bot --invite-file invite.txt --light --room load --rooms 50 --count 400 --speakers 50 --seconds 30 --log load.jsonl
```

- `--seconds` 从“最后一个机器人进入房间再过 `--warmup-seconds`（默认 3 秒）”开始计时。几百人登录会让服务端忙一阵并积压语音包，不留这段间隔的话，积压会被算进稳态延迟。
- 登录是串行的，默认间隔 20 ms。
- `--workers N` 指定轮询线程数，默认每 128 个机器人一个，最多占逻辑核心数的一半。
- `--loss` / `--delay-ms` / `--jitter-ms` / 中断同样可用：上行经过同一套 netem 调度；下行只做丢包和中断判定，不做延迟——包只被计数，延迟它不改变服务端的工作量。
- 不支持 `--echo`；不走 TCP 语音回退，UDP 不通时只会看到收包为零。
- 每个机器人占 2 个文件描述符和 3 个线程。机器人会自己把打开文件数上限提高到“2 × 数量 + 64”，提不上去就报错。服务端每个在线用户占 5 个文件描述符（3 个套接字、2 个 kqueue，macOS 上用 `lsof` 数的）和 2 个线程；shell 默认的 256 个文件描述符（macOS）按此计算只够约 50 人，手工启动服务端做压测前先 `ulimit -n 16384`（Python 压测脚本会替它启动的进程提高）。
- 目前真正的上限在服务端：在线约 1150–1260 人之后新用户登录不进来，机器人报 `bot N: 对面不是篝火服务器`。原因见 [2026-12-04 的记录](bot-stress-2026-12-04.md)：`Welcome` 里带全部在线用户，超过 64 KiB 后服务端写不出这一帧。`--count` 的 2048 只是参数上限，不代表能连上这么多。macOS 每个进程最多 4096 个线程（`kern.num_taskthreads`），按每个机器人 3 个线程算单进程约 1360 个，这个限制在服务端上限之后，没有实际碰到过。

## 读诊断

输出为 JSONL；`--log` 只创建新文件，防止覆盖已有结果。完整机器人包含 `connected`、每秒 `sample`、`recovery`、`tcp_reconnecting`、`tcp_reconnected`、`finished` 等事件。

- `udp_ok` / `udp_failed`、`stage`：当前语音链路状态。
- `sent` / `received`、`rtt_ms`、`underruns`：当前语音实例统计。
- `generation`：语音实例代数，重连后增加；`audio_opens`、`audible_frames` 是整次机器人运行的累计值。
- `up` / `down`：代理接受、丢弃、送达、队列溢出和发送失败计数；代理随重连重建，计数从零开始，尚未到期的排队包不计为送达。
- `accepted_bytes` / `delivered_bytes`：UDP 数据报字节，包括语音头和加密标签，不含 IP / UDP 头或 TCP。上行送达与下行接受计数可估算服务端链路流量，不能据此推断内核丢包数。
- `server_udp_received`：服务端反馈的上行统计。

`--light` 的日志按整体汇总，几百个机器人也不会变大：每个机器人一行 `connected`，每秒一行 `load_sample`（累计收发包数和上一秒的速率，`phase` 为 `ramp` / `warmup` / `measure`），窗口开始时一行 `load_ready`，结束时每个机器人一行 `load_bot` 和一行 `load_summary`。`load_summary` 的主要字段：

- `forwarded_streams`：服务端同时转发的语音流数，即每个发言者乘以同房间其他人数之和。
- `expected_deliveries` / `voice_received` / `delivery_loss_pct`：窗口内发出的语音包乘以各自房间的听众数，对比实际收到的语音包数。窗口两端各有不到一个轮询周期的在途包，所以收到的可能略多于应收的，丢包率在 0 处截断。
- `uplink_sent` / `uplink_accepted_by_server` / `uplink_loss_pct`：机器人交给套接字的数据报数，对比服务端在心跳应答里报告的“从你这里验签通过的包数”。差值就是没被服务端处理的上行包，本机回环上只可能是服务端 UDP 接收队列溢出——这是服务端转发线程跟不上的直接证据。结束时会等一次心跳（最多约 6.5 秒）拿到最终数字；发生过重连的机器人不参与比较。
- `sequence_gaps`：每个接收者按说话人统计的序号空洞之和，包含模拟的上行丢包，不含末尾整段没到的包。它和 `uplink_*`、`simulated_*_dropped`、`late_frames`、`send_errors`、`rejected` 一样覆盖整次运行（含登录和预热阶段）；只有 `voice_sent`、`expected_deliveries`、`voice_received`、带宽和延迟分位数限定在测量窗口内。
- `latency_p50_ms` / `p95` / `p99` / `latency_max_ms`：从发送者把包交给套接字到接收者轮询到它的时间，含服务端排队、转发和最多 2 ms 的轮询等待（`latency_resolution_ms`）；模拟的上行延迟也算在内。只统计窗口内的包。
- `rtt_ms`：保活包往返时间，同样含轮询等待。
- `late_frames`、`worker_overruns`、`send_errors`：发包端自己跟不上的迹象（跳过的帧、迟到超过 10 ms 的轮询、发送失败）。不为零时，测到的是机器人而不是服务端。
- `udp_ingress_mbps` / `udp_egress_mbps`：窗口内服务端入站、出站的 UDP 数据报字节，口径同上。

诊断不输出邀请码、密钥、聊天消息或音频内容。仍应妥善保管邀请码文件。正常到期会清理连接；强制结束进程依赖操作系统回收资源。

```bash
cargo test -p test-bot
cargo run -p test-bot -- --help
```

测试包含真实服务端多人加密语音、按名称建房与清理、回声、单向中断后的恢复、轻量机器人的逐包对账、退出清理及参数校验。机器人替代了声卡，因此不能证明虚拟声卡的设备兼容性；该问题还需要异常设备上的诊断与真人回归。

## 本地压测

三个平台通用的入口是 Python 脚本（3.9 以上，只用标准库）：

```bash
cargo build --release -p server -p test-bot
python3 scripts/bot-stress.py --counts 8,32,64 --seconds 30                 # 完整机器人，三种网络场景
python3 scripts/bot-stress.py --counts 8,32,64 --speakers 2 --seconds 30
python3 scripts/bot-stress.py --light --counts 32,64,128,160,200 --room-size 8            # 8 人一间，全员发言
python3 scripts/bot-stress.py --light --counts 200,400,800 --room-size 8 --speakers-per-room 1
python3 scripts/bot-stress.py --light --counts 64,256,512 --room-size 0 --speakers 2      # 一个大房间
```

Windows 上原有的 PowerShell 7 脚本仍可使用，只支持完整机器人：

```powershell
./scripts/bot-stress.ps1 -Counts 8,32,64 -Seconds 30
./scripts/bot-stress.ps1 -Counts 8,32,64 -Speakers 2 -Seconds 30
python scripts/summarize-bot-stress.py target/bot-stress/实际运行目录
```

两个脚本为每轮启动独立服务端，人数上限设为机器人数加 8，保留数据目录、机器人日志、进程资源样本（PowerShell 每 500 ms，Python 默认每 1000 ms）和退出码，目录结构相同，都用 `summarize-bot-stress.py` 汇总（Python 脚本结束时自动汇总）。服务端端口经过 TCP / UDP 探测，邀请码不放进命令行。仅结束脚本自己启动的进程。Python 脚本还会在 Unix 上为服务端和机器人提高打开文件数上限，并记录运行前的系统负载。

默认测试干净网络、每方向 5% 丢包 + 30 ms 延迟 + 10 ms 抖动，以及第 5–17 秒上行中断三种场景（`--light` 默认只测干净网络）；中断按每个机器人语音启动时间计算，并非全局同时开始。CPU 按单核百分比记录（400% = 约四个核心）。完整机器人的汇总取全局第 10–25 秒，内存取已采样峰值，带宽取各机器人第 5–25 秒、同一语音代数的计数增量；跨重连未采到的尾部计数可能漏计，欠载 / 溢出总数因此是观测下界。`--light` 的汇总取机器人自己报告的测量窗口，只用完全落在窗口内的资源样本。

服务端的语音转发是单线程的（`gouhuo-voice`），所以“单核能扛多少路”看的是这个线程。Python 脚本在 Linux 上按线程名读它的 CPU（`server_voice_thread_cpu_core_pct`）；macOS 的 `ps` 不给线程名，记录的是服务端进程里最忙的那个线程（`server_top_thread_cpu_core_pct`），负载下就是转发线程；Windows 只有整个进程的数字。Windows 记录私有字节和工作集，Unix 只有常驻内存（记在 `working_set` 一栏）。

合成声卡使用绝对截止时间的睡眠计时，错过期限会跳过节拍，不通过自旋抢占服务器 CPU。调度误差仍会产生欠载；这些短时本机数据应与多机、长时间验证一起使用。

已有的测量记录：[2026-10-04 Windows，完整机器人](bot-stress-2026-10-04.md)、[2026-12-04 macOS，轻量机器人压测服务端](bot-stress-2026-12-04.md)。

### 接收统计的语音与保活口径

JSONL 的 `received` 是验签/解密成功的下行包总数，包含 UDP 保活和语音终止包，不能单独作为收到语音的证明。`speaking_sessions` 列出生产接收链路当前判定活跃的说话人会话编号；仅保活不创建说话人，收到静音 PCM 的真实 Opus 包仍可标记活跃。该字段不保存音频或稳定身份，也不证明听感；实际声能仍参考 `audible_frames`。真实服务端测试覆盖仅保活和静音 PCM 两种情况。`--light` 的 `voice_received` 只数语音包，保活和终止包分开计。

### 各平台验证状态

- macOS（arm64）：机器人、测试和 Python 压测脚本在 2026-12-04 实际运行过，数据见上面的记录。
- Windows：原有功能此前在 Windows 上验证过。本次新增的建房、`--rooms`、`--light` 和 Python 脚本的 Windows 分支（`GetProcessTimes` / `GetProcessMemoryInfo`）没有在 Windows 上编译或运行过。
- Linux：代码路径与 macOS 相同（提高文件数上限用的是同一个 `setrlimit`），Python 脚本读 `/proc` 的分支没有运行过。

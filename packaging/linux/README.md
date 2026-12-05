# Linux 服务端

发布包 `gouhuo-server-<版本>-linux-x64-musl.tar.gz` 面向 Linux x86_64。
服务端静态链接 musl，不需要安装 Rust、glibc 或额外动态库 —— 一个文件，没有配置文件。

包里有服务端 `gouhuo-server`、systemd 单元 `gouhuo-server.service`、备份脚本
`backup.sh`、`LICENSE` 和这份说明。

想用 Docker 的话看[仓库 README 的 Docker 一节](https://github.com/parz1/gouhuo#用-docker-部署)，
两种方式的数据格式一样。

## 下载、校验

把 `V` 换成 [Releases 页](https://github.com/parz1/gouhuo/releases)上实际的版本号
（以页面上的下载列表为准，早期版本没有这个包）：

```bash
V=0.3.6
curl -fLO https://github.com/parz1/gouhuo/releases/download/v$V/gouhuo-server-$V-linux-x64-musl.tar.gz
curl -fLO https://github.com/parz1/gouhuo/releases/download/v$V/gouhuo-server-$V-linux-x64-musl.tar.gz.sha256
sha256sum -c gouhuo-server-$V-linux-x64-musl.tar.gz.sha256
tar -xzf gouhuo-server-$V-linux-x64-musl.tar.gz
```

## 先试一下

```bash
GOUHUO_HOST=你的公网IP或域名 ./gouhuo-server
```

不需要 root。它会在当前目录建 `gouhuo-data/`，打出一条邀请链接和一条管理员链接，
Ctrl+C 停掉。**这样跑，SSH 一断它就停了** —— 长期运行用下面的 systemd。

## 放行端口

**20800 的 TCP 和 UDP 都要放行。** 漏了 UDP：0.3.4 起会退回 TLS 传语音，能用但延迟更高；
更早的客户端是能进频道、听不到声音。

```bash
sudo ufw allow 20800/tcp && sudo ufw allow 20800/udp                     # Ubuntu / Debian
sudo firewall-cmd --permanent --add-port=20800/tcp --add-port=20800/udp \
  && sudo firewall-cmd --reload                                          # RHEL 系
```

云主机还要在控制台的「安全组」里放行同样两条，系统里的防火墙管不到那一层。

## 用 systemd 长期运行

```bash
sudo install -m 755 gouhuo-server /usr/local/bin/gouhuo-server
sudo install -m 644 gouhuo-server.service /etc/systemd/system/gouhuo-server.service
sudo install -m 755 backup.sh /usr/local/sbin/gouhuo-backup
sudo useradd --system --user-group --home-dir /var/lib/gouhuo --shell /usr/sbin/nologin gouhuo
echo "GOUHUO_HOST=你的公网IP或域名" | sudo tee /etc/gouhuo-server.env
sudo systemctl daemon-reload
sudo systemctl enable --now gouhuo-server
sudo journalctl -u gouhuo-server -n 40 --no-pager      # 邀请链接和管理员链接在这里
```

- 以专用账号 `gouhuo` 运行，数据在 `/var/lib/gouhuo`（systemd 创建，只有 `gouhuo` 能读）
- 开机自启；崩了自动拉起；`systemctl stop` / `restart` 是干净地停：服务端收到 SIGTERM
  会把存档收好再退出，在线的人断一下、客户端自动重连
- 设置写在 `/etc/gouhuo-server.env`，一行一个，改完 `sudo systemctl restart gouhuo-server`。
  能写的东西见[环境变量表](https://github.com/parz1/gouhuo#起一个服务器)，比如
  `GOUHUO_PORT=20900`、`GOUHUO_MAX_USERS=50`。**别在里面写 `GOUHUO_DATA`**
  （数据位置由单元文件定，原因写在单元文件里）
- **有域名就用域名**当 `GOUHUO_HOST`：地址是写死在邀请链接里的，写 IP 的话换机器所有旧链接作废
- 管理员链接每次启动都会打在日志里，直到被用掉为止。管理员身份丢了要重发一条：

  ```bash
  sudo systemctl stop gouhuo-server
  sudo -u gouhuo env GOUHUO_DATA=/var/lib/gouhuo /usr/local/bin/gouhuo-server --new-admin-link
  # 看到「篝火服务端已启动」就 Ctrl+C，然后：
  sudo systemctl start gouhuo-server && sudo journalctl -u gouhuo-server -n 40 --no-pager
  ```

没有 systemd 的系统：用你的服务管理器照着单元文件做同样的事 —— 专用账号、
`GOUHUO_DATA` 指到一个只有它能读的目录、用 SIGTERM 停。

## 数据目录

`GOUHUO_DATA`（默认 `./gouhuo-data`，上面的 systemd 单元里是 `/var/lib/gouhuo`）里有：

| 文件 | 是什么 |
|---|---|
| `server.key.der`、`server.cert.der` | TLS 私钥和证书。**指纹写在邀请链接里，丢了所有旧链接作废** |
| `invite-code.txt` | 邀请码 |
| `gouhuo.db`（运行时还有 `-wal`、`-shm`） | 频道、角色、封禁、还没用掉的管理员链接 |

服务端新建的目录是 `0700`、文件是 `0600`。旧版本留下来的 `0644` 的私钥、邀请码和存档，
启动时会被收紧成 `0600` 并在日志里说一声；已有的目录本身不动。

**备份**：停掉再打包整个目录。

```bash
sudo install -d -m 700 /var/backups/gouhuo
sudo systemctl stop gouhuo-server &&
  sudo /usr/local/sbin/gouhuo-backup /var/lib/gouhuo /var/backups/gouhuo
sudo systemctl start gouhuo-server
```

停机时如果数据库仍被占用，服务端会以 1 退出并在日志里提示保留 WAL。
备份成功后脚本会打印归档路径。每次都会新建一个权限为 `0700` 的子目录，
其中的 `backup.tar.gz` 权限为 `0600`。归档含有 TLS 私钥和邀请码。

## 升级、回退

下载新版本、校验、解压，然后：

```bash
sudo install -m 755 gouhuo-server /usr/local/bin/gouhuo-server
sudo systemctl restart gouhuo-server
```

数据目录不用动。**升级前先备份**：新版本可能升级存档的表结构，而旧版本拒绝打开比自己新的存档
（会明说，不会写坏）。所以回退 = 换回旧二进制 + 必要时还原升级前的备份。

## 从源码构建（Ubuntu / Debian）

```bash
sudo apt-get install musl-tools
rustup target add x86_64-unknown-linux-musl
bash packaging/linux/build.sh
# 不包含网页加入功能：
bash packaging/linux/build.sh --no-default-features
# 起一次、停一次，确认编出来的东西能用：
bash packaging/linux/smoke.sh target/x86_64-unknown-linux-musl/dist/gouhuo-server
```

脚本检查 ELF 不含动态加载器和共享库依赖，生成压缩包及 SHA-256 文件。
关闭网页功能的包名带 `-no-web`，与默认构建分开保存。

## 细节

- Linux 会按系统 `net.core.rmem_max` 限制接收缓冲；设置成功不代表一定分配到请求的 1 MiB。
  人多的服务器可以调大：`sudo sysctl -w net.core.rmem_max=2097152`（写进 `/etc/sysctl.d/` 才能重启后保留）
- 启动时会把文件描述符软上限提到硬上限（封顶 65536）。一条连接占好几个描述符，
  把 `GOUHUO_MAX_USERS` 调到上百时，默认的 1024 不够
- 只监听 IPv4（`0.0.0.0`）
- HTTPS 加入页、全部环境变量和源码见[篝火仓库](https://github.com/parz1/gouhuo)

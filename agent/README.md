# monitor-agent

[monitor](https://github.com/wwx0wwx/one-monitor) 的 Linux agent。采集本机指标，经 WebSocket 上报 hub。

静态链接单文件，无运行时依赖，常驻内存数 MB。

## 特性

- 直接读 `/proc` 与 `statvfs`，不依赖 sysinfo
- 内存对齐 `free(1)` 的 used 列，磁盘对齐 `df(1)` 的 Used 列
- 无状态：不写文件，不保存跨重启的数据，流量累加由 hub 负责
- token 走 `Authorization` 头，不进反向代理的 access log
- 非回环地址拒绝明文 `ws://`
- 读 `/proc` 不因个别非 UTF-8 字节整份放弃；网络文件系统（nfs、cifs、ceph、lustre、gpfs 等）不计入磁盘；
  磁盘数字在单独的线程里探测，停止应答的挂载不会拖住上报（`cas` 起）

## 安装

在 hub 的面板添加节点，复制生成的命令在目标主机执行：

```bash
curl -fsSL https://your-hub/install.sh | sh -s -- --server https://your-hub --token <token>
```

安装脚本识别 systemd 与 OpenRC（Alpine/LXC 使用 `start-stop-daemon` 并在启动前归属 `/var/log/monitor-agent.log`），精简系统未安装 `curl` 时自动回退 `wget`。二进制装到 `/opt/monitor/monitor-agent`，token 写入
`/opt/monitor/agent.env`（0600）——和 hub 同一个目录，那台机器上只有这一处要看。当前 agent 仅支持 Linux（x86_64 / aarch64，直读 `/proc` 与 `statvfs`）。

## 运行

```bash
monitor-agent --server https://your-hub --token <token>
```

| 参数 | 默认 | 说明 |
|---|---|---|
| `--server` | 必填 | hub 地址，也可用 `MONITOR_SERVER` |
| `--token` | 必填 | 节点 token，也可用 `MONITOR_TOKEN` |
| `--interval` | 1 | 上报间隔（秒），1–3600 |
| `--insecure` | 关 | 允许连远程 hub 时走明文 `ws://`，token 在链路上裸奔；只给没有 TLS、直接以 ip:port 访问的 hub 用 |

每个参数的值单独占一个参数（`--token <token>`），不支持 `--token=<token>`。写错时 agent 报
`unknown argument` 并退出，报错里不重复参数的内容——它可能就是 token，而 stderr 会进系统日志。

## 上报字段

`src/collect.rs` 中的 `Facts` 与 `Metrics` 两个 struct 直接序列化为线上 JSON，是字段的权威定义。

- **`Facts`** 连接时上报一次：主机名、系统、内核、架构、虚拟化类型、CPU 型号与核数、内存与磁盘总量、本机 IPv4 / IPv6、agent 版本（`agent_version`）
- **`Metrics`** 每 `--interval` 秒上报：CPU、负载、内存、swap、磁盘、网卡收发速率与内核累计计数器、TCP / UDP 连接数、进程数、运行时间

`net_rx_total` / `net_tx_total` 为内核 lifetime 计数器，原样上报；`boot_id` 取自
`/proc/sys/kernel/random/boot_id`，是 hub 判定主机重启的唯一依据，**不要删**。

**请在宿主机上运行，不要装进容器**（除非容器挂了 lxcfs）。没有 lxcfs 时，
`/proc/stat`、`/proc/meminfo`、`/proc/loadavg`、`/proc/uptime` 读到的是**宿主机的全局值**，
而 `/proc/net/dev` 与挂载表又是容器 namespace 内的值：CPU、内存、负载是宿机的，
网卡与磁盘是容器的，两套口径混在一起且页面上没有任何标注。`Facts.cpu_cores` 统计的是
逻辑核（含超线程），与 `nproc` 一致。

协议说明见 [hub 源码](https://github.com/wwx0wwx/one-monitor/tree/main/hub)。

## 延迟检测与缺测

后台为每台服务器最多分配 64 个任务，间隔 5–3600 秒。目标填写域名或数字地址和端口，例如 `127.0.0.1:443`、`[::1]:443`。探测从安装 agent 的机器发起，测量 TCP 建连耗时，不包括 DNS。只填写获准监控的服务。

从 `jun` 起，首次探测在一秒内错开。数字地址不占 DNS 解析队列，域名解析并发上限 16。排队和解析合计超过 900 毫秒时单独报告未执行。解析明确失败或最多三个候选地址均无法连接算失败，每个候选最多等待 900 毫秒。hub v1.7.0 将未执行次数单列，失败率只以实测次数为分母。离线期间没有上报的轮次不在统计内。

网卡计数器不可读或不完整时，本轮省略两个累计值，保留上次基线。下一次成功时按实际经过时间计算速率。此时其他资源仍正常上报，瞬时网速暂显示零。

## 构建

需要 Rust stable。

```bash
cargo build --release
cargo test
cargo clippy --all-targets
```

发布产物为 x86_64 与 aarch64 的 musl 静态链接二进制。agent 按代号发布（`pio` → `voy` → `cas` → `new` → `jun`）：
推送对应代号的 tag，由 `.github/workflows/release-agent.yml` 构建并发布，hub 侧再把 `AGENT_TAG` 与
`hub/agent.pin` 指向新代号。详见仓库根目录 README 的「tag 纪律」。

## 许可

MIT

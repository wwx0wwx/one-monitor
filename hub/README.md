# monitor

## 特性

- 实时监控：秒级实时数据展示，支持 `/api/ws?v=2&gzip` 增量压缩推送与自适应大集群推送节奏
- 轻量高效：Rust 语言构建，内存批量写回大幅降低 SQLite 写盘放大，提供 `/healthz` 健康探针
- 自托管：完全掌控数据隐私，部署简单
- 通知：节点掉线、流量、到期与登录，推送到 Telegram 或自定义 Webhook

## 组成

三个组件同仓发布在 [one-monitor](https://github.com/wwx0wwx/one-monitor)：

| 目录 | 说明 |
|---|---|
| `hub/`（本目录） | hub：后台、API、公开页宿主 |
| [`agent/`](../agent) | Linux agent（版本代号制，pio → voy → cas → new → jun） |
| [`themes/default/`](../themes/default) | 内置默认主题 |

```
agent (Linux)  ──WebSocket / JSON-RPC 2.0──▶  hub (axum + SQLite)  ──▶  后台 + 状态页
```

发版与 tag 纪律见[仓库根 README](../README.md)。

## 全新部署（新 VPS）

目标拓扑：一台 VPS 跑 hub，一个 https 域名指向它，若干节点机跑 agent。
hub 只监听 `127.0.0.1:28080`，公网访问全部经过反向代理——这是设计如此，凭证不在链路上裸奔。
下面每条命令都可以原样复制执行（把 `hub.example.com` 换成你的域名）。

### 1. 安装 hub

在一台 systemd 发行版的 Linux VPS 上（x86_64 / aarch64，需要 root）：

```bash
curl -fsSL https://raw.githubusercontent.com/wwx0wwx/one-monitor/main/hub/install-hub.sh -o install-hub.sh
sudo sh install-hub.sh
```

有终端时给交互菜单，回车即默认值（端口 28080）；`curl | sh` 无终端时按默认安装。
脚本从 GitHub release 下载二进制并校验 sha256，装成 systemd 服务 `monitor-hub`，
数据全部落在 `/opt/monitor/data/`（SQLite 数据库 + 已安装主题目录）。

### 2. 取初始密码，配反向代理

初始密码在改密前持续有效。首次登录删除的是明文文件。安装后可在服务器终端读取初始密码。

```bash
sudo cat /opt/monitor/data/initial-password   # 0600，只限制文件属主读取；首次登录后自动删除
```

密码从 v1.6.2 起写进这个文件而不是日志：journal 里的明文密码要多活一个日志轮转周期，而且 hub 自己删不掉它。

然后按[「反向代理」](#反向代理)一节把域名指到 `127.0.0.1:28080`。
配好后**用 https 域名**打开 `https://hub.example.com/admin` 登录，到「安全」里改掉密码并绑定两步验证。

### 3. 添加节点（agent）

在后台「服务器」点击「添加服务器」，填写不超过 64 个字符的名称。默认仅管理员可见。保存后自动打开安装窗口。将完整命令复制到目标 Linux 主机，以 root 执行，再回到窗口查看首次上报。关掉窗口可以从名称下方的「安装」重新打开。凭据读取失败先重试，换发会让旧凭据立即失效。

安装和批量注册命令包含敏感信息，请使用可信终端，避免将命令保存到共享历史、截图或工单。示例中的尖括号占位符需要整体替换。若目标精简系统未安装 `curl`，可先用 `wget -qO-` 拉取脚本，`install.sh` 内部会自动回退使用 `wget`（兼容 GNU 与 BusyBox `wget`）。

```bash
curl -fsSL https://hub.example.com/install.sh | sh -s -- --server https://hub.example.com --token <TOKEN>
```

批量装机用「批量添加」（一小时内有效，最多 100 台）：后台点「批量添加」拿到 KEY，每台机器：

```bash
curl -fsSL https://hub.example.com/install.sh | sh -s -- --server https://hub.example.com --register <KEY>
```

批量注册使用主机名命名，仍默认私有。装完后可在后台「服务器」页用多选复选框一键 **批量设分组 / 批量公开**，也可按状态筛选（在线 / 离线 / 未接入 / 不公开）或快速置顶。

agent 装在节点的 `/opt/monitor/monitor-agent`，token 写在 0600 的 `/opt/monitor/agent.env`，
服务名为 `monitor-agent`。systemd 用 `journalctl -u monitor-agent -f` 看日志；OpenRC（如 Alpine / LXC）使用 `start-stop-daemon` 托管并在启动前自动归属 `/var/log/monitor-agent.log` 给 `monitor-agent`，用 `tail -f /var/log/monitor-agent.log` 看日志。服务启动后还需要在面板核对最近上报时间。

**升级 agent**：已装的 agent 不会自己更新，升级 hub 也不改动节点上已装的 agent。hub 升级后，在每台节点上重新执行
面板里该节点「安装 Agent」的命令即可——二进制由 hub 中转并按仓库内摘要校验，升级失败时安装器尝试还原原程序、服务定义和环境文件，分别报告文件与服务恢复结果。

### 4. 上传并激活主题

后台「主题」→ 上传主题包 → 点「使用」。主题包从对应 tag 的 release 下载，例如 komari-likely
（以 [Releases](https://github.com/wwx0wwx/one-monitor/releases) 里 `theme-komari-likely-v*` 的最新 tag 为准）：

```text
https://github.com/wwx0wwx/one-monitor/releases/download/theme-komari-likely-v1.4.0/theme.tar.gz
```

命令行安装需要 Bash、curl 和 jq。请在可信终端运行，将域名换成自己的 HTTPS 站点。登录与上传前确认使用同一会话。开启两步验证时还需提供动态码。

```bash
(
set -euo pipefail
umask 077
work=$(mktemp -d)
cd "$work"
site=https://hub.example.com
trap 'curl -fsS -b cj -X POST "$site/api/auth/logout" >/dev/null || true; rm -f cj theme.tar.gz; rmdir "$work"' EXIT
read -rsp "管理员密码 " password; echo
read -rp "动态码（未启用请回车） " code
printf '%s' "$password" | jq -Rs --arg code "$code" '{password:., code:$code}' |
  curl -fsS -c cj -H 'Content-Type: application/json' --data-binary @- "$site/api/auth/login" >/dev/null
curl -fSL -o theme.tar.gz \
  https://github.com/wwx0wwx/one-monitor/releases/download/theme-komari-likely-v1.4.0/theme.tar.gz
size=$(stat -c%s theme.tar.gz)
ticket=$(printf '%s' "$password" | jq -Rs '{current_password:.,scope:"theme"}' |
  curl -fsS -b cj -H 'Content-Type: application/json' --data-binary @- "$site/api/auth/confirm" | jq -er .ticket)
printf 'X-Confirmation: %s\n' "$ticket" |
  curl -fsS -b cj -H @- --data-binary @theme.tar.gz "$site/api/themes?offset=0&total=$size"
curl -fsS -b cj -X PUT -H 'Content-Type: application/json' \
  -d '{"theme":"komari-likely"}' "$site/api/settings"
)
```

单次请求上限 8 MiB，主题包上限 32 MiB。上例适用于单片上传。多片上传请使用后台或参考 `web-admin/src/lib/api.ts`，每次传输使用唯一的 32 位十六进制 `X-Upload-Id`，各片沿用相同编号、登录会话与总长度，偏移量逐片递增。浏览器支持时还会校验各片的 `X-Chunk-SHA256`。确认票据有效期五分钟，限当前会话和指定操作。

默认主题为纯黑白极简设计。`komari-likely` 在状态页右上角提供「访客显示设置」抽屉（含背景图、透明度、模糊度、外部请求等，存放在标准 `GET/PUT /api/themes/komari-likely/config`）。任何遵循上游 Monitor 规范、在 `theme.json` 中声明了 `config` 数组的第三方主题，均会在后台「主题」卡片上自动出现「配置」按钮。本机深浅色只影响当前浏览器；后台「设置」的公开账单开关决定访客能否读取账单字段。可从主题页打开「访客预览」检查公开结果。
每个键的含义与默认值见主题自己的 README（如 [komari-likely](../themes/komari-likely/README.md)）。

**主题是代码，不是数据**：它的 HTML/JS 与后台同源运行，能读取管理会话、调用全部管理 API，
状态页的每个访客也会执行它。「检查更新」从 GitHub 拉取的也还是代码；配置了 GitHub 代理时，下载到的包
会先和 GitHub 记录的摘要核对，对不上就拒绝安装，没有摘要可核对时同样拒绝。只安装你自己或信得过的作者
发布的主题；安装第三方主题前把它当成「要在你面板上以管理员身份执行的脚本」来审。

### 容器方式（可选）

```bash
docker run -d --name monitor -p 127.0.0.1:28080:28080 -v monitor-data:/data \
  ghcr.io/wwx0wwx/one-monitor:1.9.0
```

数据在卷 `monitor-data` 的 `/data`（数据库 + 主题目录）；初始密码在容器里：`docker exec monitor cat /data/initial-password`（首次登录后自删）。
镜像与同版本二进制来自同一次 release 构建。容器里的 hub 监听所有地址，所以上面只把端口映射到宿主机的回环地址，
和二进制安装一致；公网访问仍走[反向代理](#反向代理)，把域名指到 `127.0.0.1:28080`。不要写成 `-p 28080:28080`，那会把面板直接开到公网上。

容器部署里反代与 hub 之间是内网地址：首次登录后到「设置」打开「内网 X-Forwarded-For」，否则登录限流和登录记录里
看到的都是反代的地址。二进制安装（反代在本机）不需要这一步。

## 升级

请先阅读[升级清单与运维](../docs/v1.9.0.md)并按下文导出备份。重新下载安装器并运行，省略的端口与 `--site` 会沿用旧值。校验失败不替换程序。新服务启动或本机 HTTP 检查失败时，脚本尝试恢复原程序及服务文件，数据库不会自动回退。

```bash
sudo sh install-hub.sh --version v1.9.0 --yes    # 平时省略 --version，装脚本内置的最新 hub tag
```

主题升级可在后台「主题」点击检查更新，核对当前版本和目标版本，确认升级或降级。也可重新上传受信任的包。两者均无需重启 hub。
agent 升级：在每台节点上重跑安装命令，见[「添加节点」](#3-添加节点agent)。

## 流量怎么算

- **累计流量**只记 hub 亲眼看着网卡计数器涨上去的那部分。节点重启（`boot_id` 变了）或计数器回落时，
  以新读数重新对齐：不重复计，也不倒扣。
- **今日流量**和**本周期流量**从跨过边界后的第一次上报开始计，那次上报的增量就是新周期的起点数字。
  「今天」按 hub 所在机器的时区算（容器镜像默认 UTC，所以容器里的「今日」在 UTC 零点清零）；
  周期的起点日期由每台服务器自己的流量清零日决定。
- **节点离线（或 hub 停机）期间跨过了清零时刻**：节点重新上报时，距离它上一次上报的增量全部计入新周期。
  这是有意的取舍：hub 无从知道这段流量有多少发生在清零之前，宁可多报，也不因为少报而漏掉流量告警。
  节点正常在线时每秒上报一次，误差只有约一秒的流量；离线期间节点若重启过，`boot_id` 变了，这段增量不计。
- agent 上报的是内核网卡的累计字节数；常见的容器网卡、网桥、VLAN 子接口、隧道按名单排除，
  以免同一段流量被记两遍。请在宿主机上运行 agent，见 [agent 的 README](../agent/README.md)。

## 卸载与数据

```bash
sudo sh install-hub.sh --uninstall   # 卸服务，保留 /opt/monitor/data 下的数据库
sudo sh install-hub.sh --purge       # 连数据库一起删，不可撤销
```

日常备份：后台「数据」页下载备份（导入也是这里），不要在运行中单独复制主库。大库请参阅[离线恢复](#大型备份与离线恢复)。
导出时 hub 会在数据目录里短暂写一份副本（`monitor.db.backup-*.tmp`），导出结束就删，导出中途断开也不会留下；
hub 每次启动时还会清掉之前因断电或被强杀而残留的这类临时文件，之后每小时再清一次、只清一天没动过的，正在进行的导出、
恢复、主题安装和 GeoIP 下载不会被打断。所以数据目录里不该长期看到 `*.tmp`。
导入备份或上传主题时中途放弃，传到一半的文件（`monitor.db.upload-*.tmp`、`.upload-*.tmp`）在 hub 下次启动时清掉，
hub 不重启的话一天后也会清；再传时面板会从头开始。

从 v1.6.10 起，面板导出的备份自带一份内容校验值。导入时如果文件内容和导出时对不上——存放时损坏了，或者被改动过——
hub 会先拦下并说明情况，不碰现有数据，由你决定是否「仍然恢复」。更早版本导出的备份没有校验值，导入时只检查文件结构。

面板「数据」页的几个操作——导出、导入、回收空间，以及页面本身要数的行数——都要把全部数据读一遍，
其中导出的备份还多一道校验值，所以库越大越慢：两百万行历史（约 90 MB）时各多花几秒。
面板给这几个请求，以及「地理位置识别」的更新数据库、主题的检查更新和上传，留的时间比其它操作长得多（5 分钟），
慢的时候耐心等一下即可，不是卡住了。

## 反向代理

hub 只监听 `127.0.0.1:28080`，把它接到你的 https 域名上任选一种（`hub.example.com` 换成你的域名）：

**caddy**（自动签证书，Caddyfile）：

```text
hub.example.com {
    reverse_proxy 127.0.0.1:28080
}
```

**nginx**（/etc/nginx/sites-available/hub.example.com，证书自备）：

```nginx
map $http_upgrade $connection_upgrade { default upgrade; '' close; }

server {
    listen 443 ssl;
    listen [::]:443 ssl;
    server_name hub.example.com;
    ssl_certificate     /etc/letsencrypt/live/hub.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/hub.example.com/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:28080;
        proxy_http_version 1.1;
        # 导入备份与上传主题是分片传的，单片 4 MiB；这个数不随数据库增长。
        client_max_body_size 8m;
        # $http_host, not $host: nginx's $host drops the port, and behind a
        # non-default port the panel's Origin carries it -- the mismatch would
        # refuse every write, sign-in included.
        proxy_set_header Host              $http_host;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        # /api/agent/ws 与 /api/ws 是长连接。
        proxy_set_header Upgrade    $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
        proxy_buffering off;
        proxy_read_timeout 1h;
        proxy_send_timeout 1h;
    }
}
```

**cloudflare 隧道**（不用开任何入站端口，config.yml）：

```yaml
ingress:
  - hostname: hub.example.com
    service: http://127.0.0.1:28080
  - service: http_status:404
```

七点注意：

1. **Host 与 `X-Forwarded-Proto: https` 必须透传**（nginx 用上面的 `proxy_set_header`，Apache 用 `ProxyPreserveHost On`）。少一样，面板添加/安装节点就会 403，报错会提示「请通过 HTTPS 域名访问面板」。
2. **`client_max_body_size` 至少 8m**：备份导入和主题上传按 4 MiB 分片传输，请求体上限不够会传一半失败。
3. **WebSocket 升级头要放行**（上面的 `Upgrade`/`Connection` 两行）：实时推送和 agent 上报都是长连接。
4. **反代或 WAF 按路径正向白名单时**，除 `/` 与 `/api/` 外还要放行 `/healthz`（外部拨测）、`/install.sh`、`/agent/{arch}`（节点安装）和 `/node/{id}`（状态页详情页直链刷新）。Cloudflare 代理（橙云）场景可在后台「设置」打开 `cf_connecting_ip`，节点国家识别才不会被边缘地址冲掉；**开启此项时必须在防火墙或 nginx 层只放行 Cloudflare 回源网段（或使用 Cloudflare Tunnel / Authenticated Origin Pulls）**，避免攻击者直连源站伪造 `CF-Connecting-IP` 绕过登录限速。
5. **反代与 hub 之间经过内网**（如 Docker 桥接的两个容器）时，要到后台「设置」打开「内网 X-Forwarded-For」。它默认关闭：v1.6.14 起新装的 hub 不再信任内网地址发来的 X-Forwarded-For——反代在本机回环时用不着它，hub 直接面向公网时开着它等于让同网段的机器自报来源。升级上来的部署保持原来的做法，hub 启动时会把它记成明确的「开」，要收紧就手动关掉。同网段还有不受信机器时（同一个 Docker bridge 上还跑着别的东西），内网开关等于把伪造来源的能力交给它们——这时改填「信任的代理地址」：逗号分隔的 IP 或网段（如 `172.18.0.4, 10.0.0.0/24`），只有列出的地址发来的 `X-Forwarded-For` 会被信任，比整段内网收紧得多。
6. **默认的 IP 归属查询走 ipinfo.io**（在线、无需注册）：v1.7.3 起内置 24 小时 IP 缓存、约 1 req/s 全局限速、429 指数退避告警以及每小时对缺失国家节点的自动补查（长连接无需重连即可自愈）。100+ 节点集群或介意出网时，推荐在「设置 → 地理位置识别」切换到 `db-ip LITE` 或 `MaxMind` 本地库，本地库完全不出网（且查不到时不会回退到 `ipinfo.io`）。
7. **安全响应头与敏感操作二次确认**：hub 默认发送 `X-Content-Type-Options: nosniff`，并在管理后台 `/admin` 页面自动附加 `X-Frame-Options: DENY` 与 `Content-Security-Policy: frame-ancestors 'none'` 防止点击劫持；改密、开关两步验证、导出备份与上传主题包均需输入当前密码二次确认。反向代理上如果也加了 `nosniff`，响应里会有两行相同的头，无害；嫌重复就去掉反代里的那一行。
8. **NAT 机器 IP 与账单**：当 agent 上报的接口地址为私有段（RFC1918 / CGNAT / IPv6 ULA）时，后台 IP 列与管理员 API 自动回退至 hub 观测到的公网连接地址，并下发非敏感 `nat` 标记供状态页「最忙服务器」跳过高共享 NAT 机。账单周期支持月付至五年付（`quadrennial` / `quinquennial`），`once`（一次性付款）允许填写可选到期日（参与倒计时与到期提醒，不自动续期）。

## 常见坑

- **添加节点被 403 拒绝**：正常部署不需要 `--site`——配好反代、用 https 域名进面板就自动对了。仍被拒按序检查：浏览器地址是不是 https 域名（IP 直连不行）→ 反代是否透传 Host 与 `X-Forwarded-Proto` → hub 启动参数 `--site` 是否被误设（必须是 `https://域名`，不能是 IP、不能带路径，配错时启动日志有警告）。
- **端口**：默认 28080，且只听本机回环。换端口用 `--port`，升级不会冲掉。
- **主题图片必须 https**：`komari-likely` 的背景图与 Logo 链接必须以 `https://` 开头（http 图在 https 页面会被浏览器按混合内容拦截，主题保存时会拒绝）。
- **初始密码**只在数据库首次创建时写一次（`data/initial-password`，0600，首次登录即删），改密入口在后台「安全」。
- **延迟探测**：首启不预置任何任务（v1.6.2 起不再默认建浙江运营商探测），在后台「延迟」里按需添加；「设置」里的「新添加的服务器自动加入全部延迟检测任务」默认关。

## 构建

后台前端内嵌进二进制，必须先于 cargo 完成（默认主题不用管，`build.rs` 会按
`web-theme.pin` 从 vendor 自动落地）：

```bash
cd hub/web-admin && npm ci && npm run build && cd ..
cargo build --release    # 或 cargo test；干净 checkout 直接跑 cargo 会缺 web-admin/dist
```

`npm test` 用 vitest（Node ≥22.18）。

## 命令行参数

`install-hub.sh` 覆盖了绝大多数场景；直接跑二进制时（`monitor-hub --help`）：

```text
--listen [::]:28080   监听地址；安装器固定为 127.0.0.1:28080
--db monitor.db       数据库路径；主题目录默认取它旁边的 themes/
--themes <dir>        主题目录
--site https://…      面板对外的公网地址，仅反代后地址与浏览器地址不一致时需要（如 SSH 隧道进面板）
```

### 大型备份与离线恢复

面板使用 SQLite 一致性快照，包含登录资料和节点凭据。备份应加密保存在受控位置，另外保存安装主题、反代配置和本地地理库。禁止在线只拷贝主库文件，WAL 可能仍含已提交记录。导出后核对文件大小、节点数和最近采样时间。

v1.7.0 面板支持单库最大 2 GiB，以 4 MiB 分片上传。建议留出备份体积三倍加 64 MiB 的可用空间。大库、慢链路、代理超时或超过上限时，使用独立目录进行离线恢复。以下命令不启动服务。

```sh
umask 077
mkdir -m 700 ./recovery
/opt/monitor/monitor-hub --restore-to-new ./backup.db --db ./recovery/monitor.db
sqlite3 -readonly ./recovery/monitor.db 'PRAGMA integrity_check; SELECT count(*), max(last_seen) FROM node;'
```

请使用与备份相同或更新版本的 hub。命令会验证私有副本、执行迁移、清理旧登录会话和临时注册窗口。目标文件必须不存在，目标目录所在文件系统需支持硬链接。命令不会写入源备份或覆盖现有数据库。先核对结果，再在维护窗口停止自己的 hub 写入并完整保留旧数据目录，切换服务的数据库路径和文件属主，启动并检查登录、节点重连与最新上报。回滚时切回原目录和原二进制，保留新目录用于核对。不同版本的主库与 WAL、SHM 文件不可混用。

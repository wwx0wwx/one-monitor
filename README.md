# one-monitor

**稳定版 [v1.9.0](https://github.com/wwx0wwx/one-monitor/releases/tag/v1.9.0)** · [部署与恢复](hub/README.md) · [升级清单与运维](docs/v1.9.0.md) · [验证方法](hub/e2e/README.md)

新节点默认私有。已公开节点沿用原有开关。访客账单读取默认关闭。升级前请先从面板导出备份，并单独保留主题目录、反向代理和服务配置。


极简探针监控面板。hub、agent、主题同仓发布，各自独立构建，互不共享代码。

```
agent (Linux)  ──WebSocket / JSON-RPC 2.0──▶  hub (axum + SQLite)  ──▶  后台 + 状态页
```

| 目录 | 组件 | 说明 |
|---|---|---|
| [`hub/`](hub/) | monitor-hub | Rust + axum + SQLite。后台、API、公开页宿主，默认主题 vendor 内嵌 |
| [`agent/`](agent/) | monitor-agent | Rust 单文件静态链接，直读 /proc 上报 hub |
| [`themes/default/`](themes/default/) | 默认主题（1.4.0） | React + Vite，纯黑白极简配色（无背景图叠加），支持卡片/紧凑表格自动切换、搜索排序、`v=2&gzip` 增量推送与后台标签页暂停 |
| [`themes/komari-likely/`](themes/komari-likely/) | komari 风格主题（1.4.0） | 默认主题的完整独立副本改造：三色用量条、国旗与系统图标、紧凑表格、到期/洲筛选、剩余价值（实时汇率）、站内外观与背景图抽屉（标准 `theme_config` + 版本冲突保护与加载失败保护）、访客 IP 胶囊、`v=2&gzip` 增量推送与后台标签页暂停 |
| [`themes/roselune-lite-stranding/`](themes/roselune-lite-stranding/) | Death Stranding 主题（0.4.1） | 死亡搁浅风格状态页：点阵世界地图、时间雨与开罗尔尘埃、国界与城市三级下钻、`v=2&gzip` 增量推送、哈希 `/assets/*` 不可变 CDN 缓存与响应式壁纸 |

## 部署

三步起一整套（详见 [hub/README.md](hub/README.md) 的「全新部署」，含反向代理与常见坑）：

```bash
# 1. hub：装在一台 VPS 上（只监听 127.0.0.1:28080，按安装器输出的说明配反代）
curl -fsSL https://raw.githubusercontent.com/wwx0wwx/one-monitor/main/hub/install-hub.sh -o install-hub.sh
sudo sh install-hub.sh
sudo cat /opt/monitor/data/initial-password            # 初始密码文件（0600，首次登录后删除文件，改密前原密码仍有效）

# 2. 节点：面板「服务器」→ 添加，复制生成的命令到目标 VPS 执行（精简系统无 curl 时 install.sh 自动回退 wget）
curl -fsSL https://hub.example.com/install.sh | sh -s -- --server https://hub.example.com --token <TOKEN>

# 3. 主题：后台「主题」上传 release 里的 theme.tar.gz 并启用（如 theme-komari-likely-v1.4.0 / theme-roselune-lite-stranding-v0.4.1，亦兼容上游 Monitor 生态主题包，详见 hub/README）
```

升级同样一条命令：`sudo sh install-hub.sh --version v1.9.0 --yes`（省略 `--version` 默认装最新稳定版；没写的参数沿用上一次的）。

## tag 纪律

一个仓库的 release 列表混着三个组件，全靠 tag 前缀路由，谁也不许占别人的道：

| tag 形如 | 发布 | CI workflow |
|---|---|---|
| `vX.Y.Z` | hub（双架构二进制 + sha256sums + 容器镜像） | `release-hub` |
| `pio` / `voy` / `cas` / `new` / `jun` | agent（版本代号按深空探测器发射序递增） | `release-agent` |
| `theme-<short>-<版本>` | `themes/<short>/` 对应主题（theme.tar.gz + sha256） | `release-theme` |

因此 `releases/latest` 不再属于任何组件，所有下载都走定向 tag：

- `install-hub.sh` 默认装 `VERSION` 常量指名的 tag（发版同 PR 内更新它），`--version` 可指定或传 `latest`
- hub 中转 agent 二进制走 `AGENT_TAG` 常量（agent 发新代号时同 PR bump），且中继前按 `hub/agent.pin` 的 sha256 验签——镜像（`github_proxy`）换不了会装到节点上的字节；发新代号时同一提交里挪 `AGENT_TAG` 与 `agent.pin`
- hub 的主题更新按钮列 releases、按 `theme-<short>-` 前缀取最高版本，确认版本与升级或降级方向后安装；tag 尾部与 theme.json 的 `version` 对齐（`theme-default-v1.2.3` ↔ `1.2.3`）

## 发版节奏

- **hub**：`hub/` 有实质变更时发 `vX.Y.Z`。切 tag 的同一个提交里：bump `hub/Cargo.toml` 版本、bump `hub/install-hub.sh` 的 `VERSION`，并把 `PIN_amd64`/`PIN_arm64` 清空（release workflow 发布后会把两个摘要提交回 main，作为安装器的独立校验渠道）；若默认主题发了新版，还要挪 `hub/web-theme.pin`（tag + sha256）并刷新 `hub/vendor/theme/`
- **agent**：`agent/` 有实质变更时发下一个代号（pio → voy → cas → new → jun），hub 侧同 PR bump `AGENT_TAG` 并重算 `hub/agent.pin`（两个架构各一行 `<arch> <sha256>`，从 release 的 sha256sums.txt 抄）
- **主题**：`themes/<short>/` 有实质变更时发 `theme-<short>-v<版本>`，版本号与 theme.json 对齐；hub 通过 vendor pin 内嵌，升级 hub 即更新内置主题
- 顺序约束：主题先发（hub 的 pin 指向它的 release 资产 sha），再发 hub

CI 按 paths 过滤：`hub/**` 变更只跑 hub 的检查，`agent/**`、`themes/**` 同理；tag 触发的 release workflow 不受 paths 影响。

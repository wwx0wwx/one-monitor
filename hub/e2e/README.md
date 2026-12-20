# E2E：主链路

`main-path.mjs` 在一个全新的 hub 上走完小白用户的主路径：公开页空状态 → 登录（错密码的中文报错、地址栏停留）→ 面板添加服务器 → 安装对话框按需读 token → **一个说真实 JSON-RPC 协议的假 agent**（`hello` + 完整契约的 `report`）上线 → 状态页出现该节点及其 CPU 数字 → 键盘排序（含分组筛选下跨隐藏行）→ 登出。

浏览器经一个自签证书的迷你 TLS 反代访问 `https://e2e.test:<临时端口>`（域名在浏览器内部映射到回环）——provisioning 闸门只认 https 域名，`Secure` cookie 也只在 https 下存活，这是与生产一致的形态，不碰 `/etc/hosts`。

```bash
cd hub
cargo build                      # 调试构建即可，面板与主题已内嵌
cd e2e
npm ci
npx playwright install chromium  # CI 里用 --with-deps
npm test
```

跑在 ci-e2e（hub、agent、任一主题或该工作流变更触发）。所有断言列出并逐项打勾，任何一项失败即退出非零；hub 进程、TLS 代理、临时目录在 finally 里清理。

## 扩展测试

从仓库根目录执行。先按上文安装 Playwright 浏览器。所有数据库和服务均为测试进程自己创建。不要把系统服务的数据库路径传给这些测试。

```bash
(cd hub/web-admin && npm ci && npm run build)
(cd hub && cargo build --locked)
(cd agent && cargo build --locked)
(cd hub/e2e && npm ci)
for theme in default komari-likely; do
  (cd "themes/$theme" && npm ci && npm run lint && npm test && npm run build)
  E2E_THEME="$theme" node hub/e2e/main-path.mjs
done
python3 hub/e2e/real-agent.py
python3 hub/e2e/installers.py
```

- 默认不传 `E2E_THEME` 测内嵌版本，传入主题名则从对应的已构建目录加载。可用 `HUB_BIN` 和 `AGENT_BIN` 指定发布二进制的绝对路径。
- 浏览器走回环 TLS，覆盖 375 px 长站名、真实访客权限、登录与跨页退出、私有接入和历史导航。默认主题的扩展场景还会模拟写入延迟、单项失败以及改续费时暂存草稿。
- `real-agent.py` 用真实采集器连接回环 hub，执行 64 个 IPv4 与 localhost 目标、每个五轮，并检查断开状态。`installers.py` 仅用命令替身和临时目录，覆盖 hub / systemd / OpenRC（`start-stop-daemon` + 日志归属）、`wget` 回退、缺 HTTP 工具报错以及写入/重启/schema 变更回滚，不操作宿主机服务。
- 慢速恢复测试不在每次 CI 执行。选择有至少 4 GiB 可用空间的私有目录作为 `TMPDIR`。测试创建 64 台节点、88 天共 8,110,080 行资源记录，验证导出、分片回传、离线恢复、SQLite 完整性与会话失效。调试构建需要数分钟。

```bash
HUB_BIN="$PWD/hub/target/debug/monitor-hub" TMPDIR=/var/tmp python3 hub/e2e/large-backup.py
```

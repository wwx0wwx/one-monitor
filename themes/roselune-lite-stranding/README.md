# Death Stranding（roselune-lite-stranding）

死亡搁浅风格的状态页主题，自 [Rosélune Lite · Stranding](https://github.com/Dokoyamo-Lisa/roselune-lite)
（`406de6a`）改造而来，上游又源自 [Rosélune](https://github.com/Dokoyamo-Lisa/Meridian)。地图轮廓数据来自
[Natural Earth](https://www.naturalearthdata.com/)（公有领域），城市与中文译名来自 [GeoNames](https://www.geonames.org/)
（CC BY 4.0）。许可沿用上游的 AGPL-3.0。

## 相对上游的四项改动

1. **品牌名**：兜底文案（`index.html` 的 `<title>` 与 `main.ts` 的 fallback）由
   “Rosélune Lite · Stranding” 改为 “Death Stranding”；页面大标题仍优先使用 hub 的站名设置。
2. **详情卡片**：新增价格（`price/currency/billing_cycle`，尊重 one-monitor 的 `billing_hidden`）与
   延迟（`/api/nodes/{id}/metrics?series=ping`，取各探测目标最新中位数，无数据显示 —）。
3. **标签**：去掉了节点标签里的“大致在此处”后缀。
4. **三级地图**：世界 → 国家 → 城市。放大后以虚线绘制国界（Natural Earth 1:50m）；节点按名称匹配
   城市（简/繁/日/韩/英文变体，长名优先，如“洛杉矶-主力机”→洛杉矶、“東京-02”→东京）；匹配不到的
   节点在国家中心按黄金角螺旋确定性散布；城市簇可再点入城市视图（小环排布，Esc 逐级返回）。

## 0.3.0：站点配置与服务器章节

参考 [monitor-theme-timefall](https://github.com/sanqixy-sudo/monitor-theme-timefall) 的功能设计（AGPL-3.0，同出 Meridian），在 hub 后台「主题配置」中可设置：

- **公告与页脚**：首页蓝光提示条、页面末尾文字
- **章节显隐**：地图 / 流量 / 日志 / 服务器四章各自开关
- **场景**：时间雨滴、漂浮粒子与手印两个动画开关（关闭等同系统级减少动态效果）；晴天与雨天壁纸可换外链 URL，加载失败自动回退内置图
- **背景音乐**：多行直链歌单、随机播放、音量、自动播放（浏览器拦截时改为首次点击后开始）；不内置音频文件
- **服务器章节（IV）**：卡片 / 列表双视图、搜索、分组、状态筛选、排序；点击条目在地图上定位该国并打开其详情卡
- **移动端**：窄屏下章节导航变为底部栏，HUD 移至顶部，各章节单列适配

## 已修复

- **v0.3.2**：修复 v0.3.0 起「状态暂不可用，正在重试…」死循环（issue #11）——服务器章节空列表首次渲染时，复用逻辑误判首张卡片"已在位"而从未插入，第二张卡片触发 `insertBefore` NotFoundError 且被轮询的 catch 吞掉。`layoutSrv` 已提取为独立模块并以 jsdom 用例锁死该场景（含空盒首插、重排、删除、视图切换后复用、杂散子节点清理）。

## 构建

```sh
npm ci
npm run package          # tsc --noEmit + vite build + 打包 release/theme.tar.gz
MONITOR_HUB=https://hub.example.com npm run dev   # 本地开发，API 代理到 hub
```

## 数据文件与再生成

`public/status/` 下的地图数据随包发布：

| 文件 | 内容 |
|---|---|
| `land.json` / `coast.json` | 上游自带：陆地点阵掩码、海岸线 |
| `borders.json` | 国界线（Natural Earth 1:50m admin-0 boundary lines） |
| `cities.json` | 约 3100 座城市（人口 ≥20 万 + 机房常用城镇），含简/繁/日/韩文变体 |

后两者可重新生成（输入文件不入库，自行下载）：

```sh
curl -fsSL -o borders.geojson https://raw.githubusercontent.com/nvkelso/natural-earth-vector/master/geojson/ne_50m_admin_0_boundary_lines_land.geojson
curl -fsSL -o cities15000.zip https://download.geonames.org/export/dump/cities15000.zip
python3 scripts/make-map-data.py <输入目录> public/status
NODE_PATH=<opencc-js 所在目录> node scripts/add-simplified-names.mjs public/status/cities.json
```

补大陆译名（如 圣何塞/凤凰城/休斯顿）改 `make-map-data.py` 里的 `EXTRA_ZH` 表重跑即可。

## 发版

遵循仓库 tag 纪律：`themes/roselune-lite-stranding/` 有实质变更时打
`theme-roselune-lite-stranding-v<版本>`，版本号与 `theme.json` 对齐，CI 发布 `theme.tar.gz`。

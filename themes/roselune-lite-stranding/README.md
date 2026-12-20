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

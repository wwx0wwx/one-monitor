#!/usr/bin/env python3
"""Builds public/status/borders.json and public/status/cities.json.

Inputs (download once, kept outside the repo):
  borders.geojson  Natural Earth 1:50m admin-0 boundary lines
                   https://raw.githubusercontent.com/nvkelso/natural-earth-vector/master/geojson/ne_50m_admin_0_boundary_lines_land.geojson
  cities15000.zip  GeoNames cities above 15,000 people
                   https://download.geonames.org/export/dump/cities15000.zip

Usage: python3 make-map-data.py <input-dir> <output-dir>
"""
import io
import json
import re
import sys
import zipfile
from pathlib import Path

# Kept in the file and so in the theme, whatever the threshold lets through.
# Datacentre towns that sit below the population cut.
EXTRA_CITIES = {
    "ashburn", "council bluffs", "papillion", "hillsboro", "cedar rapids",
    "limestone", "markham", "naaldwijk", "falkenstein", "avesta", "sandviken",
    "quilicura", "pontault-combault", "saint-denis", "rüsselsheim",
}
MIN_POP = 200_000
CJK = re.compile(r"[\u3400-\u9fff\uf900-\ufaff\uac00-\ud7af]")
KANA_OR_HANGUL = re.compile(r"[\u3040-\u30ff\uac00-\ud7af]")

# GeoNames often lists only one Chinese spelling (frequently the Taiwanese one),
# and some mainland renderings are missing entirely. Merged into whatever the
# dump carries, keyed by ascii name, lowercase.
EXTRA_ZH = {
    "shenzhen": ["深圳"], "new york city": ["纽约"], "seoul": ["首尔"], "tokyo": ["东京"],
    "yokohama": ["横滨"], "kobe": ["神户"], "edinburgh": ["爱丁堡"], "koeln": ["科隆"],
    "duesseldorf": ["杜塞尔多夫"], "frankfurt am main": ["法兰克福"], "kowloon": ["九龙"],
    "san jose": ["圣何塞"], "santa clara": ["圣克拉拉"], "phoenix": ["凤凰城"],
    "houston": ["休斯敦", "休斯顿"], "buffalo": ["水牛城"], "kansas city": ["堪萨斯城"],
    "st. louis": ["圣路易斯"], "salt lake city": ["盐湖城"], "falkenstein": ["法尔肯施泰因"],
    "naaldwijk": ["纳尔德韦克"], "sapporo": ["札幌"], "fukuoka": ["福冈"],
    "busan": ["釜山"], "incheon": ["仁川"], "taichung": ["台中"],
    "réunion": ["留尼旺"], "são paulo": ["圣保罗"], "santiago": ["圣地亚哥"],
    "york": ["约克"], "dallas": ["达拉斯"], "seattle": ["西雅图"],
    "atlanta": ["亚特兰大"], "denver": ["丹佛"], "boston": ["波士顿"],
    "austin": ["奥斯汀"], "las vegas": ["拉斯维加斯"], "portland": ["波特兰"],
    "detroit": ["底特律"], "tampa": ["坦帕"], "orlando": ["奥兰多"],
    "sacramento": ["萨克拉门托"], "minneapolis": ["明尼阿波利斯"], "cleveland": ["克利夫兰"],
    "columbus": ["哥伦布"], "indianapolis": ["印第安纳波利斯"], "pittsburgh": ["匹兹堡"],
    "milwaukee": ["密尔沃基"], "nashville": ["纳什维尔"], "memphis": ["孟菲斯"],
    "oklahoma city": ["俄克拉何马城"], "louisville": ["路易斯维尔"], "baltimore": ["巴尔的摩"],
    "marseille": ["马赛"], "lyon": ["里昂"], "munich": ["慕尼黑"],
    "hamburg": ["汉堡"], "rotterdam": ["鹿特丹"], "zurich": ["苏黎世"],
    "geneva": ["日内瓦"], "milan": ["米兰"], "rome": ["罗马"],
    "madrid": ["马德里"], "barcelona": ["巴塞罗那"], "lisbon": ["里斯本"],
    "warsaw": ["华沙"], "stockholm": ["斯德哥尔摩"], "oslo": ["奥斯陆"],
    "helsinki": ["赫尔辛基"], "copenhagen": ["哥本哈根"], "dublin": ["都柏林"],
    "vienna": ["维也纳"], "prague": ["布拉格"], "bucharest": ["布加勒斯特"],
    "sofia": ["索菲亚"], "belgrade": ["贝尔格莱德"], "almaty": ["阿拉木图"],
    "dubai": ["迪拜"], "mumbai": ["孟买"], "bangkok": ["曼谷"],
    "hanoi": ["河内"], "kuala lumpur": ["吉隆坡"], "jakarta": ["雅加达"],
    "manila": ["马尼拉"], "sydney": ["悉尼"], "melbourne": ["墨尔本"],
    "auckland": ["奥克兰"], "toronto": ["多伦多"], "vancouver": ["温哥华"],
    "montreal": ["蒙特利尔"], "lima": ["利马"], "johannesburg": ["约翰内斯堡"],
    "cape town": ["开普敦"], "luxembourg": ["卢森堡"], "düsseldorf": ["杜塞尔多夫"],
    "stuttgart": ["斯图加特"], "cologne": ["科隆"], "frankfurt": ["法兰克福"],
    "nuremberg": ["纽伦堡"], "lehman": ["莱曼"],
}


def build_borders(src: Path, dst: Path) -> None:
    data = json.loads(src.read_text(encoding="utf-8"))
    lines = []
    for feature in data["features"]:
        geom = feature.get("geometry") or {}
        coords = []
        if geom.get("type") == "LineString":
            coords = [geom["coordinates"]]
        elif geom.get("type") == "MultiLineString":
            coords = geom["coordinates"]
        for run in coords:
            if len(run) < 2:
                continue
            # Deltas in hundredths of a degree, same encoding as coast.json
            out = []
            px = py = 0
            for lon, lat in run:
                x = round(lon * 100)
                y = round(lat * 100)
                out.extend((x - px, y - py))
                px, py = x, y
            lines.append(out)
    payload = {
        "v": 1,
        "kind": "borders",
        "q": 100,
        "src": "Natural Earth 1:50m admin-0 boundary lines (public domain)",
        "lines": lines,
    }
    dst.write_text(json.dumps(payload, separators=(",", ":")), encoding="utf-8")
    print(f"borders.json: {len(lines)} lines, {dst.stat().st_size // 1024} KiB")


def chinese(names: str) -> list[str]:
    han = []
    other = []
    for part in names.split(","):
        part = part.strip()
        if len(part) < 2 or not CJK.search(part):
            continue
        bucket = other if KANA_OR_HANGUL.search(part) else han
        if part not in bucket:
            bucket.append(part)
    return (han + other)[:4]


def build_cities(src: Path, dst: Path) -> None:
    with zipfile.ZipFile(src) as zf:
        text = zf.read("cities15000.txt").decode("utf-8")
    by_key = {}
    for line in io.StringIO(text):
        f = line.rstrip("\n").split("\t")
        if len(f) < 15:
            continue
        try:
            pop = int(f[14] or 0)
            lat, lon = float(f[4]), float(f[5])
        except ValueError:
            continue
        en = f[2] or f[1]
        keep = pop >= MIN_POP or en.lower() in EXTRA_CITIES
        if not keep:
            continue
        cc = f[8]
        if not cc or not en:
            continue
        key = (cc, en.lower())
        best = by_key.get(key)
        if best is not None and best["pop"] >= pop:
            continue
        base_zh = chinese(f[3] or "")
        extra_zh = EXTRA_ZH.get(en.lower(), [])
        by_key[key] = {
            "pop": pop,
            "en": en,
            "zh": extra_zh + [z for z in base_zh if z not in extra_zh],
            "lat": round(lat, 3),
            "lon": round(lon, 3),
        }
    countries = {}
    for (cc, _), c in sorted(by_key.items(), key=lambda kv: -kv[1]["pop"]):
        # Compact rows rather than objects — the four key names repeated three
        # thousand times were a quarter of the file: [en, zh?, lat, lon]
        row = [c["en"]]
        if c["zh"]:
            row.append(c["zh"])
        row.append(c["lat"])
        row.append(c["lon"])
        countries.setdefault(cc, []).append(row)
    payload = {
        "v": 1,
        "kind": "cities",
        "src": "GeoNames cities15000 (CC BY 4.0)",
        "countries": countries,
    }
    dst.write_text(json.dumps(payload, separators=(",", ":")), encoding="utf-8")
    total = sum(len(v) for v in countries.values())
    zh = sum(1 for v in countries.values() for c in v if len(c) > 3)
    print(f"cities.json: {len(countries)} countries, {total} cities ({zh} with a CJK name), {dst.stat().st_size // 1024} KiB")


def main() -> None:
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    src_dir, dst_dir = Path(sys.argv[1]), Path(sys.argv[2])
    build_borders(src_dir / "borders.geojson", dst_dir / "borders.json")
    build_cities(src_dir / "cities15000.zip", dst_dir / "cities.json")


if __name__ == "__main__":
    main()

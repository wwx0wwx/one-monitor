import { lazy, Suspense, useCallback, useEffect, useState } from "react"
import { LayoutGrid, List, Moon, Search, Sun, Wrench, X } from "lucide-react"

import { NodeCard } from "@/components/NodeCard"
import { NodeTable } from "@/components/NodeTable"
import { Summary } from "@/components/Summary"
import { Button } from "@/components/ui/button"
import { Skeleton } from "@/components/ui/skeleton"
import { api, preview, useNodes, type Node } from "@/lib/api"
import {
  defaultViewMode,
  isOfflineNode,
  matchesSearch,
  sortNodes,
  VIEW_MODE_KEY,
  type SortKey,
  type ViewMode,
} from "@/lib/view"

type Me = { hub_offset?: string; theme?: Record<string, string>; authed: boolean; site_name: string; site_description: string; public_page: boolean }

// Split out because recharts is most of this bundle and the list page draws no
// chart. The landing page is 242 kB rather than 629 kB (77 kB gzipped against
// 188 kB), with the rest fetched immediately after it paints.
const loadDetail = () => import("@/components/NodeDetail").then((m) => ({ default: m.NodeDetail }))
const NodeDetail = lazy(loadDetail)

// `/node/{id}` is a real page: it survives a reload, can be linked to, and back
// leaves the detail view rather than the site. The hub serves index.html for any
// unknown path, so no server-side route is required.
function useNodeRoute() {
  // What the address names: a node, the list, or neither. `/` is the list and
  // so is `/index.html`, which the hub serves the page from as well;
  // `/node/5` is that node. Anything else is no page this theme has. It used
  // to get the list, which made a mistyped or stale link look like a working
  // one.
  const read = () => {
    const path = location.pathname.replace(/\/+$/, "")
    const match = path.match(/^\/node\/(\d+)$/)
    return { id: match ? Number(match[1]) : null, missing: !(match || path === "" || path === "/index.html") }
  }
  const [route, setRoute] = useState(read)
  useEffect(() => {
    const sync = () => setRoute(read())
    addEventListener("popstate", sync)
    return () => removeEventListener("popstate", sync)
  }, [])
  const navigate = useCallback((next: number | null) => {
    if (next === null && history.state?.fromList) {
      history.back()
      return
    }
    const cur = read()
    if (next === null) history.replaceState({}, "", "/" + location.search)
    else history.pushState({ fromList: cur.id === null && !cur.missing }, "", "/node/" + next + location.search)
    setRoute({ id: next, missing: false })
    scrollTo(0, 0)
  }, [])
  return [route.id, navigate, route.missing] as const
}

const THEME_CHOICE = "theme-choice"

function useTheme() {
  // Only an explicit toggle writes THEME_CHOICE; first-time visitors stay in
  // system mode and track live OS dark/light changes across visits.
  const readChoice = (): boolean | null => {
    try {
      const saved = localStorage.getItem(THEME_CHOICE)
      return saved === "dark" ? true : saved === "light" ? false : null
    } catch {
      return null
    }
  }
  const [followSystem, setFollowSystem] = useState(() => readChoice() === null)
  const [dark, setDark] = useState(() => readChoice() ?? matchMedia("(prefers-color-scheme: dark)").matches)
  useEffect(() => {
    document.documentElement.classList.toggle("dark", dark)
  }, [dark])
  useEffect(() => {
    if (!followSystem) return
    const mq = matchMedia("(prefers-color-scheme: dark)")
    const sync = () => setDark(mq.matches)
    mq.addEventListener("change", sync)
    return () => mq.removeEventListener("change", sync)
  }, [followSystem])
  return [dark, () => {
    const next = !dark
    try {
      localStorage.setItem(THEME_CHOICE, next ? "dark" : "light")
    } catch {
      /* the class is still toggled for this visit */
    }
    setFollowSystem(false)
    setDark(next)
  }] as const
}

function setTitle(value: string) { document.title = value }

export default function App() {
  const [dark, toggleTheme] = useTheme()
  const [me, setMe] = useState<Me | null>(null)
  const [meError, setMeError] = useState("")
  const { nodes, error, closed, identity } = useNodes()
  const [open, go, missing] = useNodeRoute()
  const [search, setSearch] = useState("")
  const [offlineOnly, setOfflineOnly] = useState(false)
  const [sortBy, setSortBy] = useState<SortKey>("default")
  const [savedView, setSavedView] = useState<string | null>(() => {
    try {
      return localStorage.getItem(VIEW_MODE_KEY)
    } catch {
      return null
    }
  })

  const setViewMode = (mode: ViewMode) => {
    setSavedView(mode)
    try {
      localStorage.setItem(VIEW_MODE_KEY, mode)
    } catch {
      /* keep selection for this tab */
    }
  }

  // Esc leaves a detail page for the list, the same trip the back button and the
  // site name offer a pointer. Bound only while one is open, and removed with it.
  useEffect(() => {
    if (open === null) return
    const onKey = (e: KeyboardEvent) => { if (e.key === "Escape") go(null) }
    addEventListener("keydown", onKey)
    return () => removeEventListener("keydown", onKey)
  }, [open, go])

  const loadMe = useCallback(() => {
    // `|| "..."` because an empty message reads as no error: api() falls back to
    // res.statusText, which HTTP/2 and HTTP/3 removed, so a bodiless 502 from a
    // proxy arrives as "". The check below would then take the loading branch and
    // the retry button would never render.
    return api<Me>("/me")
      .then((next) => { setMe(next); setMeError("") })
      .catch((e: Error) => setMeError(e.message || "网络错误"))
  }, [])

  useEffect(() => {
    loadMe()
    // Warmed here rather than left to Suspense, which requests the chunk only
    // once a render reaches the detail view, itself waiting on /me. Without this
    // the split trades its first paint for a full-page skeleton over the first
    // node opened: 2.6s click-to-chart on 4G against 1.4s unsplit, 1.7s warm.
    void loadDetail()
  }, [loadMe])

  // The status page was closed while this tab was open. `me` holds whatever it
  // reported at load, so it is re-queried; the effect below then directs an
  // anonymous visitor to the panel rather than leaving them on a list that
  // stopped updating with only a red line to explain it.
  useEffect(() => {
    if (closed) void loadMe()
  }, [closed, loadMe])

  useEffect(() => {
    if (!preview && me && !me.public_page && !me.authed) location.href = "/admin/"
  }, [me])

  useEffect(() => {
    if (me && identity !== null && me.authed !== identity) location.reload()
  }, [me, identity])

  useEffect(() => {
    if (preview) return
    const check = () => {
      if (!document.hidden) void api<Me>("/me").then((fresh) => {
        if (me && me.authed !== fresh.authed) location.reload()
      }).catch(() => {})
    }
    document.addEventListener("visibilitychange", check)
    window.addEventListener("focus", check)
    return () => {
      document.removeEventListener("visibilitychange", check)
      window.removeEventListener("focus", check)
    }
  }, [me])

  const sorted = [...(nodes ?? [])].sort((a, b) => a.sort - b.sort || a.id - b.id)
  const selected = sorted.find((n) => n.id === open)
  // The group filter is a dimension the operator files servers under; if the
  // selected group is renamed or removed on the hub, fall back to "全部" so the
  // page never misreports an existing fleet as empty.
  const [group, setGroup] = useState("")
  const groups = [...new Set(sorted.map((n) => n.group).filter(Boolean))].sort((a, b) => a.localeCompare(b, "zh-Hans-CN"))
  const activeGroup = group && groups.includes(group) ? group : ""
  const shown = activeGroup ? sorted.filter((n) => n.group === activeGroup) : sorted
  const offlineInShown = shown.filter(isOfflineNode).length
  const displayed = sortNodes(
    shown.filter((n) => (!offlineOnly || isOfflineNode(n)) && matchesSearch(n, search)),
    sortBy,
  )
  const viewMode = defaultViewMode(savedView, sorted.length)
  const exitPreviewUrl = (() => {
    if (!preview) return "/"
    const url = new URL(location.href)
    url.searchParams.delete("visitor")
    return `${url.pathname}${url.search}${url.hash}` || "/"
  })()

  // `/node/{id}` is a page people bookmark and share, so the tab needs the node's
  // name. The site name rather than a fixed string, since the hub lets an operator
  // rename the site.
  useEffect(() => {
    setTitle([selected?.name, me?.site_name || "Monitor"].filter(Boolean).join(" · "))
  }, [selected?.name, me?.site_name])

  // The description the operator wrote is both page copy and the meta a crawler
  // reads; the page keeps its own copy current with whatever /me reported.
  useEffect(() => {
    const text = me?.site_description?.trim() ?? ""
    let meta = document.querySelector<HTMLMetaElement>('meta[name="description"]')
    if (text) {
      if (!meta) {
        meta = document.createElement("meta")
        meta.name = "description"
        document.head.appendChild(meta)
      }
      meta.content = text
    }
  }, [me?.site_description])

  // Only while there is nothing else to show. Once `me` has loaded, a later
  // failure belongs beside the page rather than over it.
  if (!me) return (
    <div className="grid min-h-svh place-items-center p-6 text-sm text-muted-foreground">
      {meError ? <div className="space-y-3 text-center"><p role="alert">加载失败：{meError}</p><Button onClick={loadMe}>重试</Button></div> : "加载中…"}
    </div>
  )

  // The status page is closed and nobody is signed in: redirect to the panel.
  if (!me.public_page && !me.authed) return preview ? <p className="p-6">访客预览 · 公开状态页已关闭</p> : null
  if (identity !== null && identity !== me.authed) return null

  const picture = (input = "") => {
    const [light, night] = input.split("|")
    return dark ? night || light : light
  }
  const desktop = picture(me.theme?.bg_desktop)
  const mobile = picture(me.theme?.bg_mobile)
  return (
    <div className="relative isolate min-h-svh">
      {preview && (
        <div className="flex flex-wrap items-center justify-center gap-3 bg-secondary px-4 py-2 text-center text-sm">
          <span>访客预览 · 不使用管理员登录信息</span>
          <a href={exitPreviewUrl} className="underline hover:opacity-80">退出预览</a>
        </div>
      )}
      {me.theme?.bg_enabled === "on" && (desktop || mobile) && (
        <picture className="pointer-events-none fixed inset-0 -z-10" aria-hidden="true">
          {mobile && <source media="(max-width: 639px)" srcSet={mobile} />}
          <img className="h-full w-full" src={desktop || mobile} alt="" style={{
            objectFit: me.theme.bg_fit === "contain" ? "contain" : "cover",
            objectPosition: me.theme.bg_position || "center",
            opacity: Number(me.theme.bg_opacity ?? 100) / 100,
            filter: "blur(" + Number(me.theme.bg_blur ?? 0) + "px)",
          }} />
        </picture>
      )}
      <header className="sticky top-0 z-10 border-b bg-background/80 backdrop-blur">
        <div className="mx-auto max-w-[1400px] px-4 py-3 sm:px-6">
          {/* The site name is one way back to the list; the node page also
              carries its own back button. */}
          <div className="flex items-center gap-2 sm:gap-3">
            <button className="min-w-0 truncate font-semibold transition-opacity hover:opacity-70" onClick={() => go(null)}>
              {me.site_name || "Monitor"}
            </button>
            {me.site_description?.trim() && (
              <span className="min-w-0 truncate text-xs text-muted-foreground">{me.site_description.trim()}</span>
            )}
            <div className="flex-1" />
            {/* The panel is a separate app built into the hub, not part of this
                theme, so this is a navigation rather than a route. */}
            <Button variant="ghost" size="sm" asChild className="shrink-0">
              <a href="/admin/">
                <Wrench /> {me.authed ? "进入后台" : "登录"}
              </a>
            </Button>
            <Button variant="ghost" size="icon" className="shrink-0" onClick={toggleTheme} title="切换本机深浅色" aria-label="切换深浅色">
              {dark ? <Sun /> : <Moon />}
            </Button>
          </div>
        </div>
      </header>

      <main className="mx-auto max-w-[1400px] space-y-5 px-4 py-4 sm:px-6">
        {error && <p className="text-sm text-destructive">{error}</p>}

        {missing ? (
          <p className="py-16 text-center text-sm text-muted-foreground">
            没有这个页面：{location.pathname}。<button className="underline" onClick={() => go(null)}>返回状态页</button>
          </p>
        ) : open !== null ? (
          !nodes ? (
            <Skeleton className="h-96" />
          ) : selected ? (
            <Suspense fallback={<Skeleton className="h-96" />}>
              <NodeDetail node={selected} onBack={() => go(null)} />
            </Suspense>
          ) : (
            <p className="py-16 text-center text-sm text-muted-foreground">
              服务器不存在或未公开。<button className="underline" onClick={() => go(null)}>返回列表</button>
            </p>
          )
        ) : !nodes ? (
          <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
            {[0, 1, 2].map((i) => (
              <Skeleton key={i} className="h-72" />
            ))}
          </div>
        ) : (
          <>
            <Summary
              offset={me.hub_offset}
              nodes={shown}
              offlineOnly={offlineOnly}
              onToggleOffline={() => setOfflineOnly((v) => !v)}
              onOpenNode={go}
            />
            {groups.length > 0 && (
              <div className="flex flex-wrap items-center gap-1.5">
                <button
                  onClick={() => setGroup("")}
                  className={`rounded-full border px-2.5 py-1 text-xs transition-colors ${activeGroup === "" ? "border-primary bg-secondary font-medium" : "text-muted-foreground hover:bg-muted"}`}
                >
                  全部 {sorted.length}
                </button>
                {groups.map((g) => (
                  <button
                    key={g}
                    onClick={() => setGroup(g === activeGroup ? "" : g)}
                    className={`rounded-full border px-2.5 py-1 text-xs transition-colors ${g === activeGroup ? "border-primary bg-secondary font-medium" : "text-muted-foreground hover:bg-muted"}`}
                  >
                    {g} {sorted.filter((n) => n.group === g).length}
                  </button>
                ))}
              </div>
            )}
            {sorted.length > 0 && (
              <div className="flex flex-wrap items-center gap-2">
                <div className="relative min-w-0 flex-1 sm:max-w-xs">
                  <Search className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground" />
                  <input
                    type="text"
                    value={search}
                    onChange={(e) => setSearch(e.target.value)}
                    placeholder="搜索名称、标签、分组、地区…"
                    aria-label="搜索服务器"
                    className="h-9 w-full min-w-0 rounded-md border bg-background pr-8 pl-8 text-xs outline-none placeholder:text-muted-foreground focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50"
                  />
                  {search && (
                    <button
                      type="button"
                      onClick={() => setSearch("")}
                      aria-label="清空搜索"
                      className="absolute top-1/2 right-2 -translate-y-1/2 rounded p-0.5 text-muted-foreground hover:text-foreground"
                    >
                      <X className="size-3.5" />
                    </button>
                  )}
                </div>
                {(offlineInShown > 0 || offlineOnly) && (
                  <button
                    type="button"
                    onClick={() => setOfflineOnly((v) => !v)}
                    aria-pressed={offlineOnly}
                    className={`inline-flex h-9 items-center gap-1 rounded-md border px-2.5 text-xs transition-colors ${
                      offlineOnly
                        ? "border-destructive/60 bg-destructive/10 font-medium text-destructive"
                        : "border-destructive/30 text-destructive hover:bg-destructive/10"
                    }`}
                  >
                    仅看离线 <span className="tnum">{offlineInShown}</span>
                  </button>
                )}
                <div className="ml-auto flex items-center gap-2">
                  <select
                    aria-label="排序方式"
                    value={sortBy}
                    onChange={(e) => setSortBy(e.target.value as SortKey)}
                    className="h-9 rounded-md border bg-background px-2.5 text-xs outline-none focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50"
                  >
                    <option value="default">默认顺序</option>
                    <option value="offline">离线优先</option>
                    <option value="cpu">CPU 降序</option>
                    <option value="mem">内存降序</option>
                    <option value="traffic">流量占比降序</option>
                    <option value="expiry">即将到期</option>
                  </select>
                  <div className="inline-flex h-9 items-center rounded-md border p-0.5" role="group" aria-label="视图切换">
                    <button
                      type="button"
                      onClick={() => setViewMode("cards")}
                      aria-pressed={viewMode === "cards"}
                      aria-label="卡片视图"
                      title="卡片视图"
                      className={`inline-flex h-full items-center gap-1 rounded-sm px-2 text-xs transition-colors ${
                        viewMode === "cards" ? "bg-secondary font-medium text-foreground" : "text-muted-foreground hover:text-foreground"
                      }`}
                    >
                      <LayoutGrid className="size-3.5" />
                      <span className="hidden sm:inline">卡片</span>
                    </button>
                    <button
                      type="button"
                      onClick={() => setViewMode("table")}
                      aria-pressed={viewMode === "table"}
                      aria-label="表格视图"
                      title="紧凑表格视图"
                      className={`inline-flex h-full items-center gap-1 rounded-sm px-2 text-xs transition-colors ${
                        viewMode === "table" ? "bg-secondary font-medium text-foreground" : "text-muted-foreground hover:text-foreground"
                      }`}
                    >
                      <List className="size-3.5" />
                      <span className="hidden sm:inline">表格</span>
                    </button>
                  </div>
                </div>
              </div>
            )}
            {shown.length === 0 ? (
              <div className="py-16 text-center text-sm text-muted-foreground">
                <p>还没有服务器</p>
                <p className="mt-1 text-xs">{me.authed ? <a className="underline" href="/admin/nodes">添加第一台服务器</a> : "管理员可从右上角登录并添加服务器"}</p>
              </div>
            ) : displayed.length === 0 ? (
              <div className="py-16 text-center text-sm text-muted-foreground">
                <p>没有匹配的服务器</p>
                <button
                  type="button"
                  className="mt-2 text-xs underline hover:text-foreground"
                  onClick={() => {
                    setSearch("")
                    setOfflineOnly(false)
                  }}
                >
                  清除筛选
                </button>
              </div>
            ) : viewMode === "table" ? (
              <NodeTable nodes={displayed} onOpen={go} />
            ) : (
              <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
                {displayed.map((n: Node) => (
                  <NodeCard key={n.id} node={n} onOpen={go} authed={me.authed} />
                ))}
              </div>
            )}
          </>
        )}
      </main>
    </div>
  )
}

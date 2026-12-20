// The theme page: upload, switch, update from GitHub.
import { useEffect, useRef, useState } from "react"
import { RefreshCw, Trash2, Upload } from "lucide-react"
import { toast } from "sonner"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { confirmation, api, upload } from "@/lib/api"

import { ConfirmDialog, PasswordDialog } from "./shared"
import type { Settings } from "./settings"

export type Theme = {
  name: string
  short: string
  description: string
  version: string
  author: string
  url: string
  selected: boolean
  // 内置主题在二进制里，没有目录可删。装上一份同名的会顶替它，那一份就是普通
  // 主题，删掉之后内置的重新顶上。
  builtin: boolean
}

export function Themes() {
  const [themes, setThemes] = useState<Theme[] | null>(null)
  const [busy, setBusy] = useState("")
  const [doomed, setDoomed] = useState<Theme | null>(null)
  const [zoomed, setZoomed] = useState<Theme | null>(null)
  const [pendingUpload, setPendingUpload] = useState<File | null>(null)
  const [pendingUpdate, setPendingUpdate] = useState<{
    theme: Theme
    current: string
    version: string
    downgrade: boolean
  } | null>(null)
  const picker = useRef<HTMLInputElement>(null)
  // 站点级的状态页背景：开关与链接草稿各自独立保存，避免失焦保存与开关竞态。
  const [bgEnabled, setBgEnabled] = useState<"on" | "off">("off")
  const [bgDesktop, setBgDesktop] = useState("")
  const [bgMobile, setBgMobile] = useState("")
  const [bgSaved, setBgSaved] = useState({ desktop: "", mobile: "" })
  const [savingBg, setSavingBg] = useState(false)
  // One error per load, so a failed background read cannot be erased by the
  // theme list's success and vice versa. Either failing used to be swallowed
  // entirely -- the list one even answered `[]`, so a broken fetch read as
  // "hub has no themes", a state that cannot happen (the default is built in).
  const [themesErr, setThemesErr] = useState<string | null>(null)
  const [bgErr, setBgErr] = useState<string | null>(null)

  const loadBg = () =>
    api<Settings>("/settings")
      .then((s) => {
        const desktop = String(s.bg_desktop ?? "")
        const mobile = String(s.bg_mobile ?? "")
        setBgEnabled(s.bg_enabled === "on" ? "on" : "off")
        setBgDesktop(desktop)
        setBgMobile(mobile)
        setBgSaved({ desktop, mobile })
        setBgErr(null)
      })
      .catch((e: Error) => setBgErr(e.message || "网络错误"))

  const loadThemes = () =>
    api<{ themes: Theme[] }>("/themes")
      .then((data) => {
        setThemes(data.themes)
        setThemesErr(null)
      })
      .catch((e: Error) => setThemesErr(e.message || "网络错误"))

  const load = () => {
    loadThemes()
    loadBg()
  }
  useEffect(() => { load() }, [])

  async function toggleBg(on: boolean) {
    const next: "on" | "off" = on ? "on" : "off"
    const prev = bgEnabled
    setBgEnabled(next)
    try {
      await api("/settings", { method: "PUT", body: JSON.stringify({ bg_enabled: next }) })
      toast.success(on ? "已开启背景图" : "已关闭背景图")
    } catch (e) {
      setBgEnabled(prev)
      toast.error(`${(e as Error).message}（没有保存，已改回原值）`)
    }
  }

  async function saveBgUrls(e?: React.FormEvent) {
    e?.preventDefault()
    const desktop = bgDesktop.trim()
    const mobile = bgMobile.trim()
    setSavingBg(true)
    try {
      await api("/settings", {
        method: "PUT",
        body: JSON.stringify({ bg_desktop: desktop, bg_mobile: mobile }),
      })
      setBgDesktop(desktop)
      setBgMobile(mobile)
      setBgSaved({ desktop, mobile })
      toast.success("背景图链接已保存")
    } catch (err) {
      toast.error((err as Error).message)
    } finally {
      setSavingBg(false)
    }
  }

  async function select(short: string) {
    try {
      await api("/settings", { method: "PUT", body: JSON.stringify({ theme: short }) })
      setThemes((old) => old?.map((theme) => ({ ...theme, selected: theme.short === short })) ?? old)
      toast.success("主题已切换")
    } catch (e) {
      toast.error((e as Error).message)
    }
  }

  async function install(file: File, currentPassword: string) {
    setBusy("upload")
    try {
      const { theme } = await upload<{ theme: Theme }>("/themes", file, undefined, {
        headers: await confirmation("theme", currentPassword),
      })
      // The hub reads a theme from disk on every request, so it is already live;
      // reloading the list only brings this page up to date.
      toast.success(`已安装 ${theme.name} ${theme.version}`)
      setPendingUpload(null)
      load()
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setBusy("")
    }
  }

  // Only a theme whose manifest names a GitHub repository has a source to update
  // from; the hub refuses anything else, and this merely hides the button.
  const updatable = (theme: Theme) => theme.url.startsWith("https://github.com/")

  async function update(theme: Theme) {
    setBusy(`update:${theme.short}`)
    try {
      const path = "/themes/" + theme.short + "/update"
      const { current, version, downgrade } = await api<{ current: string; version: string; downgrade: boolean }>(path, { method: "POST" })
      if (current === version) {
        toast.success(theme.name + " 已是最新版本 " + version)
        return
      }
      setPendingUpdate({ theme, current, version, downgrade })
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setBusy("")
    }
  }

  async function confirmUpdate() {
    if (!pendingUpdate) return
    const { theme, current, version } = pendingUpdate
    setBusy(`update:${theme.short}`)
    try {
      const path = "/themes/" + theme.short + "/update?" + new URLSearchParams({ from: current, to: version })
      const result = await api<{ updated: boolean; version: string }>(path, { method: "POST" })
      toast.success(theme.name + " 当前版本 " + result.version)
      setPendingUpdate(null)
      load()
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setBusy("")
    }
  }

  async function remove(theme: Theme) {
    setBusy("delete")
    try {
      await api(`/themes/${theme.short}`, { method: "DELETE" })
      toast.success(`已删除 ${theme.name}`)
      load()
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setBusy("")
      setDoomed(null)
    }
  }

  // Loading and error come before anything else; the "no themes" empty state
  // belongs to a successful empty answer alone, never to a failed fetch.
  if (!themes) {
    return themesErr ? (
      <div className="space-y-3 text-center text-sm">
        <p role="alert" className="text-destructive">加载失败：{themesErr}</p>
        <Button size="sm" variant="outline" onClick={loadThemes}>
          <RefreshCw /> 重试
        </Button>
      </div>
    ) : (
      <p className="text-sm text-muted-foreground">加载中…</p>
    )
  }
  return (
    <div className="space-y-4">
      {/* The list is already up while the background-image settings failed:
          one road broken, not the page. */}
      {bgErr && (
        <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border bg-destructive/10 px-4 py-3 text-sm text-destructive">
          <span role="alert">背景图设置加载失败：{bgErr}</span>
          <Button size="sm" variant="outline" onClick={loadBg}>
            <RefreshCw /> 重试
          </Button>
        </div>
      )}
      <Card className="gap-4 p-5">
        <div className="flex items-start justify-between gap-4">
          <div>
            <h3 className="text-sm font-medium">背景图</h3>
            <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
              状态页整页背景，对全部访客生效。图床直链（必须 https://），桌面与移动可各设一张，缺一张时两端共用。
              <br />
              本站主题均支持背景图。komari-likely 可在 <a className="underline" href="/?appearance=1">访客显示设置</a> 调整透明度、模糊和铺满方式。<a className="underline" href="/?visitor=1" target="_blank" rel="noreferrer">访客预览</a>
            </p>
          </div>
          <Switch
            checked={bgEnabled === "on"}
            onCheckedChange={toggleBg}
            aria-label="背景图开关"
          />
        </div>
        <form onSubmit={saveBgUrls} className="space-y-3">
          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label className="text-xs">桌面版链接</Label>
              <Input
                value={bgDesktop}
                placeholder="https://…"
                onChange={(e) => setBgDesktop(e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label className="text-xs">移动版链接</Label>
              <Input
                value={bgMobile}
                placeholder="https://…"
                onChange={(e) => setBgMobile(e.target.value)}
              />
            </div>
          </div>
          <div className="flex flex-wrap items-center gap-3">
            <Button
              type="submit"
              size="sm"
              disabled={savingBg || (bgDesktop.trim() === bgSaved.desktop && bgMobile.trim() === bgSaved.mobile)}
            >
              {savingBg ? "保存中…" : "保存背景图链接"}
            </Button>
            <span className="text-xs text-muted-foreground">
              支持 <code>浅色图|暗色图</code> 格式分别指定深浅色背景
            </span>
          </div>
        </form>
      </Card>

      <Card className="gap-4 p-5">
        <div>
          <h3 className="text-sm font-medium">安装主题</h3>
          <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
            上传主题作者发布的 <code>theme.tar.gz</code>，同名主题整体替换。
            <br />
            主题的 <code>url</code> 指向 GitHub 仓库时，卡片上的 <RefreshCw className="inline size-3" /> 从它最新的
            release 取 <code>theme.tar.gz</code>，版本没变就不下载。
            <br />
            主题代码在访客浏览器中执行，请只安装可信来源。
          </p>
        </div>
        <div>
          <Button size="sm" disabled={!!busy} onClick={() => picker.current?.click()}>
            <Upload /> {busy === "upload" ? "安装中…" : "上传主题包"}
          </Button>
          <input
            ref={picker}
            type="file"
            accept=".gz,.tgz,application/gzip"
            className="hidden"
            onChange={(e) => {
              const file = e.target.files?.[0]
              e.target.value = ""
              if (file) setPendingUpload(file)
            }}
          />
        </div>
      </Card>

      {/* items-start：有预览图和没有的卡片不该为了等高而留白 */}
      <div className="grid items-start gap-3 sm:grid-cols-2">
        {themes.map((theme) => (
          <Card key={theme.short} className="gap-4 p-5">
            {/* 主题包里可选的 preview.png，所以后端不用告诉前端有没有这张图：
                没有就是 404，图一直不显示。hidden 挂在 <a> 上而不是 <img> 上——
                隐藏的是整个链接，否则卡片里留着一个高度为 0 却照样吃 gap-4 的空
                链接。必须从 hidden 开始：带边框的 aspect-video 空盒子会在响应回
                来之前就画出来，闪一下再消失。
                缩略图被压到卡片那点宽度，比例不是 16:9 的还会被 object-cover
                裁掉边，所以图本身要能点开看原尺寸——就地开一个对话框，不跳走。 */}
            <button
              type="button"
              title="查看完整预览图"
              hidden
              className="cursor-zoom-in"
              onClick={() => setZoomed(theme)}
            >
              <img
                src={`/api/themes/${theme.short}/preview`}
                alt={`${theme.name} 预览图`}
                onLoad={(e) => { e.currentTarget.parentElement!.hidden = false }}
                className="aspect-video w-full rounded-md border object-cover object-top"
              />
            </button>
            <div className="flex items-start gap-3">
              <div className="min-w-0 flex-1">
                <div className="flex items-center gap-2">
                  <h3 className="font-medium">{theme.name}</h3>
                  {theme.selected && <Badge>当前</Badge>}
                  {theme.builtin && <Badge variant="secondary" className="font-normal">内置</Badge>}
                </div>
                <p className="mt-1 text-sm text-muted-foreground">{theme.description}</p>
              </div>
              <div className="flex shrink-0 items-center gap-1">
                <Button size="sm" variant={theme.selected ? "secondary" : "default"} disabled={theme.selected} onClick={() => select(theme.short)}>
                  {theme.selected ? "使用中" : "使用"}
                </Button>
                {updatable(theme) && (
                  <Button
                    size="icon"
                    variant="ghost"
                    title="从 GitHub 更新"
                    aria-label={`从 GitHub 更新 ${theme.name}`}
                    disabled={!!busy}
                    onClick={() => update(theme)}
                  >
                    <RefreshCw className={busy === `update:${theme.short}` ? "animate-spin" : ""} />
                  </Button>
                )}
                {/* The built-in theme is served from the binary and has no
                    directory to delete -- it is also the fallback everything
                    else lands on. */}
                {!theme.builtin && (
                  <Button
                    size="icon"
                    variant="ghost"
                    title="删除主题"
                    aria-label={`删除 ${theme.name}`}
                    disabled={!!busy}
                    onClick={() => setDoomed(theme)}
                  >
                    <Trash2 />
                  </Button>
                )}
              </div>
            </div>
            <p className="text-xs text-muted-foreground">
              {theme.author} · {theme.version}
              {theme.url && <> · <a className="hover:underline" href={theme.url} target="_blank" rel="noreferrer">源码</a></>}
            </p>
          </Card>
        ))}
        {/* Only on a successful empty answer: a hub always has the built-in
            default, so an empty list means the fetch failed, and saying
            "没有主题" then would be the silent failure again. */}
        {themes.length === 0 && <p className="text-sm text-muted-foreground">没有主题</p>}
      </div>

      {/* 原图，不是卡片上那张裁过的：宽度给到 4xl，高度让 80vh 兜住，
          object-contain 保证整张都在框里而不是被切一刀。 */}
      {zoomed && (
        <Dialog open onOpenChange={(open) => !open && setZoomed(null)}>
          <DialogContent className="sm:max-w-4xl">
            <DialogHeader>
              <DialogTitle>{zoomed.name} 预览图</DialogTitle>
              <DialogDescription>{zoomed.author} · {zoomed.version}</DialogDescription>
            </DialogHeader>
            <img
              src={`/api/themes/${zoomed.short}/preview`}
              alt={`${zoomed.name} 预览图`}
              className="max-h-[80vh] w-full rounded-md border object-contain"
            />
          </DialogContent>
        </Dialog>
      )}

      {pendingUpload && (
        <PasswordDialog
          title={`安装主题包「${pendingUpload.name}」？`}
          description="主题代码会在访客浏览器中执行，请确认来源可信并输入当前密码继续安装。"
          confirmLabel={busy === "upload" ? "安装中…" : "确认安装"}
          variant="default"
          busy={busy === "upload"}
          onClose={() => setPendingUpload(null)}
          onConfirm={(pw) => install(pendingUpload, pw)}
        />
      )}
      {pendingUpdate && (
        <ConfirmDialog
          title={`${pendingUpdate.downgrade ? "降级" : "升级"}主题「${pendingUpdate.theme.name}」？`}
          description={`${pendingUpdate.current} → ${pendingUpdate.version}。确认从 GitHub ${pendingUpdate.downgrade ? "降级" : "升级"}并替换当前主题？`}
          confirmLabel={
            busy === `update:${pendingUpdate.theme.short}`
              ? "更新中…"
              : pendingUpdate.downgrade
                ? "确认降级"
                : "确认升级"
          }
          variant={pendingUpdate.downgrade ? "destructive" : "default"}
          busy={busy === `update:${pendingUpdate.theme.short}`}
          onClose={() => !busy && setPendingUpdate(null)}
          onConfirm={confirmUpdate}
        />
      )}
      {doomed && (
        <ConfirmDialog
          title={`删除 ${doomed.name}？`}
          description={
            doomed.short === "default"
              ? "装上的这份会从磁盘上删掉，公开页回到 hub 内置的那份默认主题。"
              : doomed.selected
                ? "这是当前使用的主题，删除后公开页会回到内置的默认主题。"
                : "主题目录会从磁盘上删掉，重新上传主题包可以装回来。"
          }
          confirmLabel="删除"
          busy={!!busy}
          onClose={() => setDoomed(null)}
          onConfirm={() => remove(doomed)}
        />
      )}
    </div>
  )
}

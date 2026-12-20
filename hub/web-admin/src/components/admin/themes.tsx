// The theme page: upload, switch, update from GitHub, and configure themes
// that declare a `config` schema in their `theme.json`.
import { useEffect, useRef, useState } from "react"
import { RefreshCw, SlidersHorizontal, Trash2, Upload } from "lucide-react"
import { toast } from "sonner"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import { api, ApiError, apiWithRev, confirmation, upload } from "@/lib/api"
import {
  type ConfigField,
  configFields,
  configForm,
  configOverrides,
  configSections,
  configValues,
  fits,
} from "@/lib/themeConfig"

import { ConfirmDialog, Field, PasswordDialog } from "./shared"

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
  // theme.json 里声明的设置表单，原样透传，由 themeConfig 解析可绘制字段。
  config?: unknown
}

function ThemeConfigDialog({ theme, saved, rev, onClose }: {
  theme: Theme
  saved: Record<string, unknown>
  rev: string | null
  onClose: () => void
}) {
  const form = configForm(theme.config)
  const fields = form.filter((entry): entry is ConfigField => entry.type !== "title")
  const sections = configSections(form)
  const large = fields.length > 6
  const paged = large && sections.length > 1
  const [current, setCurrent] = useState(0)
  const [values, setValues] = useState(() => configValues(fields, saved))
  // Undeclared keys are preserved across ordinary saves; 「恢复默认」 clears
  // `base` too so stale publicly readable keys can be dropped cleanly.
  const [base, setBase] = useState(saved)
  const [currentRev, setCurrentRev] = useState(rev)
  const [saving, setSaving] = useState(false)

  const set = (key: string, value: unknown) => setValues((old) => ({ ...old, [key]: value }))
  const label = (field: ConfigField) => field.label || field.key
  const typed = (f: ConfigField) =>
    f.type !== "number" ? values[f.key] : values[f.key] === "" ? NaN : Number(values[f.key])
  const differs = (f: ConfigField) => typed(f) !== f.default

  async function save(e: React.FormEvent) {
    e.preventDefault()
    const invalid = fields.find((f) => f.type === "number" && !fits(f, typed(f)))
    if (invalid) {
      setCurrent(Math.max(0, sections.findIndex((s) => s.fields.includes(invalid))))
      const range =
        invalid.min !== undefined && invalid.max !== undefined ? `${invalid.min}–${invalid.max} 之间的`
        : invalid.min !== undefined ? `不小于 ${invalid.min} 的`
        : invalid.max !== undefined ? `不大于 ${invalid.max} 的` : ""
      toast.error(`「${label(invalid)}」要填${range}数字`)
      return
    }
    setSaving(true)
    try {
      const payload = configOverrides(
        fields,
        base,
        Object.fromEntries(fields.map((f) => [f.key, typed(f)])),
      )
      await apiWithRev<void>(`/themes/${theme.short}/config`, {
        method: "PUT",
        headers: currentRev ? { "X-Theme-Config-Revision": currentRev } : undefined,
        body: JSON.stringify(payload),
      })
      toast.success("主题设置已保存，公开页刷新后生效")
      onClose()
    } catch (err) {
      if (err instanceof ApiError && (err.status === 409 || err.status === 412)) {
        try {
          const fresh = await apiWithRev<Record<string, unknown>>(`/themes/${theme.short}/config`)
          const clean = fresh.data && typeof fresh.data === "object" && !Array.isArray(fresh.data) ? fresh.data : {}
          setBase(clean)
          setValues(configValues(fields, clean))
          setCurrentRev(fresh.rev)
          toast.warning("主题设置已在其他页面更新，已重新加载最新配置，请核对后再保存")
        } catch {
          toast.error("主题设置已在其他页面更新，请关闭弹窗并重新打开后再保存")
        }
      } else {
        toast.error((err as Error).message)
      }
    } finally {
      setSaving(false)
    }
  }

  function resetDefaults() {
    setBase({})
    setValues(configValues(fields, {}))
  }

  const renderField = (field: ConfigField) =>
    field.type === "boolean" ? (
      <div key={field.key} className="flex items-start justify-between gap-4 rounded-md border px-3 py-2.5">
        <div className="min-w-0">
          <div className="text-sm font-medium">{label(field)}</div>
          {field.help && <p className="mt-0.5 text-xs leading-relaxed text-muted-foreground">{field.help}</p>}
        </div>
        <Switch checked={Boolean(values[field.key])} onCheckedChange={(v) => set(field.key, v)} />
      </div>
    ) : (
      <Field
        key={field.key}
        label={label(field)}
        hint={field.help}
        className={large && field.type === "text" ? "sm:col-span-2" : ""}
      >
        {field.type === "text" ? (
          <textarea
            rows={4}
            className="w-full rounded-md border bg-transparent px-3 py-2 text-sm shadow-xs outline-none focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50"
            value={String(values[field.key] ?? "")}
            onChange={(e) => set(field.key, e.target.value)}
          />
        ) : field.type === "select" ? (
          <Select value={String(values[field.key] ?? "")} onValueChange={(v) => set(field.key, v)}>
            <SelectTrigger className="w-full"><SelectValue /></SelectTrigger>
            <SelectContent position="popper">
              {field.options!.map((o) => (
                <SelectItem key={o.value} value={o.value}>{o.label || o.value}</SelectItem>
              ))}
            </SelectContent>
          </Select>
        ) : field.type === "number" ? (
          <Input
            type="number"
            required
            step="any"
            min={field.min}
            max={field.max}
            value={String(values[field.key] ?? "")}
            onChange={(e) => set(field.key, e.target.value)}
          />
        ) : (
          <Input value={String(values[field.key] ?? "")} onChange={(e) => set(field.key, e.target.value)} />
        )}
      </Field>
    )

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent
        onOpenAutoFocus={(e) => e.preventDefault()}
        className={large ? "flex h-[min(46rem,calc(100dvh-2rem))] flex-col overflow-hidden sm:max-w-4xl" : "sm:max-w-lg"}
      >
        <DialogHeader>
          <DialogTitle>{theme.name} 设置</DialogTitle>
          <DialogDescription>保存到服务器，公开页刷新后对全部访客生效（请勿存放密钥或私密信息）。</DialogDescription>
        </DialogHeader>
        <form className="flex min-h-0 flex-1 flex-col gap-4" onSubmit={save}>
          <div className="flex min-h-0 flex-1 flex-col gap-4 sm:flex-row">
            {paged && (
              <nav className="-mx-1 flex shrink-0 gap-1 overflow-x-auto px-1 pb-1 sm:mx-0 sm:w-48 sm:flex-col sm:overflow-y-auto sm:px-0">
                {sections.map((section, index) => (
                  <button
                    key={index}
                    type="button"
                    aria-current={index === current}
                    onClick={() => setCurrent(index)}
                    className={`flex shrink-0 items-center gap-2 rounded-md px-3 py-1.5 text-left text-sm transition-colors ${
                      index === current ? "bg-muted font-medium" : "text-muted-foreground hover:bg-muted/60 hover:text-foreground"
                    }`}
                  >
                    <span className="whitespace-nowrap sm:whitespace-normal">{section.label}</span>
                    {section.fields.some(differs) && (
                      <span className="ml-auto size-1.5 shrink-0 rounded-full bg-primary" title="有改动" />
                    )}
                  </button>
                ))}
              </nav>
            )}
            <div className={`min-h-0 flex-1 ${large ? "overflow-y-auto pr-1 [scrollbar-gutter:stable]" : ""}`}>
              <div className={`grid items-start gap-4 ${large ? "sm:grid-cols-2" : ""}`}>
                {paged
                  ? sections[current].fields.map(renderField)
                  : form.map((entry, index) =>
                      entry.type === "title" ? (
                        <h3 key={`title-${index}`} className={`pt-2 text-sm font-semibold first:pt-0 ${large ? "sm:col-span-2" : ""}`}>
                          {entry.label}
                        </h3>
                      ) : (
                        renderField(entry)
                      ),
                    )}
              </div>
            </div>
          </div>
          <DialogFooter className="flex-row items-center justify-between gap-2 sm:justify-between">
            <Button type="button" variant="ghost" size="sm" onClick={resetDefaults} disabled={saving}>
              恢复默认
            </Button>
            <div className="flex gap-2">
              <Button type="button" variant="outline" onClick={onClose} disabled={saving}>取消</Button>
              <Button type="submit" disabled={saving}>{saving ? "保存中…" : "保存"}</Button>
            </div>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}

export function Themes() {
  const [themes, setThemes] = useState<Theme[] | null>(null)
  const [busy, setBusy] = useState("")
  const [doomed, setDoomed] = useState<Theme | null>(null)
  const [zoomed, setZoomed] = useState<Theme | null>(null)
  const [configuring, setConfiguring] = useState<{ theme: Theme; saved: Record<string, unknown>; rev: string | null } | null>(null)
  const [pendingUpload, setPendingUpload] = useState<File | null>(null)
  const [pendingUpdate, setPendingUpdate] = useState<{
    theme: Theme
    current: string
    version: string
    downgrade: boolean
  } | null>(null)
  const picker = useRef<HTMLInputElement>(null)
  const [themesErr, setThemesErr] = useState<string | null>(null)

  const loadThemes = () =>
    api<{ themes: Theme[] }>("/themes")
      .then((data) => {
        setThemes(data.themes)
        setThemesErr(null)
      })
      .catch((e: Error) => setThemesErr(e.message || "网络错误"))

  useEffect(() => { loadThemes() }, [])

  async function select(short: string) {
    try {
      await api("/settings", { method: "PUT", body: JSON.stringify({ theme: short }) })
      setThemes((old) => old?.map((theme) => ({ ...theme, selected: theme.short === short })) ?? old)
      toast.success("主题已切换")
    } catch (e) {
      toast.error((e as Error).message)
    }
  }

  async function openConfig(theme: Theme) {
    setBusy(`config:${theme.short}`)
    try {
      const { data, rev } = await apiWithRev<Record<string, unknown>>(`/themes/${theme.short}/config`)
      setConfiguring({ theme, saved: data && typeof data === "object" && !Array.isArray(data) ? data : {}, rev })
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setBusy("")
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
      loadThemes()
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
      loadThemes()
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
      loadThemes()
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
      <Card className="gap-4 p-5">
        <div>
          <h3 className="text-sm font-medium">安装主题</h3>
          <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
            上传主题作者发布的 <code>theme.tar.gz</code>，同名主题整体替换。支持 Monitor 生态主题（含 <code>theme.json</code> 的 <code>config</code> 声明）。
            <br />
            主题的 <code>url</code> 指向 GitHub 仓库时，卡片上的 <RefreshCw className="inline size-3" /> 从它最新的
            release 取 <code>theme.tar.gz</code>，版本没变就不下载。
            <br />
            主题代码在访客浏览器中执行，请只安装可信来源。<a className="underline" href="/?visitor=1" target="_blank" rel="noreferrer">访客预览</a>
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
                {configFields(theme.config).length > 0 && (
                  <Button
                    size="icon"
                    variant="ghost"
                    title="主题设置"
                    aria-label={`配置 ${theme.name}`}
                    disabled={!!busy}
                    onClick={() => openConfig(theme)}
                  >
                    <SlidersHorizontal />
                  </Button>
                )}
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
        {themes.length === 0 && <p className="text-sm text-muted-foreground">没有主题</p>}
      </div>

      {configuring && (
        <ThemeConfigDialog
          theme={configuring.theme}
          saved={configuring.saved}
          rev={configuring.rev}
          onClose={() => setConfiguring(null)}
        />
      )}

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

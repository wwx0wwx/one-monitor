// Notifications: channels, templates, the offline-nodes picker.
import { useEffect, useState } from "react"
import { ChevronRight, Eye, EyeOff, Send } from "lucide-react"
import { toast } from "sonner"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { api, type Node } from "@/lib/api"

import { Field } from "./shared"
import { SettingsStatus, useSettings } from "./settings"

export const TEXTAREA =
  "w-full min-w-0 rounded-md border border-input bg-transparent px-3 py-2 font-mono text-xs shadow-xs outline-none placeholder:text-muted-foreground focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50 dark:bg-input/30"

// One offline alert, filled in the way the hub fills a template: in a single pass,
// JSON-escaped for the webhook body. Previews only; nothing here is sent.
export const SAMPLE_NOTE: Record<string, string> = {
  event: "offline",
  node: "香港 · 甲商家",
  title: "🔴 香港 · 甲商家 离线",
  message: "最后上报 09-15 20:13 +08:00",
  time: "09-15 20:16 +08:00",
}

export const PLACEHOLDERS = "{{title}} {{message}} {{node}} {{event}} {{site}} {{time}}"

export function TemplatePreview({ template, site, json = false }: { template: string; site: string; json?: boolean }) {
  if (!template.trim()) return <p className="text-xs text-muted-foreground">留空保存即恢复默认模板</p>
  const values = { ...SAMPLE_NOTE, site }
  let out = template.replace(/\{\{(event|node|title|message|site|time)\}\}/g, (_, key: keyof typeof values) =>
    json ? JSON.stringify(values[key]).slice(1, -1) : values[key],
  )
  if (json) {
    try {
      out = JSON.stringify(JSON.parse(out), null, 2)
    } catch {
      return (
        <p className="rounded-md bg-destructive/10 px-3 py-2 text-xs text-destructive">
          代入后不是合法 JSON，保存会被拒绝。占位符要写在引号里，例如 "text": "{"{{title}}"}"
        </p>
      )
    }
  }
  return (
    <div className="space-y-1">
      <div className="text-xs text-muted-foreground">预览（以一条离线通知为例）</div>
      <pre className="overflow-x-auto rounded-md bg-muted/50 px-3 py-2 font-mono text-xs whitespace-pre-wrap break-all">{out}</pre>
    </div>
  )
}

// A channel's form, collapsed until needed. The summary carries whether the
// channel is configured, so the closed card still answers the common question.
export function ChannelCard({ title, configured, children }: { title: string; configured: boolean; children: React.ReactNode }) {
  return (
    <Card className="p-5">
      <details className="group">
        <summary className="flex cursor-pointer list-none items-center justify-between gap-3 rounded-md outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 [&::-webkit-details-marker]:hidden">
          <span className="flex items-center gap-2 text-sm font-medium">
            <ChevronRight className="size-4 text-muted-foreground transition-transform group-open:rotate-90" />
            {title}
          </span>
          <Badge variant={configured ? "secondary" : "outline"}>{configured ? "已配置" : "未配置"}</Badge>
        </summary>
        <div className="mt-4 space-y-4">{children}</div>
      </details>
    </Card>
  )
}

// Offline alerts are opt-in per server, so turning them on for a fleet needs one
// place rather than one dialog per server.
export function OfflineNodes({ nodes, refresh }: { nodes: Node[]; refresh: () => void }) {
  const [busy, setBusy] = useState(false)
  // Collapsed until asked for: at fleet scale the flat switch grid was the
  // tallest thing on the notification page.
  const [open, setOpen] = useState(false)

  const [retry, setRetry] = useState<{ failed: Node[]; on: boolean } | null>(null)
  async function apply(targets: Node[], on: boolean, again = false) {
    setBusy(true)
    const changed = targets.filter((n) => again || !!n.notify !== on)
    try {
      const results = await Promise.allSettled(changed.map((n) =>
        api(`/nodes/${n.id}`, { method: "PUT", body: JSON.stringify({ notify: on }) })))
      const failed = changed.filter((_, i) => results[i].status === "rejected")
      setRetry(failed.length ? { failed, on } : null)
      if (!failed.length) toast.success(`成功更新 ${changed.length} 台`)
    } finally {
      refresh()
      setBusy(false)
    }
  }

  const enabled = nodes.filter((n) => n.notify).length
  return (
    <Card className="gap-4 p-5">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0 basis-full sm:flex-1">
          <h3 className="text-sm font-medium">离线通知</h3>
          <p className="mt-1 text-xs text-muted-foreground">默认关闭。关闭后，已发出的离线告警仍会有恢复提醒。已打开 {enabled} / {nodes.length} 台</p>
        </div>
        <div className="flex flex-wrap gap-2">
          <Button size="sm" variant="ghost" onClick={() => setOpen((v) => !v)}>
            {open ? "收起列表" : "展开列表"}
          </Button>
          <Button size="sm" variant="secondary" disabled={busy || enabled === nodes.length} onClick={() => apply(nodes, true)}>全部打开</Button>
          <Button size="sm" variant="ghost" disabled={busy || enabled === 0} onClick={() => apply(nodes, false)}>全部关闭</Button>
        </div>
      </div>
      {retry && <div role="alert" className="break-all text-sm">
        未能{retry.on ? "打开" : "关闭"} {retry.failed.length} 台（其余已完成）· {retry.failed.map(n => n.name).join("、")}
        <Button size="sm" disabled={busy} onClick={() => apply(retry.failed, retry.on, true)}>仅重试失败项</Button>
      </div>}
      {open && nodes.length > 0 && (
        <div className="grid max-h-64 gap-x-6 gap-y-2 overflow-y-auto sm:grid-cols-2">
          {nodes.map((node) => (
            <label key={node.id} className="flex cursor-pointer items-center justify-between gap-3 text-sm">
              <span className="truncate">{node.name}</span>
              <Switch checked={!!node.notify} disabled={busy} onCheckedChange={(v) => apply([node], v)} />
            </label>
          ))}
        </div>
      )}
    </Card>
  )
}

type Stamp = [string, number] | null
type Delivery = {
  success: number; failed: number; dropped: number
  last_success: Stamp; last_failure: Stamp; pending: [string, boolean, number][]
}
function DeliveryStatus() {
  const [state, set] = useState<Delivery | null>()
  useEffect(() => {
    const load = () => api<Delivery>("/notify/status").then(set, () => set(null))
    void load()
    const timer = setInterval(load, 15000)
    return () => clearInterval(timer)
  }, [])
  const stamp = (value: Stamp) => value ? value[0] + " " + new Date(value[1] * 1000).toLocaleString() : "无"
  if (!state) return <p className="text-xs">{state === null ? "投递状态暂不可用" : "正在读取投递状态…"}</p>
  return <Card className="gap-2 p-5 text-sm">
    <h3 className="font-medium">本次启动后的投递（含测试，按渠道计）</h3>
    <p>成功 {state.success} · 最近成功 {stamp(state.last_success)}</p>
    <p>失败 {state.failed} · 最近失败 {stamp(state.last_failure)} · 未投递丢弃 {state.dropped}</p>
    <p className="text-xs text-muted-foreground">超过宽限期后恢复，1 小时内再次离线将防抖 30 分钟。每 30 秒检查一次，最终失败或丢弃后不会自动补发。</p>
    {state.pending.map(([name, flap, time]) => <p key={name}>{name} · {flap ? "防抖中" : "宽限期内"} · 预计 {new Date(time * 1000).toLocaleString()} 提醒</p>)}
  </Card>
}

export function Notify({ nodes, refresh }: { nodes: Node[]; refresh: () => void }) {
  const { s, err, reload, set, save } = useSettings()
  const [testing, setTesting] = useState(false)
  const [showWebhookUrl, setShowWebhookUrl] = useState(false)
  if (!s) return <SettingsStatus s={s} err={err} reload={reload} />
  const text = (k: string) => String(s[k] ?? "")
  const telegramConfigured = !!s.notify_telegram_token_set && text("notify_telegram_chat") !== ""
  const webhookConfigured = !!s.notify_webhook_url_set
  const anyChannel = telegramConfigured || webhookConfigured
  // A credential is sent only when something was typed: the field starts empty
  // because the hub never returns the stored value.
  const typed = (...keys: string[]) =>
    Object.fromEntries(keys.filter((k) => typeof s[k] === "string" && s[k] !== "").map((k) => [k, text(k)]))
  const secretHint = (k: string) => (s[`${k}_set`] ? "已设置，留空不变" : "未设置")

  async function test() {
    setTesting(true)
    try {
      const { sent } = await api<{ sent: string[] }>("/notify/test", { method: "POST" })
      toast.success(`测试通知已发送：${sent.join("、")}`)
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setTesting(false)
    }
  }

  return (
    <div className="space-y-4">
      <Card className="gap-4 p-5">
        <div className="flex flex-wrap items-start justify-between gap-3">
          <div className="min-w-0 basis-full sm:flex-1">
            <h3 className="text-sm font-medium">通知渠道</h3>
            <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
              Telegram 和 Webhook 配了哪个就发哪个，也可以同时用。服务器掉线通知在下方按服务器打开；流量和到期提醒对填了额度、到期日的服务器生效。
            </p>
          </div>
          <Button
            size="sm"
            variant="secondary"
            disabled={testing || !anyChannel}
            title={anyChannel ? undefined : "请先配置并保存至少一个通知渠道"}
            onClick={test}
          >
            <Send /> {testing ? "发送中…" : "发送测试"}
          </Button>
        </div>
      </Card>

      <ChannelCard title="Telegram" configured={telegramConfigured}>
        <div className="grid gap-4 sm:grid-cols-2">
          <Field label="Bot Token" hint={secretHint("notify_telegram_token")}>
            <Input
              type="password"
              autoComplete="off"
              placeholder={s.notify_telegram_token_set ? "••••••••" : "123456:ABC-DEF…"}
              value={text("notify_telegram_token")}
              onChange={(e) => set("notify_telegram_token", e.target.value)}
            />
          </Field>
          <Field label="Chat ID" hint="数字 ID，群组是负数；公开频道可填 @频道名">
            <Input value={text("notify_telegram_chat")} onChange={(e) => set("notify_telegram_chat", e.target.value)} placeholder="-1001234567890" />
          </Field>
        </div>
        <Field label="消息模板" hint={`纯文本。占位符 ${PLACEHOLDERS}`}>
          <textarea rows={3} className={TEXTAREA} value={text("notify_telegram_text")} onChange={(e) => set("notify_telegram_text", e.target.value)} />
        </Field>
        <TemplatePreview template={text("notify_telegram_text")} site={text("site_name") || "Monitor"} />
        <div className="flex gap-2">
          <Button
            size="sm"
            onClick={() =>
              save({
                notify_telegram_chat: text("notify_telegram_chat"),
                notify_telegram_text: text("notify_telegram_text"),
                ...typed("notify_telegram_token"),
              })
            }
          >
            保存 Telegram
          </Button>
          {s.notify_telegram_token_set && (
            <Button size="sm" variant="ghost" onClick={() => save({ notify_telegram_token: "", notify_telegram_chat: "" })}>
              清除
            </Button>
          )}
        </div>
      </ChannelCard>

      <ChannelCard title="Webhook" configured={webhookConfigured}>
        <Field label="URL" hint={secretHint("notify_webhook_url")}>
          <div className="flex gap-2">
            <Input
              type={showWebhookUrl ? "text" : "password"}
              autoComplete="off"
              placeholder={s.notify_webhook_url_set ? "••••••••" : "https://…"}
              value={text("notify_webhook_url")}
              onChange={(e) => set("notify_webhook_url", e.target.value)}
            />
            <Button
              type="button"
              size="icon"
              variant="outline"
              onClick={() => setShowWebhookUrl((v) => !v)}
              title={showWebhookUrl ? "隐藏 URL" : "显示 URL"}
              aria-label={showWebhookUrl ? "隐藏 Webhook URL" : "显示 Webhook URL"}
            >
              {showWebhookUrl ? <EyeOff className="size-4" /> : <Eye className="size-4" />}
            </Button>
          </div>
        </Field>
        <Field label="请求头" hint={`可选，一行一个。${s.notify_webhook_headers_set ? "已设置，留空不变" : ""}`}>
          <textarea
            rows={2}
            className={TEXTAREA}
            placeholder={s.notify_webhook_headers_set ? "••••••••" : "Authorization: Bearer xxx"}
            value={text("notify_webhook_headers")}
            onChange={(e) => set("notify_webhook_headers", e.target.value)}
          />
        </Field>
        <Field label="请求体" hint={`以 POST 发送，Content-Type 为 application/json。占位符 ${PLACEHOLDERS}，须写在引号内`}>
          <textarea rows={4} className={TEXTAREA} value={text("notify_webhook_body")} onChange={(e) => set("notify_webhook_body", e.target.value)} />
        </Field>
        <TemplatePreview template={text("notify_webhook_body")} site={text("site_name") || "Monitor"} json />
        <div className="flex gap-2">
          <Button
            size="sm"
            onClick={() => save({ notify_webhook_body: text("notify_webhook_body"), ...typed("notify_webhook_url", "notify_webhook_headers") })}
          >
            保存 Webhook
          </Button>
          {s.notify_webhook_headers_set && (
            <Button size="sm" variant="ghost" onClick={() => save({ notify_webhook_headers: "" })}>
              清除请求头
            </Button>
          )}
          {s.notify_webhook_url_set && (
            <Button size="sm" variant="ghost" onClick={() => save({ notify_webhook_url: "", notify_webhook_headers: "" })}>
              清除
            </Button>
          )}
        </div>
      </ChannelCard>

      <DeliveryStatus />
      <OfflineNodes nodes={nodes} refresh={refresh} />

      <Card className="gap-4 p-5">
        <h3 className="text-sm font-medium">事件</h3>
        <div className="grid gap-4 sm:grid-cols-3">
          <Field label="离线宽限期（分钟）" hint="断开超过这么久才算离线，1–30">
            <Input type="number" min={1} max={30} value={text("notify_grace")} onChange={(e) => set("notify_grace", e.target.value)} />
          </Field>
          <Field label="流量提醒（%）" hint="本期用量达到该比例和 100% 时各提醒一次，0 关闭">
            <Input type="number" min={0} max={100} value={text("notify_traffic")} onChange={(e) => set("notify_traffic", e.target.value)} />
          </Field>
          <Field label="到期提醒（天）" hint="每天 09:00 起按 Hub 时区汇总，稍后新增或日期变化会补充提醒，自动续期时也提醒，0 关闭">
            <Input type="number" min={0} max={365} value={text("notify_expiry")} onChange={(e) => set("notify_expiry", e.target.value)} />
          </Field>
        </div>
        <div className="flex items-center gap-2 text-sm">
          <Switch aria-labelledby="notify-login-label" checked={s.notify_login !== "off"} onCheckedChange={(v) => set("notify_login", v ? "on" : "off")} />
          <span id="notify-login-label">登录后台时提醒</span>
        </div>
        <div>
          <Button
            size="sm"
            onClick={() =>
              save({
                notify_grace: text("notify_grace"),
                notify_traffic: text("notify_traffic"),
                notify_expiry: text("notify_expiry"),
                notify_login: s.notify_login === "off" ? "off" : "on",
              })
            }
          >
            保存事件设置
          </Button>
        </div>
      </Card>
    </div>
  )
}

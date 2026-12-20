// The site settings page, and the hook every settings reader shares.
import { useEffect, useState } from "react"
import { RefreshCw } from "lucide-react"
import { toast } from "sonner"

import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import { api, changes } from "@/lib/api"
import { bytes } from "@/lib/format"

import { ConfirmDialog, Field } from "./shared"

export type Settings = Record<string, string | boolean>

// Two pages write settings, and each loads only what it displays.
export function useSettings() {
  const [s, setS] = useState<Settings | null>(null)
  const [saved, setSaved] = useState<Settings | null>(null)
  // A failed load used to leave `s` null forever and the page silently blank;
  // the error plus a retry keep the operator in the loop instead.
  const [err, setErr] = useState<string | null>(null)
  const [reload, setReload] = useState(0)
  useEffect(() => {
    api<Settings>("/settings")
      .then((d) => { setS(d); setSaved(d); setErr(null) })
      .catch((e: Error) => setErr(e.message || "网络错误"))
  }, [reload])
  return {
    s,
    saved,
    err,
    reload: () => setReload((n) => n + 1),
    // The `*_set` flags come back as booleans while every other key is a
    // string; `totp_set` is written with the raw value, so both kinds pass.
    set: (k: string, v: string | boolean) => setS((old) => ({ ...(old ?? {}), [k]: v })),
    save: async (patch: Record<string, string>): Promise<boolean> => {
      const delta = changes(saved ?? {}, patch)
      if (!Object.keys(delta).length) {
        toast.info("没有改动")
        return true
      }
      let written = false
      try {
        await api("/settings", {
          method: "PUT", body: JSON.stringify(delta),
          headers: saved?.settings_revision ? { "X-Settings-Revision": String(saved.settings_revision) } : undefined,
        })
        written = true
        if ("site_name" in delta || "admin_password" in delta) window.dispatchEvent(new Event("site-saved"))
        toast.success(delta.public_page === "on" ? "已保存，状态页已公开" : "已保存")
        // Only the saved keys and the `*_set` flags are taken from the hub: a
        // credential comes back as a flag, so the typed value must not linger,
        // while another card's unsaved edits on the same page must survive.
        const fresh = await api<Settings>("/settings")
        setSaved(fresh)
        setS((old) => {
          const next = { ...fresh }
          for (const [key,value] of Object.entries(old ?? {})) {
            if (value !== saved?.[key] && !(key in delta) && !key.endsWith("_set")
              && !["geoip_updated", "geoip_size", "settings_revision"].includes(key)) next[key] = value
          }
          return next
        })
        return true
      } catch (e) {
        if (written) {
          toast.warning("已写入，重新读取失败。请刷新页面核对后再编辑。")
          setS(null)
          setErr("设置已保存，重新读取失败")
          return true
        }
        toast.error((e as Error).message)
        // Not rethrown: the caller decides via the return value what to do
        // (keep a typed password on screen), and the callers that ignore it
        // stay compatible.
        return false
      }
    },
  }
}

export const GEOIP_PROVIDERS: Record<string, string> = {
  ipinfo: "ipinfo.io（在线，无需数据库）",
  dbip: "db-ip LITE（本地库，无需注册）",
  maxmind: "MaxMind GeoLite2（本地库，需账号）",
}

/**
 * What a page that reads the settings shows until they have arrived, and if
 * they have not. Not a silent null: a blank page says nothing. The loading
 * line owns the wait, the error branch keeps the retry one click away instead
 * of one reload away. Every page that reads the settings shows it -- for a
 * while only this one did, and a failed load left the others blank.
 */
export function SettingsStatus({ s, err, reload }: { s: Settings | null; err: string | null; reload: () => void }) {
  if (s) return null
  return err ? (
    <div className="space-y-3 text-center text-sm">
      <p role="alert" className="text-destructive">加载设置失败：{err}</p>
      <Button size="sm" variant="outline" onClick={reload}>
        <RefreshCw /> 重试
      </Button>
    </div>
  ) : (
    <p className="text-sm text-muted-foreground">加载中…</p>
  )
}

export function SettingsTab() {
  const { s, saved, err, reload, set, save } = useSettings()
  const [updating, setUpdating] = useState(false)
  const [confirmRecalc, setConfirmRecalc] = useState(false)
  if (!s) return <SettingsStatus s={s} err={err} reload={reload} />
  const provider = String(s.geoip_provider ?? "ipinfo")
  const savedProvider = String(saved?.geoip_provider ?? "ipinfo")
  const providerDirty = provider !== savedProvider
  const sitePatch = {
    site_name: String(s.site_name ?? ""),
    site_description: String(s.site_description ?? ""),
    github_proxy: String(s.github_proxy ?? ""),
    billing_public: s.billing_public === "on" ? "on" : "off",
    public_page: s.public_page === "off" ? "off" : "on",
    auto_join_ping: s.auto_join_ping === "on" ? "on" : "off",
    cf_connecting_ip: s.cf_connecting_ip === "on" ? "on" : "off",
    // Was missing from this call before: the switch above edited
    // local state only, and a reload quietly showed the unsaved
    // value as if it were the hub's.
    trust_private_xff: s.trust_private_xff === "on" ? "on" : "off",
    trusted_proxies: String(s.trusted_proxies ?? ""),
  }
  const siteDirty = Object.keys(changes(saved ?? {}, sitePatch)).length > 0

  async function recalculate() {
    setUpdating(true)
    try {
      const r = await api<{ found: number; missed: number }>("/geoip/recalculate", { method: "POST" })
      toast.success("已定位 " + r.found + " 台，未命中 " + r.missed + " 台")
      setConfirmRecalc(false)
    } catch (e) { toast.error((e as Error).message) } finally { setUpdating(false) }
  }

  async function updateGeoip() {
    setUpdating(true)
    try {
      const r = await api<{ provider: string; size: number }>("/geoip/update", { method: "POST" })
      toast.success(`${GEOIP_PROVIDERS[r.provider] ?? r.provider} 数据库已更新（${bytes(r.size)}）`)
      // The update time beside the button is part of what /settings reports.
      const fresh = await api<Settings>("/settings")
      set("geoip_updated", String(fresh.geoip_updated ?? ""))
      set("geoip_size", String(fresh.geoip_size ?? ""))
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setUpdating(false)
    }
  }

  return (
    <div className="space-y-4">
      <Card className="gap-5 p-5">
        <div className="space-y-4">
          <h3 className="text-sm font-medium">站点信息</h3>
          <div className="grid gap-4 sm:grid-cols-2">
            <Field label="站点名称">
              <Input value={String(s.site_name ?? "")} onChange={(e) => set("site_name", e.target.value)} placeholder="Monitor" />
            </Field>
            <Field label="GitHub 代理" hint="留空直连。仅在 hub 自己拉不到 GitHub Release 时填。这个地址返回的字节会被安装到每一台服务器上，只填信得过的镜像">
              <Input
                value={String(s.github_proxy ?? "")}
                onChange={(e) => set("github_proxy", e.target.value)}
                placeholder="https://ghfast.top"
              />
            </Field>
          </div>
          <Field label="站点描述" hint="公开页标题下方展示，并写入页面 meta description">
            <Input
              value={String(s.site_description ?? "")}
              onChange={(e) => set("site_description", e.target.value)}
              placeholder="一句话介绍这个状态页"
            />
          </Field>
        </div>

        <div className="space-y-3 border-t pt-4">
          <h3 className="text-sm font-medium">公开与隐私</h3>
          {/* 不是 <label>：点文字不该切换开关，只有开关自己可点。
              aria-labelledby 保住读屏软件那边的关联。 */}
          <div className="flex items-center gap-2 text-sm">
            <Switch
              aria-labelledby="public-page-label"
              checked={s.public_page !== "off"}
              onCheckedChange={(v) => set("public_page", v ? "on" : "off")}
            />
            <span id="public-page-label">开放公开状态页，关闭后所有页面需登录</span>
          </div>
          <div className="flex items-center gap-2 text-sm">
            <Switch aria-labelledby="billing-label" checked={s.billing_public === "on"} onCheckedChange={(v) => set("billing_public", v ? "on" : "off")} />
            <span id="billing-label">公开账单数据（价格、币种、周期、到期日）。开启后访客可通过接口读取，即使主题隐藏价格。</span>
          </div>
          <div className="flex items-center gap-2 text-sm">
            <Switch
              aria-labelledby="auto-ping-label"
              checked={s.auto_join_ping === "on"}
              onCheckedChange={(v) => set("auto_join_ping", v ? "on" : "off")}
            />
            <span id="auto-ping-label">新添加的服务器自动加入全部延迟检测任务</span>
          </div>
        </div>

        <div className="space-y-3 border-t pt-4">
          <h3 className="text-sm font-medium">反向代理与真实 IP</h3>
          <div className="flex items-center gap-2 text-sm">
            <Switch
              aria-labelledby="cf-ip-label"
              checked={s.cf_connecting_ip === "on"}
              onCheckedChange={(v) => set("cf_connecting_ip", v ? "on" : "off")}
            />
            <span id="cf-ip-label">
              域名经 Cloudflare 橙云代理时，按 CF-Connecting-IP 识别服务器真实 IP
            </span>
          </div>
          <div className="flex items-center gap-2 text-sm">
            <Switch
              aria-labelledby="private-xff-label"
              checked={s.trust_private_xff === "on"}
              onCheckedChange={(v) => set("trust_private_xff", v ? "on" : "off")}
            />
            <span id="private-xff-label">
              反代与 hub 之间经过内网时按 X-Forwarded-For 识别来源。默认关闭：反代在本机时不需要；Docker 等容器部署、反代不在同一台机器时需要打开
            </span>
          </div>
          <Field
            label="信任的代理地址"
            hint="逗号分隔的 IP 或网段（如 172.18.0.4, 10.0.0.0/24）。列出的地址发来的 X-Forwarded-For 会被信任，比上面的内网开关更收紧；留空则只按上面两项判断"
          >
            <Input
              value={String(s.trusted_proxies ?? "")}
              onChange={(e) => set("trusted_proxies", e.target.value)}
              placeholder="172.18.0.4, 10.0.0.0/24"
            />
          </Field>
        </div>

        <div className="flex flex-wrap items-center gap-3 border-t pt-4">
          <Button size="sm" disabled={!siteDirty} onClick={() => save(sitePatch)}>
            保存站点设置
          </Button>
          {siteDirty && (
            <span className="text-xs text-amber-600 dark:text-amber-400">有未保存的改动</span>
          )}
        </div>
      </Card>

      <Card className="gap-4 p-5">
        <div>
          <h3 className="text-sm font-medium">地理位置识别</h3>
          <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
            从服务器连接地址识别国家/地区，显示在状态页名称旁。本地库在 hub 上查询，不外发请求。
          </p>
        </div>
        <div className="grid gap-4 sm:grid-cols-2">
          <Field label="数据来源">
            <Select value={provider} onValueChange={(v) => set("geoip_provider", v)}>
              <SelectTrigger className="w-full"><SelectValue /></SelectTrigger>
              <SelectContent>
                {Object.entries(GEOIP_PROVIDERS).map(([k, v]) => (
                  <SelectItem key={k} value={k}>{v}</SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Field>
          {provider === "maxmind" && (
            <Field label="账户 ID" hint="MaxMind 免费账号的 Account ID">
              <Input value={String(s.geoip_account_id ?? "")} onChange={(e) => set("geoip_account_id", e.target.value)} inputMode="numeric" />
            </Field>
          )}
        </div>
        {provider === "maxmind" && (
          <Field label="License Key" hint={s.geoip_license_key_set ? "已设置，留空不变" : "MaxMind 账号里 Manage License Keys 生成"}>
            <Input
              type="password"
              value={String(s.geoip_license_key ?? "")}
              placeholder={s.geoip_license_key_set ? "••••••••" : ""}
              onChange={(e) => set("geoip_license_key", e.target.value)}
            />
          </Field>
        )}
        <div>
          <Button
            size="sm"
            onClick={() => {
              const patch: Record<string, string> = {
                geoip_provider: provider,
                ...(provider === "maxmind" ? { geoip_account_id: String(s.geoip_account_id ?? "") } : {}),
              }
              if (provider === "maxmind" && typeof s.geoip_license_key === "string" && s.geoip_license_key) {
                patch.geoip_license_key = s.geoip_license_key
              }
              save(patch)
            }}
          >
            保存识别设置
          </Button>
        </div>
        {provider !== "ipinfo" && (
          <div className="flex flex-wrap items-center gap-3 border-t pt-4">
            <Button size="sm" variant="secondary" disabled={updating || providerDirty} onClick={updateGeoip}>
              <RefreshCw className={updating ? "animate-spin" : ""} /> {updating ? "更新中…" : "更新数据库"}
            </Button>
            <Button size="sm" variant="secondary" disabled={updating || providerDirty || !s.geoip_updated} onClick={() => setConfirmRecalc(true)}>重算现有节点</Button>
            <p className="w-full text-xs text-muted-foreground">更换来源或更新数据库后，现有国家标记保持不变，点击重算才会刷新。旧版未标注来源的地理库需要重新下载。</p>
            {providerDirty ? (
              <span className="text-xs text-amber-600 dark:text-amber-400">
                请先点击上方「保存识别设置」，再下载更新本地数据库
              </span>
            ) : s.geoip_updated ? (
              <span className="text-xs text-muted-foreground">
                当前数据库 {GEOIP_PROVIDERS[provider]} · {bytes(Number(s.geoip_size))}，更新于 {new Date(Number(s.geoip_updated) * 1000).toLocaleString()}
              </span>
            ) : (
              <span className="text-xs text-muted-foreground">还没有本地数据库，点更新下载</span>
            )}
          </div>
        )}
      </Card>
      {confirmRecalc && (
        <ConfirmDialog
          title="重算现有节点的国家标记？"
          description="按当前本地地理库重算所有已知 IP 的国家，未命中的旧标记会清除。"
          confirmLabel={updating ? "重算中…" : "确认重算"}
          variant="default"
          busy={updating}
          onClose={() => !updating && setConfirmRecalc(false)}
          onConfirm={recalculate}
        />
      )}
    </div>
  )
}

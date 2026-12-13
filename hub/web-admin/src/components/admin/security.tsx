// Sign-in sessions, the password, the recovery password, TOTP.
import { useEffect, useState } from "react"
import { Copy, Trash2 } from "lucide-react"
import { toast } from "sonner"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { confirmation, api } from "@/lib/api"
import QRCode from "qrcode"

import { ConfirmDialog, Field, PasswordDialog, copy } from "./shared"
import { SettingsStatus, useSettings, type Settings } from "./settings"

export type Session = { id: string; current: boolean; created_at: number; ip: string }

// 24-hour Chinese: every server's journal and the hub's own logs use it, so an
// am/pm stamp reads as wrong at a glance here.
const sessionTime = new Intl.DateTimeFormat("zh-CN", {
  month: "2-digit",
  day: "2-digit",
  hour: "2-digit",
  minute: "2-digit",
  second: "2-digit",
  hourCycle: "h23",
})

export function Sessions({ reloadKey = 0 }: { reloadKey?: number }) {
  const [rows, setRows] = useState<Session[] | null>(null)
  const [err, setErr] = useState<string | null>(null)
  const [busy, setBusy] = useState("")
  // Deleting a session is the one action here that reaches another device, so
  // it confirms first, like deleting a server or a monitor elsewhere.
  const [doomed, setDoomed] = useState<Session | null>(null)

  // The row area answers with one of three states -- loading, error with a
  // retry, the rows -- instead of sitting silently on null.
  const load = () =>
    api<Session[]>("/sessions")
      .then((d) => { setRows(d); setErr(null) })
      .catch((e: Error) => {
        toast.error(e.message)
        setErr(e.message || "网络错误")
      })
  useEffect(() => { load() }, [reloadKey])

  async function remove() {
    if (!doomed) return
    setBusy(doomed.id)
    try {
      await api(`/sessions/${doomed.id}`, { method: "DELETE" })
      toast.success("已删除会话")
      setDoomed(null)
      load()
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setBusy("")
    }
  }

  return (
    <>
      <Card className="gap-4 p-5">
        <div>
          <h3 className="text-sm font-medium">登录会话</h3>
          <p className="mt-1 text-xs text-muted-foreground">
            每次登录一条，14 天后过期。删除后该设备下一次请求就被登出。
          </p>
        </div>
        {rows === null ? (
          err ? (
            <div className="flex flex-wrap items-center gap-3 text-sm">
              <span role="alert" className="text-destructive">加载失败：{err}</span>
              <Button size="sm" variant="outline" onClick={load}>重试</Button>
            </div>
          ) : (
            <p className="text-sm text-muted-foreground">加载中…</p>
          )
        ) : (
          <div className="divide-y">
            {rows.map((s) => (
              <div key={s.id} className="flex items-center justify-between gap-3 py-2.5 first:pt-0 last:pb-0">
                <div className="flex min-w-0 flex-wrap items-center gap-2 text-sm">
                  <span className="tnum">{sessionTime.format(new Date(s.created_at * 1000))}</span>
                  {/* Where the sign-in came from; empty when no address survived the
                      proxies in front of the hub. */}
                  <span className="tnum text-muted-foreground">{s.ip || "—"}</span>
                  {s.current && <Badge variant="secondary">当前设备</Badge>}
                </div>
                {/* 当前会话没有删除按钮：右上角的退出登录做的就是这件事，而在这里删
                    只会让已经渲染好的面板以为自己还登着。 */}
                {!s.current && (
                  <Button
                    size="icon"
                    variant="ghost"
                    disabled={!!busy}
                    title="删除此登录会话"
                    aria-label="删除此登录会话"
                    onClick={() => setDoomed(s)}
                  >
                    <Trash2 />
                  </Button>
                )}
              </div>
            ))}
          </div>
        )}
      </Card>
      {doomed && (
        <ConfirmDialog
          title="删除此登录会话？"
          description={`该设备（${doomed.ip || "来源未知"}，${sessionTime.format(new Date(doomed.created_at * 1000))} 登录）下一次请求就会被登出。`}
          confirmLabel="删除会话"
          busy={!!busy}
          onClose={() => setDoomed(null)}
          onConfirm={remove}
        />
      )}
    </>
  )
}

export function Security({ siteName }: { siteName: string }) {
  const { s, err, reload, set, save } = useSettings()
  const [sessionsTick, setSessionsTick] = useState(0)
  const [currentPassword, setCurrentPassword] = useState("")
  const [password, setPassword] = useState("")
  const [recoveryCurrentPassword, setRecoveryCurrentPassword] = useState("")
  const [recovery, setRecovery] = useState("")
  // The TOTP binding flow: begin returns a secret the operator scans or
  // pastes into an authenticator app; confirm proves the app holds the same
  // secret with one live code and the operator's current password.
  const [binding, setBinding] = useState<{ secret: string } | null>(null)
  const [totpPassword, setTotpPassword] = useState("")
  const [code, setCode] = useState("")
  const [busy, setBusy] = useState(false)
  const [confirmOff, setConfirmOff] = useState(false)
  // Clearing the recovery password ends the one sign-in route that skips the
  // code; that earns a password-confirmed dialog, like turning TOTP off does.
  const [confirmClear, setConfirmClear] = useState(false)
  // The QR of the otpauth:// URI, rendered locally: no third-party image
  // service learns the secret, and dark mode needs the white pad anyway.
  const [qr, setQr] = useState("")
  useEffect(() => {
    if (!binding) return
    const issuer = siteName || "Monitor"
    const uri =
      `otpauth://totp/${encodeURIComponent(issuer)}:admin` +
      `?secret=${binding.secret}&issuer=${encodeURIComponent(issuer)}&algorithm=SHA1&digits=6&period=30`
    let live = true
    QRCode.toDataURL(uri, { margin: 1, width: 180 })
      .then((url) => { if (live) setQr(url) })
      .catch(() => { if (live) setQr("") })
    return () => { live = false }
  }, [binding, siteName])
  // The sessions list does not depend on the settings: it stays on the page
  // while they load, and when they fail to.
  if (!s) {
    return (
      <>
        <Sessions reloadKey={sessionsTick} />
        <SettingsStatus s={s} err={err} reload={reload} />
      </>
    )
  }

  async function beginTotp() {
    setBusy(true)
    try {
      const r = await api<{ secret: string }>("/auth/totp")
      setQr("")
      setBinding(r)
      setCode("")
      setTotpPassword("")
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setBusy(false)
    }
  }

  async function confirmTotp() {
    if (!binding) return
    setBusy(true)
    try {
      await api("/auth/totp", {
        method: "PUT",
        body: JSON.stringify({ secret: binding.secret, code, current_password: totpPassword }),
      })
      toast.success("两步验证已开启")
      setBinding(null)
      setTotpPassword("")
      // The flag drives the sign-in page's code field; re-read rather than
      // guess, same as every credential flag here. Stored as the boolean the
      // hub sends -- the comparisons below and the nodes banner rely on it.
      const fresh = await api<Settings>("/settings")
      set("totp_set", fresh.totp_set)
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setBusy(false)
    }
  }

  async function disableTotp(currentPw: string) {
    setBusy(true)
    try {
      await api("/auth/totp", { method: "DELETE", headers: await confirmation("disable-totp", currentPw) })
      toast.success("两步验证已关闭")
      set("totp_set", false)
      setConfirmOff(false)
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setBusy(false)
    }
  }

  async function clearRecovery(currentPw: string) {
    setBusy(true)
    // save() reports rather than throws; the dialog stays open on failure so
    // the retry is the button again, not a re-read of the card above.
    const ok = await save({ current_password: currentPw, emergency_password: "" })
    setBusy(false)
    if (ok) setConfirmClear(false)
  }

  const totpOn = s.totp_set === true

  return (
    <div className="space-y-4">
      <Sessions reloadKey={sessionsTick} />

      <Card className="gap-4 p-5">
        <div>
          <h3 className="text-sm font-medium">两步验证（TOTP）</h3>
          <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
            开启后登录需要密码加谷歌验证器等 App 的 6 位验证码。应急密码是不走验证码的后备入口，仅作找回用。
          </p>
        </div>
        {totpOn && !binding && (
          <p className="flex items-center gap-2 text-sm">
            <Badge>已开启</Badge>
            <span className="text-muted-foreground">登录时需要验证码</span>
          </p>
        )}
        {binding ? (
          <div className="space-y-4">
            {/* Both channels: the QR for a phone camera, the bare secret for
                an app that takes one input field. The URI is derived here
                from the site's own name, so the issuer an authenticator shows
                is the name the operator chose. */}
            <div className="flex flex-wrap items-center gap-4">
              {binding && qr ? (
                // A white pad whatever the theme: a QR is dark modules on
                // light ground or it does not scan.
                <div className="rounded-md border p-2">
                  <img src={qr} alt="两步验证二维码" width={180} height={180} />
                </div>
              ) : (
                <div className="grid h-[196px] w-[196px] place-items-center rounded-md border text-xs text-muted-foreground">
                  二维码生成中…
                </div>
              )}
              <p className="max-w-64 text-xs leading-relaxed text-muted-foreground">
                用验证器 App 扫码即可添加；无法扫码时用下方密钥手动输入。
              </p>
            </div>
            <Field
              label="验证器密钥"
              hint="在验证器 App 里选「手动输入密钥」，粘贴这串字符"
            >
              <div className="flex gap-2">
                <code className="min-w-0 flex-1 truncate rounded-md border bg-muted/40 px-3 py-2 font-mono text-xs select-all">
                  {binding.secret}
                </code>
                <Button size="sm" variant="outline" aria-label="复制密钥" onClick={() => copy(binding.secret)}>
                  <Copy className="size-4" />
                </Button>
              </div>
            </Field>
            <div className="grid gap-4 sm:grid-cols-2">
              <Field label="当前密码">
                <Input
                  type="password"
                  autoComplete="current-password"
                  value={totpPassword}
                  onChange={(e) => setTotpPassword(e.target.value)}
                />
              </Field>
              <Field label="输入 App 显示的 6 位验证码">
                <Input
                  inputMode="numeric"
                  placeholder="000000"
                  value={code}
                  onChange={(e) => setCode(e.target.value.replace(/\D/g, "").slice(0, 6))}
                  className="font-mono"
                />
              </Field>
            </div>
            <div className="flex gap-2">
              <Button size="sm" disabled={busy || !totpPassword || code.length !== 6} onClick={confirmTotp}>
                确认开启
              </Button>
              <Button size="sm" variant="ghost" onClick={() => { setBinding(null); setTotpPassword("") }}>取消</Button>
            </div>
          </div>
        ) : (
          <div className="flex flex-wrap gap-2">
            {totpOn ? (
              <Button size="sm" variant="destructive" disabled={busy} onClick={() => setConfirmOff(true)}>
                关闭两步验证
              </Button>
            ) : (
              <Button size="sm" disabled={busy} onClick={beginTotp}>
                开启两步验证
              </Button>
            )}
          </div>
        )}
      </Card>

      <Card className="gap-4 p-5">
        <div>
          <h3 className="text-sm font-medium">密码</h3>
          <p className="mt-1 text-xs text-muted-foreground">
            登录的主密码。修改后其它设备登录立即失效，已设置的应急密码也会一并清除，当前设备不受影响。
          </p>
        </div>
        <div className="grid gap-4 sm:grid-cols-2">
          <Field label="当前密码">
            <Input
              type="password"
              value={currentPassword}
              onChange={(e) => setCurrentPassword(e.target.value)}
              autoComplete="current-password"
            />
          </Field>
          <Field label="新密码" hint="至少 12 位">
            <Input
              type="password"
              value={password}
              onChange={(e) => setPassword(e.target.value)}
              autoComplete="new-password"
            />
          </Field>
        </div>
        <div>
          <Button
            size="sm"
            disabled={!currentPassword || password.length < 12}
            onClick={() =>
              // Cleared only on success: a failed save used to wipe the field,
              // and retyping a 12-character password to retry is its own
              // punishment.
              save({ current_password: currentPassword, admin_password: password }).then((ok) => {
                if (ok) {
                  setCurrentPassword("")
                  setPassword("")
                  setSessionsTick((n) => n + 1)
                }
              })
            }
          >
            修改密码
          </Button>
        </div>
      </Card>

      <Card className="gap-4 p-5">
        <div>
          <h3 className="text-sm font-medium">应急密码</h3>
          <p className="mt-1 text-xs leading-relaxed text-muted-foreground">
            丢失验证器时的后备入口：用它可以不输验证码登录（会推送一条登录提醒）。找回后请重新绑定两步验证。
          </p>
        </div>
        <div className="grid gap-4 sm:grid-cols-2">
          <Field label="当前密码">
            <Input
              type="password"
              value={recoveryCurrentPassword}
              onChange={(e) => setRecoveryCurrentPassword(e.target.value)}
              autoComplete="current-password"
            />
          </Field>
          <Field
            label={s.emergency_password_set ? "新应急密码" : "应急密码"}
            hint={s.emergency_password_set ? "已设置，输入新值可覆盖（至少 12 位）" : "未设置，建议设置一个以防验证器丢失（至少 12 位）"}
          >
            <Input
              type="password"
              value={recovery}
              onChange={(e) => setRecovery(e.target.value)}
              autoComplete="new-password"
            />
          </Field>
        </div>
        <div className="flex flex-wrap gap-2">
          <Button
            size="sm"
            disabled={!recoveryCurrentPassword || recovery.length < 12}
            onClick={() =>
              save({ current_password: recoveryCurrentPassword, emergency_password: recovery }).then((ok) => {
                if (ok) {
                  setRecoveryCurrentPassword("")
                  setRecovery("")
                }
              })
            }
          >
            保存应急密码
          </Button>
          {s.emergency_password_set && (
            <Button size="sm" variant="ghost" disabled={busy} onClick={() => setConfirmClear(true)}>
              清除应急密码
            </Button>
          )}
        </div>
      </Card>

      {confirmOff && (
        <PasswordDialog
          title="关闭两步验证？"
          description="关闭后登录只需密码。应急密码等所有登录方式都不再要求验证码。请输入当前密码确认。"
          confirmLabel="关闭两步验证"
          busy={busy}
          onClose={() => setConfirmOff(false)}
          onConfirm={disableTotp}
        />
      )}
      {confirmClear && (
        <PasswordDialog
          title="清除应急密码？"
          description="应急密码是丢失验证器时唯一免验证码的登录入口，清除后只剩常规密码与验证器。请输入当前密码确认。"
          confirmLabel="清除应急密码"
          busy={busy}
          onClose={() => setConfirmClear(false)}
          onConfirm={clearRecovery}
        />
      )}
    </div>
  )
}

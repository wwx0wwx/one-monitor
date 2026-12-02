import { useState } from "react"

import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { api } from "@/lib/api"

export function Login({ totp, onDone }: { totp: boolean; onDone: () => void }) {
  const [password, setPassword] = useState("")
  const [code, setCode] = useState("")
  const [error, setError] = useState("")
  const [busy, setBusy] = useState(false)

  async function submit(e: React.FormEvent) {
    e.preventDefault()
    setBusy(true)
    setError("")
    try {
      await api("/auth/login", {
        method: "POST",
        body: JSON.stringify({ password, ...(totp ? { code } : {}) }),
      })
      onDone()
    } catch (err) {
      setError((err as Error).message)
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="grid min-h-svh place-items-center p-6">
      <Card className="w-full max-w-sm gap-5 p-6">
        <div className="flex items-center justify-between gap-2">
          <h1 className="text-lg font-semibold">登录后台</h1>
          <a href="/" className="text-xs text-muted-foreground transition-colors hover:text-foreground">
            ← 返回状态页
          </a>
        </div>

        {error && (
          <p className="rounded-md bg-destructive/10 px-3 py-2 text-sm text-destructive">{error}</p>
        )}

        <form onSubmit={submit} className="space-y-3">
          <div className="space-y-1.5">
            <Label htmlFor="password" className="text-xs">
              密码
              {totp && <span className="text-muted-foreground">（忘记验证器时可用应急密码登录）</span>}
            </Label>
            <Input
              id="password"
              type="password"
              value={password}
              onChange={(e) => setPassword(e.target.value)}
              autoComplete="current-password"
              autoFocus
            />
            {/* 首次部署的入口：初始密码只显示在安装器完成的输出里，登录页
                无从知道它是否还在用，这行指引常驻而不是仅首次显示。不含
                服务器路径——这个 bundle 公开可取，文件布局不该跟着出门，
                找回方法留在部署文档里。 */}
            <p className="text-xs text-muted-foreground">
              初始密码显示在安装完成时的输出里，只显示一次；错过了请查阅{" "}
              <a
                href="https://github.com/wwx0wwx/one-monitor/blob/main/hub/README.md"
                target="_blank"
                rel="noreferrer"
                className="underline hover:text-foreground"
              >
                部署文档（hub/README）
              </a>{" "}
              找回
            </p>
          </div>
          {totp && (
            <div className="space-y-1.5">
              <Label htmlFor="code" className="text-xs">两步验证码</Label>
              {/* 后端对应急密码不校验验证码——那是应急入口的意义所在；前端
                  此前按 6 位锁死了提交按钮，等于把应急入口整个堵上。 */}
              <p className="text-xs text-muted-foreground">使用应急密码登录时无需填写验证码</p>
              <Input
                id="code"
                inputMode="numeric"
                autoComplete="one-time-code"
                placeholder="6 位数字"
                value={code}
                onChange={(e) => setCode(e.target.value.replace(/\D/g, "").slice(0, 6))}
              />
            </div>
          )}
          <Button type="submit" className="w-full" disabled={busy || !password}>
            登录
          </Button>
        </form>
      </Card>
    </div>
  )
}

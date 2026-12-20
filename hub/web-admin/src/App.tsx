import { useCallback, useEffect, useState } from "react"
import { ExternalLink, LogOut, Moon, Sun } from "lucide-react"
import { Toaster, toast } from "sonner"

import { Admin } from "@/components/Admin"
import { Login } from "@/components/Login"
import { Button } from "@/components/ui/button"
import { Skeleton } from "@/components/ui/skeleton"
import { api, provisioningSite, useNodes } from "@/lib/api"

type Me = { initial_password_active?: boolean; authed: boolean; totp: boolean; site_name: string; public_page: boolean; site: string; can_provision: boolean }

// A trailing slash is stripped and nothing else. `/admin` itself is a valid
// address -- it renders the first section, which the sign-in success below
// turns into `/admin/nodes` -- so rewriting it at mount would move the
// address bar to a route the login page does not stand for while a wrong
// password is still on the screen.
function normalise(p: string) {
  return p.replace(/\/$/, "") || "/admin"
}

function usePath() {
  const [path, setPath] = useState(() => {
    const start = normalise(location.pathname)
    if (start !== location.pathname) history.replaceState({}, "", start + location.search)
    return start
  })
  useEffect(() => {
    const sync = () => setPath(normalise(location.pathname))
    addEventListener("popstate", sync)
    return () => removeEventListener("popstate", sync)
  }, [])
  return [
    path,
    useCallback((next: string) => {
      const to = normalise(next)
      history.pushState({}, "", to)
      setPath(to)
    }, []),
  ] as const
}

function useTheme() {
  const [dark, setDark] = useState(() => {
    // localStorage throws in privacy modes and with storage disabled; the
    // saved choice is a convenience, the system answer is the fallback, and a
    // thrown boot takes the whole panel down.
    try {
      const saved = localStorage.getItem("theme")
      return saved ? saved === "dark" : matchMedia("(prefers-color-scheme: dark)").matches
    } catch {
      return matchMedia("(prefers-color-scheme: dark)").matches
    }
  })
  useEffect(() => {
    document.documentElement.classList.toggle("dark", dark)
    try {
      localStorage.setItem("theme", dark ? "dark" : "light")
    } catch {
      // Unwritable only means the choice lives for this visit; the theme
      // itself is applied above either way.
    }
  }, [dark])
  return [dark, () => setDark((d) => !d)] as const
}

export default function App() {
  const [path, go] = usePath()
  const [dark, toggleTheme] = useTheme()
  const [me, setMe] = useState<Me | null>(null)
  const [meError, setMeError] = useState("")
  const { nodes, admin, error, refresh } = useNodes(Boolean(me?.authed))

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
    void loadMe()
    const refreshSite = () => { void loadMe() }
    window.addEventListener("site-saved", refreshSite)
    return () => window.removeEventListener("site-saved", refreshSite)
  }, [loadMe])

  // Every frame declares its audience. The hub closes the stream when the session
  // behind it is revoked -- signed out from another device, a password change, a
  // restore -- and the reconnect returns as anonymous: the public list, with
  // private nodes absent and every admin field empty, rendered inside a panel that
  // still appears signed in. `authed` is read only at mount and after signing in,
  // so nothing else detects this. /api/me already handles signing out.
  useEffect(() => {
    if (me?.authed && admin === false) loadMe()
  }, [admin, me?.authed, loadMe])

  // Only while there is nothing else to show. Login's onDone reloads /me, so a
  // transient failure in the second after signing in would otherwise replace the
  // entire signed-in panel with a full-page error while the node list streamed
  // normally.
  if (!me) return (
    <div className="grid min-h-svh place-items-center p-6 text-sm text-muted-foreground">
      {meError ? <div className="space-y-3 text-center"><p role="alert">加载失败：{meError}</p><Button onClick={loadMe}>重试</Button></div> : "加载中…"}
    </div>
  )

  if (!me.authed) {
    return (
      <>
        <Login totp={me.totp} onDone={() => { loadMe(); refresh(); go(/^\/admin\/(nodes|ping|notify|data|themes|security|settings)$/.test(path) ? path : "/admin/nodes") }} />
        <Toaster position="top-center" theme={dark ? "dark" : "light"} />
      </>
    )
  }

  const sorted = [...(nodes ?? [])].sort((a, b) => a.sort - b.sort || a.id - b.id)

  async function signOut() {
    try {
      await api("/auth/logout", { method: "POST" })
      location.href = "/"
    } catch {
      toast.error("尚未确认退出，请重试。共用设备请勿离开。", { duration: Infinity, action: { label: "重试退出", onClick: signOut } })
    }
  }

  return (
    <div className="min-h-svh">
      <header className="sticky top-0 z-10 border-b bg-background/80 backdrop-blur">
        <div className="mx-auto flex max-w-7xl items-center gap-2 px-4 py-3 sm:gap-3">
          {/* The site name is the way back to the status page, as in the
              theme's own header. */}
          <a href="/" className="min-w-0 truncate font-semibold transition-opacity hover:opacity-70">
            {me.site_name || "Monitor"}
          </a>
          <span className="shrink-0 whitespace-nowrap text-xs text-muted-foreground">后台</span>
          <div className="flex-1" />
          {/* The status page is a separate app, so this is a navigation. */}
          <Button variant="ghost" size="sm" className="shrink-0" asChild>
            <a href="/">
              <ExternalLink /> 状态面板
            </a>
          </Button>
          <Button variant="ghost" size="icon" className="shrink-0" onClick={toggleTheme} title="切换本机深浅色" aria-label="切换本机深浅色">
            {dark ? <Sun /> : <Moon />}
          </Button>
          <Button variant="ghost" size="icon" className="shrink-0" onClick={signOut} title="退出登录" aria-label="退出登录">
            <LogOut />
          </Button>
        </div>
      </header>

      <main className="mx-auto max-w-7xl space-y-5 px-4 py-6">
        {error && <p className="text-sm text-destructive">{error}</p>}
        {me.initial_password_active && (
          <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-amber-500/40 bg-amber-500/10 px-4 py-3 text-sm">
            <span>初始密码仍然有效（首次登录只删除服务器上的明文文件），请尽快修改密码。</span>
            <Button size="sm" variant="outline" onClick={() => go("/admin/security")}>立即改密</Button>
          </div>
        )}
        {!nodes ? (
          <Skeleton className="h-64" />
        ) : (
          <Admin
            path={path}
            go={go}
            nodes={sorted}
            refresh={refresh}
            // The hub's own public URL rather than this browser's address: the
            // panel is frequently reached over a loopback port behind a proxy,
            // while the install command and OAuth callback need the real one.
            site={me.site || location.origin}
            siteName={me.site_name}
            canProvision={me.can_provision && !!provisioningSite(location.origin) && !!provisioningSite(me.site || location.origin)}
            initialPasswordActive={Boolean(me.initial_password_active)}
          />
        )}
      </main>

      <Toaster position="top-center" theme={dark ? "dark" : "light"} />
    </div>
  )
}

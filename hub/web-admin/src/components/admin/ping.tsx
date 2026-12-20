// The latency monitors page.
import { useEffect, useState } from "react"
import { Pencil, Plus, RefreshCw, Trash2 } from "lucide-react"
import { toast } from "sonner"

import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { api, type Node, type PingTask } from "@/lib/api"

import { ConfirmDialog, Field } from "./shared"

export function Ping({ nodes }: { nodes: Node[] }) {
  // null until an answer arrives: an initial `[]` could not tell "no monitors
  // yet" from "the fetch failed", and rendered the empty state for both.
  const [tasks, setTasks] = useState<PingTask[] | null>(null)
  const [err, setErr] = useState<string | null>(null)
  const [editing, setEditing] = useState<Partial<PingTask> | null>(null)
  const [intervalText, setIntervalText] = useState("60")
  const [deleting, setDeleting] = useState<PingTask | null>(null)
  const [saving, setSaving] = useState(false)
  const [removing, setRemoving] = useState(false)
  // The server picker starts open for new tasks (or small fleets) so operators
  // never accidentally create an unassigned 0-node monitor.
  const [pickerOpen, setPickerOpen] = useState(false)
  const [pickerQuery, setPickerQuery] = useState("")

  function openEditor(task: Partial<PingTask>) {
    setEditing(task)
    setIntervalText(String(task.interval ?? 60))
    setPickerOpen(!task.id || nodes.length <= 8)
    setPickerQuery("")
  }

  const load = () =>
    api<{ tasks: PingTask[] }>("/ping-tasks")
      .then((d) => { setTasks(d.tasks); setErr(null) })
      .catch((e: Error) => {
        toast.error(e.message)
        setErr(e.message || "网络错误")
      })
  useEffect(() => { load() }, [])

  async function save() {
    if (!editing) return
    if (!editing.name?.trim() || !editing.target?.trim()) return toast.error("请填写名称和目标")
    const parsedInterval = intervalText.trim() === "" ? 60 : Math.round(Number(intervalText))
    if (!Number.isFinite(parsedInterval) || parsedInterval < 5 || parsedInterval > 3600) {
      return toast.error("间隔必须在 5 到 3600 秒之间")
    }
    setSaving(true)
    try {
      await api("/ping-tasks", { method: "POST", body: JSON.stringify({ ...editing, interval: parsedInterval }) })
      toast.success(editing.nodes?.length ? "已保存，正在下发" : "已存为草稿，尚未运行")
      setEditing(null)
      load()
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setSaving(false)
    }
  }

  async function remove() {
    if (!deleting) return
    setRemoving(true)
    try {
      await api(`/ping-tasks/${deleting.id}`, { method: "DELETE" })
      toast.success("监控已删除")
      setDeleting(null)
      load()
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setRemoving(false)
    }
  }

  const toggle = (id: number) =>
    setEditing((t) => {
      if (!t) return t
      const current = t.nodes ?? []
      return { ...t, nodes: current.includes(id) ? current.filter((n) => n !== id) : [...current, id] }
    })

  const groups = [...new Set(nodes.map((n) => n.group).filter(Boolean))].sort((a, b) => a.localeCompare(b, "zh-Hans-CN"))
  const pickerNeedle = pickerQuery.trim().toLowerCase()
  const pickerNodes = pickerNeedle
    ? nodes.filter((n) => [n.name, n.group, n.country].some((v) => v?.toLowerCase().includes(pickerNeedle)))
    : nodes

  function toggleGroup(group: string) {
    const ids = nodes.filter((n) => n.group === group).map((n) => n.id)
    setEditing((t) => {
      if (!t) return t
      const current = new Set(t.nodes ?? [])
      const allIn = ids.length > 0 && ids.every((id) => current.has(id))
      for (const id of ids) {
        if (allIn) current.delete(id)
        else current.add(id)
      }
      return { ...t, nodes: [...current] }
    })
  }

  return (
    <div className="space-y-4">
      <div className="flex justify-end">
        <Button onClick={() => openEditor({ name: "", target: "", interval: 60, nodes: [] })}>
          <Plus /> 添加监控
        </Button>
      </div>

      <Card className="overflow-x-auto p-0">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead className="sticky left-0 z-20 w-[24%] bg-background">名称</TableHead>
              <TableHead className="w-[40%]">目标</TableHead>
              <TableHead className="w-[12%]">间隔</TableHead>
              <TableHead className="w-[12%]">服务器</TableHead>
              <TableHead className="text-right">操作</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {tasks?.map((t) => (
              <TableRow key={t.id}>
                <TableCell className="sticky left-0 z-10 bg-background font-medium group-hover:bg-muted/50">{t.name}</TableCell>
                <TableCell className="tnum text-sm">{t.target}</TableCell>
                <TableCell className="tnum text-sm">{t.interval}s</TableCell>
                <TableCell className="text-sm text-muted-foreground">{t.nodes.length ? t.nodes.length + " 台" : "草稿 · 尚未运行"}</TableCell>
                <TableCell className="text-right whitespace-nowrap">
                  <Button variant="ghost" size="icon" onClick={() => openEditor(t)} title="编辑监控" aria-label="编辑监控"><Pencil /></Button>
                  <Button variant="ghost" size="icon" onClick={() => setDeleting(t)} title="删除监控" aria-label="删除监控">
                    <Trash2 className="text-destructive" />
                  </Button>
                </TableCell>
              </TableRow>
            ))}
            {tasks === null && !err && (
              <TableRow>
                <TableCell colSpan={5} className="py-10 text-center text-sm text-muted-foreground">
                  加载中…
                </TableCell>
              </TableRow>
            )}
            {err && (
              <TableRow>
                <TableCell colSpan={5} className="py-10 text-center text-sm">
                  <span role="alert" className="text-destructive">加载失败：{err}</span>
                  <Button size="sm" variant="outline" className="ml-3" onClick={load}>
                    <RefreshCw /> 重试
                  </Button>
                </TableCell>
              </TableRow>
            )}
            {/* Only once an answer actually arrived: this is the "none yet"
                state, which a failed fetch must not impersonate. */}
            {tasks !== null && tasks.length === 0 && !err && (
              <TableRow>
                <TableCell colSpan={5} className="py-10 text-center text-sm text-muted-foreground">
                  还没有延迟监控。每台服务器独立 TCP 连接目标端口并上报耗时。
                </TableCell>
              </TableRow>
            )}
          </TableBody>
        </Table>
      </Card>

      {editing && (
        <Dialog open onOpenChange={(open) => !open && setEditing(null)}>
          <DialogContent onOpenAutoFocus={(e) => e.preventDefault()} className="sm:max-w-xl">
            <DialogHeader>
              <DialogTitle>{editing.id ? "编辑监控" : "添加监控"}</DialogTitle>
            </DialogHeader>
            <div className="space-y-5">
              <div className="grid gap-4 sm:grid-cols-2">
                <Field label="名称">
                  {/* A new monitor starts empty, so the cursor belongs here;
                      editing an existing one starts with nothing selected. */}
                  <Input autoFocus={!editing.id} value={editing.name ?? ""} onChange={(e) => setEditing({ ...editing, name: e.target.value })} placeholder="浙江移动v4" />
                </Field>
                <Field label="间隔（秒）" hint="5–3600">
                  <Input type="number" min="5" max="3600" value={intervalText} onChange={(e) => setIntervalText(e.target.value)} />
                </Field>
              </div>
              <Field label="目标地址" hint="由选中的服务器发起 TCP 连接，例如 example.com:443，不填网址。更换目标会另建历史，旧记录保留至过期。">
                <Input value={editing.target ?? ""} onChange={(e) => setEditing({ ...editing, target: e.target.value })} placeholder="112.13.210.86:443" />
              </Field>
              <div className="space-y-2">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <Label className="text-sm font-medium">
                    运行服务器
                    <span className={`ml-1.5 text-xs ${(editing.nodes?.length ?? 0) === 0 ? "text-amber-600 dark:text-amber-400" : "text-muted-foreground"}`}>
                      已选 {editing.nodes?.length ?? 0} / {nodes.length} 台
                      {(editing.nodes?.length ?? 0) === 0 && nodes.length > 0 ? "（未选时不会执行）" : ""}
                    </span>
                  </Label>
                  <div className="flex items-center gap-1">
                    {nodes.length > 0 && (
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        onClick={() =>
                          setEditing((t) =>
                            t ? { ...t, nodes: (t.nodes?.length ?? 0) === nodes.length ? [] : nodes.map((n) => n.id) } : t,
                          )
                        }
                      >
                        {(editing.nodes?.length ?? 0) === nodes.length ? "清空" : "全选"}
                      </Button>
                    )}
                    <Button type="button" size="sm" variant="ghost" onClick={() => setPickerOpen((v) => !v)}>
                      {pickerOpen ? "收起" : "展开"}
                    </Button>
                  </div>
                </div>
                {pickerOpen && (
                  <div className="space-y-2 rounded-lg border bg-muted/20 p-2">
                    {nodes.length > 0 && (
                      <div className="space-y-2 px-0.5">
                        <Input
                          className="h-8 bg-background text-xs"
                          placeholder="搜索服务器名称、分组或地区…"
                          aria-label="搜索探测运行服务器"
                          value={pickerQuery}
                          onChange={(e) => setPickerQuery(e.target.value)}
                        />
                        {groups.length > 0 && (
                          <div className="flex flex-wrap items-center gap-1">
                            {groups.map((g) => {
                              const groupNodes = nodes.filter((n) => n.group === g)
                              const picked = groupNodes.filter((n) => editing.nodes?.includes(n.id)).length
                              const allIn = picked === groupNodes.length
                              return (
                                <button
                                  key={g}
                                  type="button"
                                  onClick={() => toggleGroup(g)}
                                  className={`rounded-full border px-2 py-0.5 text-[11px] transition-colors ${
                                    allIn
                                      ? "border-primary bg-secondary font-medium text-foreground"
                                      : "bg-background text-muted-foreground hover:bg-muted"
                                  }`}
                                >
                                  {g} {picked}/{groupNodes.length}
                                </button>
                              )
                            })}
                          </div>
                        )}
                      </div>
                    )}
                    <div className="max-h-56 space-y-1 overflow-y-auto">
                      {pickerNodes.map((n) => (
                        <label key={n.id} className="flex cursor-pointer items-center justify-between gap-2 rounded-md px-2.5 py-1.5 text-sm hover:bg-background">
                          <span className="flex min-w-0 items-center gap-2">
                            <input type="checkbox" checked={editing.nodes?.includes(n.id) ?? false} onChange={() => toggle(n.id)} className="shrink-0 accent-primary" />
                            <span className="truncate" title={n.name}>{n.name}</span>
                          </span>
                          {n.group && <span className="shrink-0 text-xs text-muted-foreground">{n.group}</span>}
                        </label>
                      ))}
                      {nodes.length === 0 && <p className="p-2 text-xs text-muted-foreground">先添加服务器</p>}
                      {nodes.length > 0 && pickerNodes.length === 0 && (
                        <p className="p-2 text-xs text-muted-foreground">没有匹配的服务器</p>
                      )}
                    </div>
                  </div>
                )}
              </div>
            </div>
            <DialogFooter>
              <Button variant="ghost" onClick={() => setEditing(null)}>取消</Button>
              <Button onClick={save} disabled={saving}>保存</Button>
            </DialogFooter>
          </DialogContent>
        </Dialog>
      )}
      {deleting && (
        <ConfirmDialog
          title={`删除监控「${deleting.name}」？`}
          description="该监控及其历史延迟记录一并删除，不可恢复。"
          confirmLabel="删除监控"
          busy={removing}
          onClose={() => setDeleting(null)}
          onConfirm={remove}
        />
      )}
    </div>
  )
}

// The server list: drag and keyboard ordering, status filters, batch operations, row actions.
import { useRef, useState } from "react"
import { ArrowUpToLine, ChevronDown, ChevronUp, GripVertical, Plus, Server, Trash2, X } from "lucide-react"
import { toast } from "sonner"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { api, runPool, type Node } from "@/lib/api"
import { moveIds, visibleNeighbour, visibleTop } from "@/lib/order"
import { bytes, CYCLES, FOREVER, money, monthUsage, uptime } from "@/lib/format"

import { Addresses, ConfirmDialog, Field, animate } from "./shared"
import { BillingForm, CreateNode, InstallDialog, NodeForm, RegisterDialog, useRegisterWindow } from "./dialogs"
import { useSettings } from "./settings"

type StatusFilter = "" | "online" | "offline" | "pending" | "private"

function isPending(n: Node) {
  return !n.online && n.last_seen === 0 && n.cpu_cores === 0 && n.mem_total === 0
}

function matchesStatus(n: Node, filter: StatusFilter) {
  if (!filter) return true
  if (filter === "online") return n.online
  if (filter === "offline") return !n.online && !isPending(n)
  if (filter === "pending") return isPending(n)
  return !n.public
}

export function Nodes({ nodes, refresh, site, canProvision, initialPasswordActive, go }: {
  nodes: Node[]
  refresh: () => void
  site: string
  canProvision: boolean
  initialPasswordActive: boolean
  /** The section nav's own router, so the banner below can point elsewhere. */
  go: (to: string) => void
}) {
  const [creating, setCreating] = useState(false)
  const [editing, setEditing] = useState<Node | null>(null)
  const [billing, setBilling] = useState<Node | null>(null)
  const [installing, setInstalling] = useState<Pick<Node,"id"|"name"> | null>(null)
  const [registering, setRegistering] = useState(false)
  // Single settings read shared by both the 2FA nudge banner and the register
  // window indicator, avoiding duplicate `/api/settings` calls on mount.
  const { s: settings, err: settingsErr } = useSettings()
  const reg = useRegisterWindow(settings, Boolean(settingsErr))
  // Dismissed, not "done": the banner must survive reloads until it is either
  // acted on or explicitly closed, but not nag across devices. The storage
  // calls can throw (privacy modes, storage disabled); degrading to "not
  // dismissed" costs one extra banner, a thrown boot costs the whole panel.
  const [bannerOff, setBannerOff] = useState(() => {
    try {
      return localStorage.getItem("security-banner-dismissed") === "1"
    } catch {
      return false
    }
  })
  const [deleting, setDeleting] = useState<Node | null>(null)
  const [removing, setRemoving] = useState(false)
  // The reorder preview: `ids` is the order this session wants, `appliesTo`
  // the stream orders it is still valid against. It is a preview and nothing
  // more -- it never outlives its session, which is why the validity is
  // derived here rather than the ids cleared at some picked moment:
  const [manualOrder, setManualOrder] = useState<{ ids: number[]; appliesTo: string[] } | null>(null)
  const [query, setQuery] = useState("")
  const [selection, setGroup] = useState("")
  const [statusFilter, setStatusFilter] = useState<StatusFilter>("")
  const [selectedIds, setSelectedIds] = useState<Set<number>>(() => new Set())
  const [batchBusy, setBatchBusy] = useState(false)
  const [batchGroupOpen, setBatchGroupOpen] = useState(false)
  const [batchGroupValue, setBatchGroupValue] = useState("")
  const [batchDeleteOpen, setBatchDeleteOpen] = useState(false)
  const [batchRetry, setBatchRetry] = useState<{
    label: string
    failed: Node[]
    fn: (node: Node) => Promise<unknown>
    isDelete?: boolean
  } | null>(null)
  const [dragging, setDragging] = useState<number | null>(null)
  const orderBeforeDrag = useRef<number[]>([])
  const byId = new Map(nodes.map((node) => [node.id, node]))
  const streamIds = nodes.map((n) => n.id).join()
  // The preview applies while the stream still shows an order this session has
  // already displaced (the stream as it stood when the drag or the first
  // keyboard move began, and every saved-but-not-yet-echoed order in a chain
  // of moves -- the echo of move one must not wipe the preview of move two),
  // or the preview itself, which is the echo arriving (the two display the
  // same rows, so retiring then is invisible). Any other stream order -- a
  // node added or removed, another tab's reorder -- outranks it. That is what
  // keeps the list following the stream without a reload, where keeping the
  // ids forever would freeze the panel at its last drag; and clearing them
  // "right after the save" instead would snap the rows back to the pre-save
  // order for the frames the echo has not filled yet.
  const preview =
    manualOrder && (manualOrder.appliesTo.includes(streamIds) || manualOrder.ids.join() === streamIds)
      ? manualOrder.ids
      : []
  if (manualOrder && !dragging && (manualOrder.ids.join() === streamIds || !preview.length)) setManualOrder(null)
  const orderedIds = new Set(preview)
  const order = [
    ...preview.map((id) => byId.get(id)).filter((node): node is Node => Boolean(node)),
    ...nodes.filter((node) => !orderedIds.has(node.id)),
  ]
  // Groups exist only as they are used; the filter offers what the fleet has.
  const groups = [...new Set(nodes.map((n) => n.group).filter(Boolean))].sort((a, b) => a.localeCompare(b, "zh-Hans-CN"))
  const group = groups.includes(selection) ? selection : ""
  if (selection !== group) setGroup(group)
  // Name and address, the two things a row is looked up by. `order` itself stays
  // whole, because the order sent on drop is the order of every node.
  const needle = query.trim().toLowerCase()
  const inGroup = group ? order.filter((n) => n.group === group) : order
  const statusCounts = {
    online: inGroup.filter((n) => n.online).length,
    offline: inGroup.filter((n) => !n.online && !isPending(n)).length,
    pending: inGroup.filter(isPending).length,
    private: inGroup.filter((n) => !n.public).length,
  }
  const visible = inGroup
    .filter((n) => matchesStatus(n, statusFilter))
    .filter((n) => !needle || [n.name, n.ip, n.ipv4, n.ipv6].some((v) => v?.toLowerCase().includes(needle)))
  const selected = order.filter((n) => selectedIds.has(n.id))
  const allVisibleSelected = visible.length > 0 && visible.every((n) => selectedIds.has(n.id))
  const someVisibleSelected = visible.some((n) => selectedIds.has(n.id))
  const hasFilter = Boolean(needle || group || statusFilter)

  function toggleRow(id: number) {
    setSelectedIds((prev) => {
      const next = new Set(prev)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      return next
    })
  }

  function toggleAllVisible() {
    setSelectedIds((prev) => {
      const next = new Set(prev)
      if (allVisibleSelected) {
        for (const n of visible) next.delete(n.id)
      } else {
        for (const n of visible) next.add(n.id)
      }
      return next
    })
  }

  async function runBatch(
    label: string,
    targets: Node[],
    fn: (node: Node) => Promise<unknown>,
    opts?: { isDelete?: boolean },
  ) {
    if (!targets.length) {
      toast.info("所选服务器均已符合目标状态")
      return
    }
    setBatchBusy(true)
    try {
      const results = await runPool(targets, 6, fn)
      const failed: Node[] = []
      const succeededIds = new Set<number>()
      results.forEach((r, i) => {
        if (r.status === "rejected") failed.push(targets[i])
        else succeededIds.add(targets[i].id)
      })
      if (opts?.isDelete && succeededIds.size > 0) {
        setSelectedIds((prev) => {
          const next = new Set(prev)
          for (const id of succeededIds) next.delete(id)
          return next
        })
      }
      setBatchRetry(failed.length ? { label, failed, fn, isDelete: opts?.isDelete } : null)
      if (!failed.length) {
        toast.success(`已${label} ${targets.length} 台服务器`)
        if (opts?.isDelete) setBatchDeleteOpen(false)
      } else if (opts?.isDelete) {
        setBatchDeleteOpen(false)
      }
    } finally {
      refresh()
      setBatchBusy(false)
    }
  }

  async function remove() {
    if (!deleting) return
    setRemoving(true)
    try {
      await api(`/nodes/${deleting.id}`, { method: "DELETE" })
      toast.success("已删除")
      setDeleting(null)
      refresh()
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setRemoving(false)
    }
  }

  // Rows are displaced while the pointer is down; the order is saved on drop.
  // The splice itself lives in `moveIds`, tested there for exactly the
  // filtered-view-against-full-order mistake this table once made; callers
  // hand it two indices that both belong to `order`.
  function move(from: number, to: number) {
    const ids = moveIds(order.map((node) => node.id), from, to)
    if (!ids) return
    animate(() =>
      setManualOrder((old) => ({
        ids,
        // A move built on a previous one inherits its ancestry: the chain of
        // orders this session has already displaced, plus the stream as it
        // stood before the first move.
        appliesTo: old ? [old.ids.join(), ...old.appliesTo] : [streamIds],
      })),
    )
    return ids
  }

  // Dropped outside the table or cancelled with Escape: the order is restored
  // to what was on screen when the drag began -- the stream's own order, or a
  // keyboard move's preview still waiting for its echo.
  function cancel() {
    setDragging(null)
    const rollback = orderBeforeDrag.current
    animate(() => setManualOrder(rollback.length ? { ids: rollback, appliesTo: [streamIds] } : null))
  }

  const writes = useRef(Promise.resolve())
  const generation = useRef(0)
  function save(ids: number[]) {
    setDragging(null)
    const rollback = orderBeforeDrag.current
    if (!rollback.length || ids.join() === rollback.join()) return
    orderBeforeDrag.current = ids
    const ticket = generation.current
    writes.current = writes.current.then(async () => {
      if (ticket !== generation.current) return
      try {
        await api("/nodes/order", { method: "PUT", body: JSON.stringify({ ids, expected: rollback }) })
      } catch (e) {
        generation.current++
        setManualOrder(null)
        toast.error((e as Error).message)
      }
      refresh()
    })
  }

  // Both reorder grips -- the arrow keys on the drag handle and the up/down
  // buttons touch screens get, since a finger has no hover to drag by --
  // travel the same path: the neighbouring row the operator can SEE, not the
  // full list's neighbour. Under a group filter that neighbour may be a hidden
  // row of another group, and swapping with it changes nothing on the screen:
  // a dead key, until it is pressed enough times to cross every hidden row.
  // Both ends land in `order`.
  function shift(node: Node, delta: -1 | 1) {
    const step = visibleNeighbour(order, visible, node.id, delta)
    if (!step) return
    orderBeforeDrag.current = order.map((n) => n.id)
    const ids = move(step.from, step.to)
    if (ids) save(ids)
  }

  function pinTop(node: Node) {
    const step = visibleTop(order, visible, node.id)
    if (!step) return
    orderBeforeDrag.current = order.map((n) => n.id)
    const ids = move(step.from, step.to)
    if (ids) save(ids)
  }

  const batchDeletePreview = selected.slice(0, 5).map((n) => n.name).join("、") +
    (selected.length > 5 ? ` 等 ${selected.length} 台` : "")

  return (
    <div className="space-y-4">
      {/* When the initial password is still active, App.tsx already shows a
          stronger warning banner; avoid stacking a second security banner on
          top of it until the password has been changed. */}
      {!initialPasswordActive && settings && settings.totp_set !== true && !bannerOff && (
        <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border bg-muted/30 px-4 py-3 text-sm">
          <span>建议到「安全」开启两步验证，进一步保护管理后台</span>
          <span className="flex items-center gap-1">
            <Button size="sm" variant="outline" onClick={() => go("/admin/security")}>去开启</Button>
            <Button
              size="icon"
              variant="ghost"
              title="关闭提醒"
              aria-label="关闭两步验证提醒"
              onClick={() => {
                try {
                  localStorage.setItem("security-banner-dismissed", "1")
                } catch {
                  // Unwritable storage only means the dismissal is not
                  // remembered past this visit; the page state moves on.
                }
                setBannerOff(true)
              }}
            >
              <X />
            </Button>
          </span>
        </div>
      )}
      {!canProvision && <p className="text-sm text-muted-foreground">请通过 HTTPS 域名访问面板后添加或安装服务器。</p>}
      <datalist id="node-groups">
        {groups.map((g) => <option key={g} value={g} />)}
      </datalist>
      {/* A group filter, offered only when groups exist: a fleet of one group
          needs no chips. */}
      {groups.length > 0 && (
        <div className="flex flex-wrap items-center gap-1.5">
          <button
            onClick={() => setGroup("")}
            className={`rounded-full border px-2.5 py-1 text-xs transition-colors ${group === "" ? "border-primary bg-secondary font-medium" : "text-muted-foreground hover:bg-muted"}`}
          >
            全部 {nodes.length}
          </button>
          {groups.map((g) => (
            <button
              key={g}
              onClick={() => setGroup(g === group ? "" : g)}
              className={`rounded-full border px-2.5 py-1 text-xs transition-colors ${g === group ? "border-primary bg-secondary font-medium" : "text-muted-foreground hover:bg-muted"}`}
            >
              {g} {nodes.filter((n) => n.group === g).length}
            </button>
          ))}
        </div>
      )}
      {nodes.length > 0 && (
        <div className="flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            onClick={() => setStatusFilter("")}
            className={`rounded-full border px-2.5 py-1 text-xs transition-colors ${statusFilter === "" ? "border-primary bg-secondary font-medium" : "text-muted-foreground hover:bg-muted"}`}
          >
            所有状态
          </button>
          <button
            type="button"
            onClick={() => setStatusFilter(statusFilter === "online" ? "" : "online")}
            className={`rounded-full border px-2.5 py-1 text-xs transition-colors ${statusFilter === "online" ? "border-primary bg-secondary font-medium" : "text-muted-foreground hover:bg-muted"}`}
          >
            在线 {statusCounts.online}
          </button>
          <button
            type="button"
            onClick={() => setStatusFilter(statusFilter === "offline" ? "" : "offline")}
            className={`rounded-full border px-2.5 py-1 text-xs transition-colors ${statusFilter === "offline" ? "border-primary bg-secondary font-medium" : statusCounts.offline > 0 ? "border-destructive/40 text-destructive hover:bg-destructive/10" : "text-muted-foreground hover:bg-muted"}`}
          >
            离线 {statusCounts.offline}
          </button>
          {(statusCounts.pending > 0 || statusFilter === "pending") && (
            <button
              type="button"
              onClick={() => setStatusFilter(statusFilter === "pending" ? "" : "pending")}
              className={`rounded-full border px-2.5 py-1 text-xs transition-colors ${statusFilter === "pending" ? "border-primary bg-secondary font-medium" : "text-muted-foreground hover:bg-muted"}`}
            >
              未接入 {statusCounts.pending}
            </button>
          )}
          {(statusCounts.private > 0 || statusFilter === "private") && (
            <button
              type="button"
              onClick={() => setStatusFilter(statusFilter === "private" ? "" : "private")}
              className={`rounded-full border px-2.5 py-1 text-xs transition-colors ${statusFilter === "private" ? "border-primary bg-secondary font-medium" : "text-muted-foreground hover:bg-muted"}`}
            >
              不公开 {statusCounts.private}
            </button>
          )}
        </div>
      )}
      <div className="flex flex-wrap items-center justify-end gap-2">
        <Input
          className="mr-auto w-full sm:w-64"
          placeholder="搜索名称或地址"
          aria-label="搜索服务器"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
        />
        {/* An open window is visible from the list itself, so nobody has to
            remember they left one open. */}
        <Button variant="outline" disabled={!canProvision} onClick={() => setRegistering(true)}>
          <Server /> 批量添加{reg.left > 0 && ` · ${Math.ceil(reg.left / 60)} 分`}
        </Button>
        <Button disabled={!canProvision} onClick={() => setCreating(true)}>
          <Plus /> 添加服务器
        </Button>
      </div>

      {selected.length > 0 && (
        <div className="flex flex-wrap items-center gap-2 rounded-lg border bg-muted/40 px-3 py-2 text-sm">
          <span className="tnum font-medium">已选 {selected.length} 台</span>
          <Button size="sm" variant="ghost" disabled={batchBusy} onClick={() => setSelectedIds(new Set())}>
            取消选择
          </Button>
          <div className="flex flex-wrap items-center gap-1.5 sm:ml-auto">
            <Button
              size="sm"
              variant="outline"
              disabled={batchBusy || selected.every((n) => n.public)}
              onClick={() =>
                runBatch(
                  "公开",
                  selected.filter((n) => !n.public),
                  (n) => api(`/nodes/${n.id}`, { method: "PUT", body: JSON.stringify({ public: true }) }),
                )
              }
            >
              批量公开
            </Button>
            <Button
              size="sm"
              variant="outline"
              disabled={batchBusy || selected.every((n) => !n.public)}
              onClick={() =>
                runBatch(
                  "设为不公开",
                  selected.filter((n) => n.public),
                  (n) => api(`/nodes/${n.id}`, { method: "PUT", body: JSON.stringify({ public: false }) }),
                )
              }
            >
              批量不公开
            </Button>
            <Button
              size="sm"
              variant="outline"
              disabled={batchBusy}
              onClick={() => {
                setBatchGroupValue("")
                setBatchGroupOpen(true)
              }}
            >
              批量设分组
            </Button>
            <Button
              size="sm"
              variant="destructive"
              disabled={batchBusy}
              onClick={() => setBatchDeleteOpen(true)}
            >
              批量删除
            </Button>
          </div>
        </div>
      )}

      {batchRetry && (
        <div role="alert" className="flex flex-wrap items-center gap-2 rounded-lg border border-destructive/40 bg-destructive/10 px-4 py-2.5 text-sm">
          <span className="min-w-0 flex-1 break-all">
            未能{batchRetry.label} {batchRetry.failed.length} 台（其余已完成）· {batchRetry.failed.map((n) => n.name).join("、")}
          </span>
          <Button
            size="sm"
            disabled={batchBusy}
            onClick={() => runBatch(batchRetry.label, batchRetry.failed, batchRetry.fn, { isDelete: batchRetry.isDelete })}
          >
            仅重试失败项
          </Button>
          <Button size="sm" variant="ghost" disabled={batchBusy} onClick={() => setBatchRetry(null)}>
            忽略
          </Button>
        </div>
      )}

      <p className="text-xs text-muted-foreground md:hidden">名称下方可直接操作，左右滑动查看完整数据</p>
      <Card className="overflow-x-auto p-0">
        <Table>
          <TableHeader>
            <TableRow>
              {/* Pinned to the left edge: on a phone the table is twice the
                  screen, and the name is what tells a row from its neighbour
                  while the rest scrolls. */}
              <TableHead className="sticky left-0 z-20 w-[236px] bg-background">
                <div className="flex items-center gap-2">
                  {visible.length > 0 && (
                    <input
                      type="checkbox"
                      aria-label="全选当前列表"
                      checked={allVisibleSelected}
                      ref={(el) => {
                        if (el) el.indeterminate = someVisibleSelected && !allVisibleSelected
                      }}
                      onChange={toggleAllVisible}
                      className="size-3.5 shrink-0 cursor-pointer accent-primary"
                    />
                  )}
                  <span>名称与操作</span>
                </div>
              </TableHead>
              <TableHead className="w-[19%]">IP</TableHead>
              <TableHead className="w-[11%]">状态</TableHead>
              <TableHead className="w-[15%]">流量</TableHead>
              <TableHead className="w-[12%]">价格</TableHead>
              <TableHead className="w-[10%]">到期</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {visible.map((n) => (
              <TableRow
                key={n.id}
                style={{ viewTransitionName: `node-${n.id}` }}
                data-dragging={dragging === n.id || undefined}
                className="transition-opacity data-[dragging]:opacity-40"
                onDragOver={(e) => { e.preventDefault(); e.dataTransfer.dropEffect = "move" }}
                onDragEnter={() =>
                  dragging !== null &&
                  move(order.findIndex((node) => node.id === dragging), order.findIndex((node) => node.id === n.id))
                }
                onDrop={(e) => { e.preventDefault(); save(order.map((node) => node.id)) }}
              >
                <TableCell className="sticky left-0 z-10 bg-background group-hover:bg-muted/50">
                  <div className="flex items-center gap-1.5">
                    <input
                      type="checkbox"
                      aria-label={`选择 ${n.name}`}
                      checked={selectedIds.has(n.id)}
                      onChange={() => toggleRow(n.id)}
                      className="size-3.5 shrink-0 cursor-pointer accent-primary"
                    />
                    <button
                      type="button"
                      draggable={!needle}
                      // Both indices below are positions in the full `order`,
                      // never in the filtered `visible` list the rows render
                      // from: a group capsule or a search leaves the two out of
                      // step, and an index from one spliced into the other
                      // moves whatever happens to sit there -- a hidden node,
                      // typically -- and saves that as the new order.
                      disabled={!!needle}
                      className="cursor-grab touch-none rounded p-1 text-muted-foreground hover:bg-muted hover:text-foreground active:cursor-grabbing disabled:cursor-default disabled:opacity-40 disabled:hover:bg-transparent"
                      title={needle ? "清空搜索后可拖动排序" : "拖动排序"}
                      aria-label={`拖动 ${n.name} 排序`}
                      onDragStart={(e) => {
                        orderBeforeDrag.current = order.map((node) => node.id)
                        setDragging(n.id)
                        e.dataTransfer.effectAllowed = "move"
                        // Firefox refuses to start a drag without a payload.
                        e.dataTransfer.setData("text/plain", String(n.id))
                      }}
                      onDragEnd={(e) => (e.dataTransfer.dropEffect === "none" ? cancel() : save(order.map((node) => node.id)))}
                      onKeyDown={(e) => {
                        const delta = e.key === "ArrowUp" ? -1 : e.key === "ArrowDown" ? 1 : 0
                        if (!delta) return
                        e.preventDefault()
                        shift(n, delta)
                      }}
                    >
                      <GripVertical className="size-4" />
                    </button>
                    <div className="max-w-32 truncate font-medium" title={n.name}>{n.name}</div>
                    {n.country && (
                      <Badge variant="outline" className="shrink-0 font-normal text-muted-foreground">
                        {n.country}
                      </Badge>
                    )}
                  </div>
                  <div className="mt-1 flex items-center">
                  {/* Reordering without a drag: touch screens have no reliable
                      one (long-press fights the system gestures) and the
                      keyboard arrows need the focus on the grip first. Same
                      move+save path, disabled at the visible ends. */}
                  <Button
                    variant="ghost"
                    size="icon" className="size-6"
                    title="置顶"
                    aria-label={`置顶 ${n.name}`}
                    disabled={!visibleTop(order, visible, n.id)}
                    onClick={() => pinTop(n)}
                  >
                    <ArrowUpToLine />
                  </Button>
                  <Button
                    variant="ghost"
                    size="icon" className="size-6"
                    title="上移"
                    aria-label={`上移 ${n.name}`}
                    disabled={!visibleNeighbour(order, visible, n.id, -1)}
                    onClick={() => shift(n, -1)}
                  >
                    <ChevronUp />
                  </Button>
                  <Button
                    variant="ghost"
                    size="icon" className="size-6"
                    title="下移"
                    aria-label={`下移 ${n.name}`}
                    disabled={!visibleNeighbour(order, visible, n.id, 1)}
                    onClick={() => shift(n, 1)}
                  >
                    <ChevronDown />
                  </Button>
                  <Button variant="ghost" size="xs" className="px-1" disabled={!canProvision} onClick={() => setInstalling(n)} title="安装 Agent" aria-label="安装 Agent">
                    安装
                  </Button>
                  <Button variant="ghost" size="xs" className="px-1" onClick={() => setEditing(n)} title="编辑服务器" aria-label="编辑服务器">
                    编辑
                  </Button>
                  <Button variant="ghost" size="xs" className="px-1" onClick={() => setBilling(n)} title="续费设置" aria-label="续费设置">
                    续费
                  </Button>
                  <Button variant="ghost" size="icon" className="ml-1.5 size-6" onClick={() => setDeleting(n)} title="删除服务器" aria-label="删除服务器">
                    <Trash2 className="text-destructive" />
                  </Button>
                  </div>
                </TableCell>
                {/* Addresses live only here, never on the public page. */}
                <TableCell>
                  <Addresses node={n} />
                </TableCell>
                <TableCell>
                  {n.online ? (
                    <Badge variant="default" className="font-normal">在线</Badge>
                  ) : n.last_seen === 0 && n.cpu_cores === 0 && n.mem_total === 0 ? (
                    <Badge variant="outline" className="font-normal text-muted-foreground">未接入</Badge>
                  ) : (
                    <Badge variant="secondary" className="font-normal">离线</Badge>
                  )}
                  {!n.public && <Badge variant="outline" className="ml-1 font-normal">不公开</Badge>}
                  {/* Under the badge, not inside it: the column is a tenth of
                      the table and the three do not share one line. */}
                  {!n.online && n.last_seen > 0 && Date.now() / 1000 - n.last_seen >= 60 && (
                    <div className="tnum mt-1 text-xs text-muted-foreground">
                      {uptime(Date.now() / 1000 - n.last_seen)}
                    </div>
                  )}
                </TableCell>
                {/* Counted by the node's own billing rule, as on the public
                    page. */}
                <TableCell className="tnum text-sm">
                  {bytes(monthUsage(n))}
                  <span className="text-muted-foreground">
                    {" / "}{n.traffic_limit > 0 ? bytes(n.traffic_limit) : FOREVER}
                  </span>
                </TableCell>
                <TableCell className="tnum text-sm whitespace-nowrap">
                  {n.price > 0 ? `${money(n.price, n.currency)} / ${CYCLES[n.billing_cycle] ?? n.billing_cycle}` : "免费"}
                </TableCell>
                <TableCell className="text-sm whitespace-nowrap">{n.expires_at || FOREVER}</TableCell>
              </TableRow>
            ))}
            {nodes.length === 0 && (
              <TableRow>
                <TableCell colSpan={6} className="py-10 text-center text-sm text-muted-foreground">
                  还没有服务器，右上角添加
                </TableCell>
              </TableRow>
            )}
            {hasFilter && nodes.length > 0 && !visible.length && (
              <TableRow>
                <TableCell colSpan={6} className="py-10 text-center text-sm text-muted-foreground">
                  <span>没有匹配的服务器</span>
                  <Button
                    size="sm"
                    variant="link"
                    onClick={() => {
                      setQuery("")
                      setGroup("")
                      setStatusFilter("")
                    }}
                  >
                    重置筛选
                  </Button>
                </TableCell>
              </TableRow>
            )}
          </TableBody>
        </Table>
      </Card>

      {batchGroupOpen && (
        <Dialog open onOpenChange={(open) => !open && !batchBusy && setBatchGroupOpen(false)}>
          <DialogContent className="sm:max-w-md">
            <DialogHeader>
              <DialogTitle>批量设置分组（已选 {selected.length} 台）</DialogTitle>
              <DialogDescription>输入已有或新分组名称；留空确认将清空所选服务器的分组。</DialogDescription>
            </DialogHeader>
            <form
              className="space-y-4"
              onSubmit={(e) => {
                e.preventDefault()
                const nextGroup = batchGroupValue.trim()
                setBatchGroupOpen(false)
                void runBatch(
                  nextGroup ? `设分组为「${nextGroup}」` : "清空分组",
                  selected.filter((n) => n.group !== nextGroup),
                  (n) => api(`/nodes/${n.id}`, { method: "PUT", body: JSON.stringify({ group: nextGroup }) }),
                )
              }}
            >
              <Field label="分组名称">
                <Input
                  autoFocus
                  list="node-groups"
                  placeholder="留空则清空分组"
                  value={batchGroupValue}
                  onChange={(e) => setBatchGroupValue(e.target.value)}
                />
              </Field>
              <DialogFooter className="border-t pt-4">
                <Button type="button" variant="ghost" onClick={() => setBatchGroupOpen(false)} disabled={batchBusy}>取消</Button>
                <Button type="submit" disabled={batchBusy}>确认应用</Button>
              </DialogFooter>
            </form>
          </DialogContent>
        </Dialog>
      )}
      {batchDeleteOpen && selected.length > 0 && (
        <ConfirmDialog
          title={`批量删除 ${selected.length} 台服务器？`}
          description={`即将删除：${batchDeletePreview}。历史指标、流量记录和凭证一并删除，不可恢复。`}
          confirmLabel={batchBusy ? "删除中…" : `删除 ${selected.length} 台`}
          busy={batchBusy}
          onClose={() => !batchBusy && setBatchDeleteOpen(false)}
          onConfirm={() =>
            runBatch(
              "删除",
              selected,
              (n) => api(`/nodes/${n.id}`, { method: "DELETE" }),
              { isDelete: true },
            )
          }
        />
      )}

      {creating && (
        <CreateNode
          onClose={() => setCreating(false)}
          onSaved={(node) => { refresh(); setInstalling(node) }}
        />
      )}
      {editing && (
        <NodeForm
          active={!billing}
          node={editing}
          onClose={() => setEditing(null)}
          onSaved={refresh}
          onOpenBilling={() => setBilling(byId.get(editing.id) ?? editing)}
        />
      )}
      {billing && (
        <BillingForm node={billing} onClose={() => setBilling(null)} onSaved={refresh} />
      )}
      {registering && <RegisterDialog site={site} reg={reg} onClose={() => { setRegistering(false); refresh() }} />}

      {installing && (
        <InstallDialog
          node={byId.get(installing.id) ?? installing}
          site={site}
          onClose={() => setInstalling(null)}
          onRotated={refresh}
        />
      )}
      {deleting && (
        <ConfirmDialog
          title={`删除服务器「${deleting.name}」？`}
          description="历史指标、流量记录和凭证一并删除，不可恢复。"
          confirmLabel="删除服务器"
          busy={removing}
          onClose={() => setDeleting(null)}
          onConfirm={remove}
        />
      )}
    </div>
  )
}

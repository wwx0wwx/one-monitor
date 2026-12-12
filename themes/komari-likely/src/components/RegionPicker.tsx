import { useEffect, useRef, useState } from "react"
import { Check, ChevronsUpDown } from "lucide-react"

import { continentLabel } from "@/lib/continents"

/** Sentinel filter key for nodes whose country could not be located. */
export const UNKNOWN_REGION = "__unknown__"

export function regionLabel(key: string): string {
  if (!key) return "洲"
  if (key === UNKNOWN_REGION) return "未定位"
  return continentLabel(key)
}

/** The continents on the page folded into one control: seven pills are still
 *  seven, but a fleet spread across them reads better as continents than as a
 *  wall of country flags. */
export function RegionPicker({ regions, selected, onSelect, countOf, trigger }: {
  regions: string[]
  selected: string
  onSelect: (region: string) => void
  countOf: (region: string) => number
  trigger: string
}) {
  const [open, setOpen] = useState(false)
  const root = useRef<HTMLDivElement>(null)
  // Esc and outside pointerdown close the dropdown without a full-screen
  // click-swallowing blanket, so clicking an adjacent filter pill works on the
  // very first tap.
  useEffect(() => {
    if (!open) return
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return
      e.stopPropagation()
      setOpen(false)
    }
    const onPointerDown = (e: PointerEvent) => {
      if (root.current && !root.current.contains(e.target as Node)) setOpen(false)
    }
    addEventListener("keydown", onKey, true)
    document.addEventListener("pointerdown", onPointerDown, true)
    return () => {
      removeEventListener("keydown", onKey, true)
      document.removeEventListener("pointerdown", onPointerDown, true)
    }
  }, [open])
  return (
    <div ref={root} className="relative">
      <button onClick={() => setOpen((o) => !o)} className={trigger} aria-expanded={open}>
        {regionLabel(selected)}
        <ChevronsUpDown className="size-3 opacity-60" />
      </button>
      {open && (
        <div
          role="listbox"
          aria-label="洲"
          className="absolute top-full left-0 z-30 mt-1 max-h-64 w-44 overflow-auto rounded-lg border bg-popover p-1 text-popover-foreground shadow-lg backdrop-blur-xl"
        >
          {regions.map((r) => (
            <button
              key={r}
              role="option"
              aria-selected={r === selected}
              onClick={() => {
                onSelect(r)
                setOpen(false)
              }}
              className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-xs transition-colors hover:bg-accent hover:text-accent-foreground"
            >
              <span className="truncate">{regionLabel(r)}</span>
              <span className="tnum ml-auto text-muted-foreground">{countOf(r)}</span>
              {r === selected && <Check className="size-3 shrink-0" />}
            </button>
          ))}
        </div>
      )}
    </div>
  )
}

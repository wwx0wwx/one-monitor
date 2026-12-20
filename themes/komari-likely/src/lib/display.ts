import { createContext } from "react"

/** What the status page shows, loaded from `GET /api/themes/komari-likely/config`.
 *  Any unset key falls back to this theme's defaults so `{}` renders the clean
 *  out-of-the-box layout. */
export type Bg = {
  enabled: boolean
  desktop: string
  mobile: string
  opacity: number
  blur: number
  fit: "cover" | "contain"
  /** Where `fit` crops from: a portrait's head lives at `top`. */
  position: "center" | "top" | "bottom" | "left" | "right"
  /** How solid the frosted panels are while the picture is on: 100 is an
   *  opaque card, and at the bottom of the range the picture reads plainly
   *  through -- paired with `cardBlur` for how smeared what shows through is. */
  cardOpacity: number
  cardBlur: number
}

export type Display = {
  costPublic: boolean
  busiest: boolean
  swap: boolean
  speed: boolean
  billing: boolean
  ipCapsule: boolean
  expiring: boolean
  region: boolean
  /** Country flags as pictures fetched from jsDelivr (Twemoji). Off, the
   *  system's own emoji flag stands in and nothing is asked of anyone. */
  flags: boolean
  /** Prices converted at the day's exchange table, fetched from jsDelivr and
   *  open.er-api.com. Off, every price stays in its own currency. */
  fx: boolean
}

export type Layout = {
  /** The page's max width in px; wider screens get more cards per row. */
  contentWidth: number
  /** A picture beside the site name; empty shows the name alone. */
  logo: string
}

export type ThemeSettings = { bg: Bg; display: Display; layout: Layout }

/** Every display key this theme persists under `/api/themes/komari-likely/config`. */
export const THEME_DEFAULTS: Record<string, string> = {
  bg_enabled: "off",
  bg_desktop: "",
  bg_mobile: "",
  bg_opacity: "100",
  bg_blur: "0",
  bg_fit: "cover",
  bg_position: "center",
  card_opacity: "70",
  card_blur: "64",
  content_width: "1400",
  logo_url: "",
  cost_public: "off",
  show_busiest: "on",
  show_swap: "on",
  show_speed: "on",
  show_billing: "on",
  ip_capsule: "off",
  expiring_group: "on",
  region_group: "on",
  flags_cdn: "on",
  fx_api: "on",
}

/** Validates a single `https://` URL without control characters or whitespace. */
export function validHttpsUrl(value: string): boolean {
  if (!value || /\s/.test(value)) return false
  for (let i = 0; i < value.length; i++) {
    const code = value.charCodeAt(i)
    if (code < 0x20 || code === 0x7f) return false
  }
  try {
    const u = new URL(value)
    return u.protocol === "https:" && Boolean(u.hostname)
  } catch {
    return false
  }
}

/** Validates an empty string or a `light|dark` background URL string (max 500 chars). */
export function validBgUrls(value: string): boolean {
  if (value === "") return true
  if (Array.from(value).length > 500) return false
  const parts = value.split("|")
  if (parts.length > 2 || parts.every((p) => p === "")) return false
  return parts.every((p) => p === "" || validHttpsUrl(p))
}

/** Validates URL fields in a settings patch before saving to theme_config. */
export function validateThemePatch(patch: Record<string, string>): string | null {
  for (const key of ["bg_desktop", "bg_mobile"]) {
    if (key in patch && !validBgUrls(patch[key])) {
      return "背景图链接必须以 https:// 开头（支持 亮色|暗色）且不超过 500 字符"
    }
  }
  if ("logo_url" in patch) {
    const v = patch.logo_url
    if (v !== "" && (!validHttpsUrl(v) || Array.from(v).length > 500)) {
      return "Logo 链接必须以 https:// 开头且不超过 500 字符"
    }
  }
  return null
}

/** Merges `patch` into `current` and strips keys that match `THEME_DEFAULTS`
 *  so stored theme_config JSON stays minimal. */
export function themeConfigOverrides(
  current: Record<string, unknown>,
  patch: Record<string, string>,
): Record<string, unknown> {
  const next: Record<string, unknown> = { ...current }
  for (const [k, v] of Object.entries(patch)) {
    if (k in THEME_DEFAULTS && v === THEME_DEFAULTS[k]) delete next[k]
    else next[k] = v
  }
  return next
}

const str = (raw: Record<string, unknown> | undefined, key: string): string | undefined => {
  const v = raw?.[key]
  if (typeof v === "string") return v
  if (typeof v === "number" && Number.isFinite(v)) return String(v)
  return undefined
}

const flag = (raw: Record<string, unknown> | undefined, key: string, fallback: boolean) => {
  const v = raw?.[key]
  if (typeof v === "boolean") return v
  if (typeof v === "string") return v === "on"
  return fallback
}

/** A raw value as a number, defaulting only on absence or nonsense -- `||`
 *  would be wrong here because 0 is a setting the operator can deliberately
 *  choose, and an empty string must fall back rather than becoming Number("") = 0. */
const num = (raw: Record<string, unknown> | undefined, key: string, fallback: number) => {
  const v = raw?.[key]
  if (typeof v === "number") return Number.isFinite(v) ? v : fallback
  if (typeof v !== "string" || v.trim() === "") return fallback
  const n = Number(v)
  return Number.isFinite(n) ? n : fallback
}

export function parseThemeSettings(raw?: Record<string, unknown>): ThemeSettings {
  const desktop = str(raw, "bg_desktop") ?? ""
  const mobile = str(raw, "bg_mobile") ?? ""
  const logo = str(raw, "logo_url") ?? ""
  const pos = str(raw, "bg_position")
  return {
    bg: {
      enabled: flag(raw, "bg_enabled", false),
      desktop: validBgUrls(desktop) ? desktop : "",
      mobile: validBgUrls(mobile) ? mobile : "",
      opacity: Math.min(1, Math.max(0, num(raw, "bg_opacity", 100) / 100)),
      blur: Math.min(20, Math.max(0, num(raw, "bg_blur", 0))),
      fit: str(raw, "bg_fit") === "contain" ? "contain" : "cover",
      position: (["center", "top", "bottom", "left", "right"] as const).includes(pos as never)
        ? (pos as Bg["position"])
        : "center",
      cardOpacity: Math.min(100, Math.max(0, num(raw, "card_opacity", 70))),
      cardBlur: Math.min(64, Math.max(0, num(raw, "card_blur", 64))),
    },
    layout: {
      contentWidth: Math.min(2560, Math.max(1000, num(raw, "content_width", 1400))),
      logo: validHttpsUrl(logo) && Array.from(logo).length <= 500 ? logo : "",
    },
    display: {
      costPublic: flag(raw, "cost_public", false),
      busiest: flag(raw, "show_busiest", true),
      swap: flag(raw, "show_swap", true),
      speed: flag(raw, "show_speed", true),
      billing: flag(raw, "show_billing", true),
      ipCapsule: flag(raw, "ip_capsule", false),
      expiring: flag(raw, "expiring_group", true),
      region: flag(raw, "region_group", true),
      flags: flag(raw, "flags_cdn", true),
      fx: flag(raw, "fx_api", true),
    },
  }
}

/** The display settings in force, for the pieces that render far from the root
 *  -- a flag beside a node's name, a price in a card -- and would otherwise
 *  take them as a prop through every layer between. */
export const DisplayContext = createContext<Display>(parseThemeSettings(undefined).display)

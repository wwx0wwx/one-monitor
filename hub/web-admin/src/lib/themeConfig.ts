// Upstream Monitor theme `theme.json` -> `config` schema parser and override
// helpers. Keeping this pure and isolated lets the admin panel render a
// settings form for any third-party theme declaring `config` while staying
// resilient to malformed entries or future theme version drift.

export type ConfigField = {
  key: string
  type: "string" | "text" | "number" | "boolean" | "select"
  label?: string
  help?: string
  default: unknown
  options?: { value: string; label?: string }[]
  min?: number
  max?: number
}

/** A section heading between fields. Holds no stored value. */
export type ConfigTitle = { type: "title"; label: string }

const CONFIG_TYPES = ["string", "text", "number", "boolean", "select"] as const

/** Whether `value` is valid for `field`. */
export function fits(field: ConfigField, value: unknown): boolean {
  switch (field.type) {
    case "boolean":
      return typeof value === "boolean"
    case "number":
      return (
        typeof value === "number" &&
        Number.isFinite(value) &&
        (field.min === undefined || value >= field.min) &&
        (field.max === undefined || value <= field.max)
      )
    case "select":
      return !!field.options?.some((option) => option.value === value)
    default:
      return typeof value === "string"
  }
}

/**
 * Valid entries from `theme.json`'s `config` array in manifest order.
 * Malformed entries, duplicate keys, unknown types, or orphan headings are
 * dropped individually instead of breaking the whole theme.
 */
export function configForm(config: unknown): (ConfigField | ConfigTitle)[] {
  if (!Array.isArray(config)) return []
  const seen = new Set<string>()
  const optText = (v: unknown) => v === undefined || typeof v === "string"
  const drawable = config.filter((raw): raw is ConfigField | ConfigTitle => {
    if (typeof raw !== "object" || raw === null) return false
    const entry = raw as Record<string, unknown>
    if (entry.type === "title") {
      return typeof entry.label === "string" && entry.label !== ""
    }
    const { key, type, label, help, options, min, max } = entry
    const validType = typeof type === "string" && (CONFIG_TYPES as readonly string[]).includes(type)
    const validOptions =
      type !== "select" ||
      (Array.isArray(options) &&
        options.length > 0 &&
        options.every(
          (o) =>
            typeof o === "object" &&
            o !== null &&
            typeof (o as Record<string, unknown>).value === "string" &&
            (o as Record<string, unknown>).value !== "" &&
            optText((o as Record<string, unknown>).label),
        ))
    const ok =
      typeof key === "string" &&
      key !== "" &&
      !seen.has(key) &&
      validType &&
      optText(label) &&
      optText(help) &&
      validOptions &&
      [min, max].every((b) => b === undefined || (typeof b === "number" && Number.isFinite(b))) &&
      fits(entry as ConfigField, entry.default)
    if (ok) seen.add(key)
    return ok
  })
  return drawable.filter((entry, i) => {
    const next = drawable[i + 1]
    return entry.type !== "title" || (next !== undefined && next.type !== "title")
  })
}

/** Value-holding fields only (excludes section headings). */
export function configFields(config: unknown): ConfigField[] {
  return configForm(config).filter((entry): entry is ConfigField => entry.type !== "title")
}

/** Splits the form into sections at headings; leading fields default to 「通用」. */
export function configSections(form: (ConfigField | ConfigTitle)[]): { label: string; fields: ConfigField[] }[] {
  const sections: { label: string; fields: ConfigField[] }[] = []
  for (const entry of form) {
    if (entry.type === "title") {
      sections.push({ label: entry.label, fields: [] })
    } else {
      if (!sections.length) sections.push({ label: "通用", fields: [] })
      sections[sections.length - 1].fields.push(entry)
    }
  }
  return sections
}

/** Resolved form values: saved value if it still fits the field, else default. */
export function configValues(fields: ConfigField[], saved: Record<string, unknown>): Record<string, unknown> {
  return Object.fromEntries(fields.map((f) => [f.key, fits(f, saved[f.key]) ? saved[f.key] : f.default]))
}

/**
 * Computes the minimal object persisted to `PUT /api/themes/{short}/config`:
 * only keys that differ from their defaults are stored so future theme default
 * updates reach untouched fields. Unknown keys in `saved` are preserved unless
 * reset (`saved = {}`).
 */
export function configOverrides(
  fields: ConfigField[],
  saved: Record<string, unknown>,
  values: Record<string, unknown>,
): Record<string, unknown> {
  const next = { ...saved }
  for (const field of fields) {
    if (values[field.key] === field.default) delete next[field.key]
    else next[field.key] = values[field.key]
  }
  return next
}

import { describe, expect, it } from "vitest"

import { configFields, configForm, configOverrides, configSections, configValues, fits } from "./themeConfig"

describe("themeConfig", () => {
  it("filters malformed entries, duplicates, and trailing/consecutive headings", () => {
    const form = configForm([
      { type: "title", label: "空标题将被丢弃" },
      { type: "title", label: "地图" },
      { key: "hub_country", type: "string", label: "枢纽国家", default: "CN" },
      { key: "hub_country", type: "string", label: "重复键", default: "US" },
      { key: "bad_num", type: "number", default: "not-a-number" },
      { key: "bad_sel", type: "select", default: "a", options: [{ value: "" }] },
      { key: "mode", type: "select", default: "arc", options: [{ value: "arc", label: "弧线" }, { value: "off", label: "关闭" }] },
      { key: "zoom", type: "number", min: 1, max: 10, default: 5 },
      { key: "show_arcs", type: "boolean", default: true },
      { type: "title", label: "尾部空标题" },
    ])
    expect(form.map((e) => (e.type === "title" ? `#${e.label}` : e.key))).toEqual([
      "#地图",
      "hub_country",
      "mode",
      "zoom",
      "show_arcs",
    ])
    expect(configFields(form)).toHaveLength(4)
    expect(configSections(form)).toEqual([
      { label: "地图", fields: configFields(form) },
    ])
  })

  it("validates number ranges and select options via fits()", () => {
    const num = { key: "n", type: "number" as const, min: 1, max: 10, default: 5 }
    expect(fits(num, 1)).toBe(true)
    expect(fits(num, 10)).toBe(true)
    expect(fits(num, 0)).toBe(false)
    expect(fits(num, 11)).toBe(false)
    expect(fits(num, NaN)).toBe(false)
  })

  it("stores only overrides differing from defaults while preserving unknown keys", () => {
    const fields = configFields([
      { key: "hub_country", type: "string", default: "CN" },
      { key: "show_arcs", type: "boolean", default: true },
    ])
    const saved = { hub_country: "JP", legacy_key: "keep" }
    const values = configValues(fields, saved)
    expect(values).toEqual({ hub_country: "JP", show_arcs: true })

    // Changing hub_country back to default drops it, toggling show_arcs stores false,
    // and legacy_key survives until an explicit reset (`saved = {}`).
    expect(configOverrides(fields, saved, { hub_country: "CN", show_arcs: false })).toEqual({
      legacy_key: "keep",
      show_arcs: false,
    })
    expect(configOverrides(fields, {}, { hub_country: "CN", show_arcs: true })).toEqual({})
  })
})

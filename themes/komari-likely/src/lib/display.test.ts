import { expect, test } from "vitest"
import { parseThemeSettings, themeConfigOverrides, validateThemePatch, validBgUrls } from "./display.ts"

// The visitor-IP capsule is off unless the operator asks for it: on, the
// theme's browser tells api.ip.sb every visitor's address.
test("the visitor-IP capsule is off unless the operator asks for it", () => {
  expect(parseThemeSettings({}).display.ipCapsule).toBe(false)
  expect(parseThemeSettings({ ip_capsule: "on" }).display.ipCapsule).toBe(true)
  expect(parseThemeSettings({ ip_capsule: "off" }).display.ipCapsule).toBe(false)
  expect(parseThemeSettings({ ip_capsule: true }).display.ipCapsule).toBe(true)
})

// Clamp guards for the numeric display keys, so a hand-edited row cannot push
// a slider's value outside the range the slider itself enforces.
test("numeric display keys clamp to the range their slider enforces", () => {
  const clamped = parseThemeSettings({ bg_opacity: "500", card_blur: "-40", content_width: "99999" })
  expect(clamped.bg.opacity).toBe(1)
  expect(clamped.bg.cardBlur).toBe(0)
  expect(clamped.layout.contentWidth).toBe(2560)
})

// Empty strings fall back to defaults rather than reading as Number("") = 0,
// while explicit 0 / "0" stands.
test("an empty value falls back to the default rather than reading as 0", () => {
  const blank = parseThemeSettings({ card_blur: "", bg_opacity: "   ", content_width: "" })
  expect(blank.bg.cardBlur).toBe(64)
  expect(blank.bg.opacity).toBe(1)
  expect(blank.layout.contentWidth).toBe(1400)
  expect(parseThemeSettings({ card_blur: "0" }).bg.cardBlur).toBe(0)
  expect(parseThemeSettings({ card_blur: 0 }).bg.cardBlur).toBe(0)
})

// Third-party requests stay on by default and can be toggled off.
test("the flag pictures and the exchange table can be kept from asking a third party", () => {
  expect(parseThemeSettings({}).display.flags).toBe(true)
  expect(parseThemeSettings({ flags_cdn: "off" }).display.flags).toBe(false)
  expect(parseThemeSettings({}).display.fx).toBe(true)
  expect(parseThemeSettings({ fx_api: "off" }).display.fx).toBe(false)
})

test("background light|dark URLs and logo validate strictly as https://", () => {
  expect(validBgUrls("")).toBe(true)
  expect(validBgUrls("https://ok.example/a.png|https://ok.example/b.png")).toBe(true)
  expect(validBgUrls("https://ok.example/a.png|http://bad.example/b.png")).toBe(false)
  expect(validBgUrls("javascript:alert(1)")).toBe(false)
  expect(validateThemePatch({ bg_desktop: "http://bad.example/a.png" })).not.toBeNull()
  expect(validateThemePatch({ logo_url: "https://ok.example/logo.svg" })).toBeNull()
  expect(parseThemeSettings({ bg_desktop: "javascript:alert(1)", logo_url: "http://bad.example/l.png" }).bg.desktop).toBe("")
  expect(parseThemeSettings({ logo_url: "http://bad.example/l.png" }).layout.logo).toBe("")
})

test("themeConfigOverrides persists only non-default values", () => {
  const first = themeConfigOverrides({}, { bg_enabled: "on", bg_desktop: "https://ok.example/a.png", bg_opacity: "100" })
  expect(first).toEqual({ bg_enabled: "on", bg_desktop: "https://ok.example/a.png" })
  const back = themeConfigOverrides(first, { bg_enabled: "off" })
  expect(back).toEqual({ bg_desktop: "https://ok.example/a.png" })
})

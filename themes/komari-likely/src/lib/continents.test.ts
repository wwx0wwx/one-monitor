import { expect, test } from "vitest"

import { CONTINENTS, CONTINENT_ORDER, COUNTRY_CODES, continentLabel, continentOf } from "./continents.ts"

test("every country code the table knows folds into one of the seven continents", () => {
  expect(COUNTRY_CODES.length).toBeGreaterThan(200)
  expect(new Set(COUNTRY_CODES).size).toBe(COUNTRY_CODES.length)
  for (const code of COUNTRY_CODES) {
    const continent = continentOf(code)
    expect(CONTINENT_ORDER, `${code} should map to a known continent`).toContain(continent)
  }
})

test("representative codes land on the continent they belong to", () => {
  expect(continentOf("CN")).toBe("AS")
  expect(continentOf("JP")).toBe("AS")
  expect(continentOf("TR")).toBe("AS")
  expect(continentOf("RU")).toBe("EU")
  expect(continentOf("FR")).toBe("EU")
  expect(continentOf("XK")).toBe("EU")
  expect(continentOf("US")).toBe("NA")
  expect(continentOf("CA")).toBe("NA")
  expect(continentOf("BR")).toBe("SA")
  expect(continentOf("AR")).toBe("SA")
  expect(continentOf("ZA")).toBe("AF")
  expect(continentOf("EG")).toBe("AF")
  expect(continentOf("AU")).toBe("OC")
  expect(continentOf("NZ")).toBe("OC")
  expect(continentOf("AQ")).toBe("AN")
})

test("an unknown or empty country code names no continent", () => {
  expect(continentOf("")).toBe("")
  expect(continentOf("XX")).toBe("")
  expect(continentOf("cn")).toBe("")
})

test("the seven continents keep their order and their labels", () => {
  expect(CONTINENT_ORDER).toEqual(["AS", "EU", "NA", "SA", "AF", "OC", "AN"])
  expect(new Set(CONTINENTS.map((c) => c.label)).size).toBe(CONTINENTS.length)
  for (const { key, label } of CONTINENTS) {
    expect(continentLabel(key)).toBe(label)
  }
  expect(continentLabel("__unknown__")).toBe("__unknown__")
})

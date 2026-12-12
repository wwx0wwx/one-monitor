/**
 * A country code as the hub reports it, folded into one of the seven
 * continents.
 *
 * The hub only ever hands back an uppercase ISO 3166-1 alpha-2 code, or an
 * empty string when it could not place the address. The table below is the
 * whole of that alphabet, plus `XK` (Kosovo), which some GeoIP providers
 * answer even though ISO has not assigned it a code.
 *
 * The mapping is static on purpose: no request leaves the page, and no
 * dependency has to be shipped for the sake of a list that changes only when
 * a country is created or reclassified. Where a country spans two continents,
 * the UN geoscheme's pick stands (`TR` → Asia, `RU` → Europe).
 */

export const CONTINENTS = [
  { key: "AS", label: "亚洲 (AS)" },
  { key: "EU", label: "欧洲 (EU)" },
  { key: "NA", label: "北美洲 (NA)" },
  { key: "SA", label: "南美洲 (SA)" },
  { key: "AF", label: "非洲 (AF)" },
  { key: "OC", label: "大洋洲 (OC)" },
  { key: "AN", label: "南极洲 (AN)" },
] as const

export type ContinentKey = (typeof CONTINENTS)[number]["key"]

/** The continents in the order they appear in the picker. */
export const CONTINENT_ORDER: readonly ContinentKey[] = CONTINENTS.map((c) => c.key)

/** The label a continent's key renders as, or the key itself when unknown. */
export function continentLabel(key: string): string {
  return CONTINENTS.find((c) => c.key === key)?.label ?? key
}

const ASIA = [
  "AE", "AF", "AM", "AZ", "BD", "BH", "BN", "BT", "CN", "GE", "HK", "ID", "IL", "IN",
  "IQ", "IR", "JO", "JP", "KG", "KH", "KP", "KR", "KW", "KZ", "LA", "LB", "LK", "MM",
  "MN", "MO", "MV", "MY", "NP", "OM", "PH", "PK", "PS", "QA", "SA", "SG", "SY", "TH",
  "TJ", "TL", "TM", "TR", "TW", "UZ", "VN", "YE",
]
const EUROPE = [
  "AD", "AL", "AT", "AX", "BA", "BE", "BG", "BY", "CH", "CY", "CZ", "DE", "DK", "EE",
  "ES", "FI", "FO", "FR", "GB", "GG", "GI", "GR", "HR", "HU", "IE", "IM", "IS", "IT",
  "JE", "LI", "LT", "LU", "LV", "MC", "MD", "ME", "MK", "MT", "NL", "NO", "PL", "PT",
  "RO", "RS", "RU", "SE", "SI", "SJ", "SK", "SM", "UA", "VA", "XK",
]
const AFRICA = [
  "AO", "BF", "BI", "BJ", "BW", "CD", "CF", "CG", "CI", "CM", "CV", "DJ", "DZ", "EG",
  "EH", "ER", "ET", "GA", "GH", "GM", "GN", "GQ", "GW", "IO", "KE", "KM", "LR", "LS",
  "LY", "MA", "MG", "ML", "MR", "MU", "MW", "MZ", "NA", "NE", "NG", "RE", "RW", "SC",
  "SD", "SH", "SL", "SN", "SO", "SS", "ST", "SZ", "TD", "TG", "TN", "TZ", "UG", "YT",
  "ZA", "ZM", "ZW",
]
const NORTH_AMERICA = [
  "AG", "AI", "AW", "BB", "BL", "BM", "BQ", "BS", "BZ", "CA", "CR", "CU", "CW", "DM",
  "DO", "GD", "GL", "GP", "GT", "HN", "HT", "JM", "KN", "KY", "LC", "MF", "MQ", "MS",
  "MX", "NI", "PA", "PM", "PR", "SV", "SX", "TC", "TT", "UM", "US", "VC", "VG", "VI",
]
const SOUTH_AMERICA = ["AR", "BO", "BR", "CL", "CO", "EC", "FK", "GF", "GY", "PE", "PY", "SR", "UY", "VE"]
const OCEANIA = [
  "AS", "AU", "CC", "CK", "CX", "FJ", "FM", "GU", "KI", "MH", "MP", "NC", "NF", "NR",
  "NU", "NZ", "PF", "PG", "PN", "PW", "SB", "TK", "TO", "TV", "VU", "WF", "WS",
]
const ANTARCTICA = ["AQ", "BV", "GS", "HM", "TF"]

/** Every country code the table knows about, in one sorted list. */
export const COUNTRY_CODES: readonly string[] = [
  ...ASIA, ...EUROPE, ...AFRICA, ...NORTH_AMERICA, ...SOUTH_AMERICA, ...OCEANIA, ...ANTARCTICA,
].sort()

const BY_COUNTRY = new Map<string, ContinentKey>(
  [
    ...ASIA.map((code) => [code, "AS"] as const),
    ...EUROPE.map((code) => [code, "EU"] as const),
    ...AFRICA.map((code) => [code, "AF"] as const),
    ...NORTH_AMERICA.map((code) => [code, "NA"] as const),
    ...SOUTH_AMERICA.map((code) => [code, "SA"] as const),
    ...OCEANIA.map((code) => [code, "OC"] as const),
    ...ANTARCTICA.map((code) => [code, "AN"] as const),
  ],
)

/** The continent a country code belongs to, or `""` when it does not name one. */
export function continentOf(country: string): ContinentKey | "" {
  return BY_COUNTRY.get(country) ?? ""
}

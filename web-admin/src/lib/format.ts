const UNITS = ["B", "KB", "MB", "GB", "TB", "PB"]

const unitOf = (n: number, base: number) => Math.min(Math.floor(Math.log(n) / Math.log(base)), UNITS.length - 1)

/**
 * 1024-based, as VPS dashboards and `df` report bytes, but labelled MB/GB the way
 * `df -h` and hosting plans write them. Three significant digits by default.
 * `base` 1000 writes a node's traffic the way a provider counting in thousands
 * does (its `traffic_base`). Kept in step with the theme's copy of this file.
 */
export function bytes(n: number, digits?: number, base = 1024): string {
  // `< 1` rather than `< 0`: a fraction of a byte puts `unitOf` at -1 and prints
  // "512 undefined".
  if (!n || n < 1) return "0 B"
  const i = unitOf(n, base)
  const v = n / base ** i
  return `${v.toFixed(i === 0 ? 0 : (digits ?? (v >= 100 ? 0 : v >= 10 ? 1 : 2)))} ${UNITS[i]}`
}

export function uptime(seconds: number): string {
  if (!seconds) return "—"
  const d = Math.floor(seconds / 86400)
  const h = Math.floor((seconds % 86400) / 3600)
  const m = Math.floor((seconds % 3600) / 60)
  return d > 0 ? `${d} 天 ${h} 小时` : h > 0 ? `${h} 小时 ${m} 分` : `${m} 分`
}

/**
 * No expiry and no traffic cap are both rendered as the absence of a ceiling.
 * U+221E rather than the emoji, which arrives as a coloured tile from whatever
 * font the browser provides; this inherits the text colour and size.
 */
export const FOREVER = "∞"

const MONEY = new Map<string, Intl.NumberFormat>()

/**
 * A price as zh-CN writes it: ¥12.00, US$12.00, HK$12.00, JP¥1,200, and the code
 * ahead of the amount where the locale has no symbol, as in SGD 12.00. The
 * locale is fixed so the figure does not vary with the browser's language, and
 * so JPY reads JP¥, apart from CNY. Fractions stop at two places, the precision
 * the price is entered in, not at the currency's minor unit: rounding to whole
 * yen would show a price of 0.4 as JP¥0. A formatter costs about 100 µs to
 * build, hence one per currency.
 */
export function money(amount: number, currency: string): string {
  try {
    let format = MONEY.get(currency)
    if (!format) {
      format = new Intl.NumberFormat("zh-CN", { style: "currency", currency, maximumFractionDigits: 2 })
      MONEY.set(currency, format)
    }
    return format.format(amount)
  } catch {
    // Intl throws on anything but three letters, which hubs before 1.3.1 stored
    // unchecked when written through the API.
    return `${currency} ${amount.toFixed(2)}`.trim()
  }
}

/** An offset in seconds as the hub writes it: UTC+08:00, UTC-03:30. */
export function utcOffset(seconds: number): string {
  const m = Math.round(Math.abs(seconds) / 60)
  return `UTC${seconds < 0 ? "-" : "+"}${String(Math.floor(m / 60)).padStart(2, "0")}:${String(m % 60).padStart(2, "0")}`
}

/** This browser's offset now, in seconds east of UTC, as the hub reports its own. */
export const browserOffset = () => -new Date().getTimezoneOffset() * 60

/** This browser's IANA zone, or "" where it does not say. */
export const browserZone = () => Intl.DateTimeFormat().resolvedOptions().timeZone ?? ""

/**
 * The name in `zones`, the hub's list, for the zone the browser calls `zone`. Chrome reports ICU's
 * names (Asia/Calcutta for Asia/Kolkata), which the hub's tzdata may not hold; the browser's own
 * reading of each listed name finds the one it means. A zone the list lacks keeps its name, for the
 * hub to check.
 */
export function hubZoneName(zone: string, zones: string[]): string {
  if (!zone || zones.includes(zone)) return zone
  const read = (z: string) => {
    try {
      return new Intl.DateTimeFormat("en-US", { timeZone: z }).resolvedOptions().timeZone
    } catch {
      return undefined
    }
  }
  const meant = read(zone)
  return (meant && zones.find((z) => read(z) === meant)) || zone
}

/** The IANA zones the browser knows; an older browser without the list offers none. */
export function zoneNames(): string[] {
  try {
    return Intl.supportedValuesOf("timeZone")
  } catch {
    return []
  }
}

// One formatter per zone, kept, and null for a name the browser does not know:
// building one is most of the cost, about 0.1 ms each, so building them afresh
// would take 26-44 ms per opening for 418 zones against 3 ms reusing them
// (node, 2026-11-29). Each call still reads the offset at that moment.
const OFFSET_FORMATS = new Map<string, Intl.DateTimeFormat | null>()

/** A zone's offset now, as `utcOffset` writes it; undefined for a name the browser does not know. */
export function zoneOffset(zone: string): string | undefined {
  let format = OFFSET_FORMATS.get(zone)
  if (format === undefined) {
    try {
      format = new Intl.DateTimeFormat("en-US", { timeZone: zone, timeZoneName: "longOffset" })
    } catch {
      format = null
    }
    OFFSET_FORMATS.set(zone, format)
  }
  if (!format) return undefined
  const name = format
    .formatToParts(new Date())
    .find((p) => p.type === "timeZoneName")?.value
  // "GMT+08:00", or a bare "GMT" at zero.
  return name?.replace(/^GMT$/, "GMT+00:00").replace("GMT", "UTC")
}

/** Seconds from midnight as HH:MM:SS, and back; an empty or malformed box is midnight. */
export const clockTime = (seconds: number) =>
  [seconds / 3600, (seconds % 3600) / 60, seconds % 60].map((n) => String(Math.floor(n)).padStart(2, "0")).join(":")
export function clockSeconds(text: string): number {
  const [h = 0, m = 0, s = 0] = text.split(":").map(Number)
  return [h, m, s].every(Number.isInteger) ? h * 3600 + m * 60 + s : 0
}

// The hub stores these lengths under a name and any other as `<n>m`.
const NAMED_CYCLES: Record<string, number> = { monthly: 1, quarterly: 3, semiannual: 6, yearly: 12, biennial: 24, triennial: 36 }

/** A billing cycle in months: 0 for one-off, NaN when unrecognized. */
export function cycleMonths(cycle: string): number {
  return cycle === "once" ? 0 : NAMED_CYCLES[cycle] ?? Number(/^(\d+)m$/.exec(cycle)?.[1])
}

/** `date` (YYYY-MM-DD) plus whole months, a shorter month clamping to its last day as the hub's roll-over does. */
export function addMonths(date: string, months: number): string {
  const [y, m, d] = date.split("-").map(Number)
  const at = new Date(0)
  // Day 0 of the following month is the last day of the target one.
  // setUTCFullYear, since Date.UTC would read a year below 100 as 19xx.
  at.setUTCFullYear(y, m + months, 0)
  at.setUTCDate(Math.min(d, at.getUTCDate()))
  return at.toISOString().slice(0, 10)
}

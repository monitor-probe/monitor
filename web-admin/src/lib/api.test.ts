/// <reference types="node" />
import assert from "node:assert/strict"
import { badIfaceName, behind, byName, changes, configFields, configForm, configOverrides, configSections, configValues, currentIface, fits, GIB, gbOf, groupsOf, ifaceChoice, ifaceSpec, inGroup, keepOrder, loopbackOrigin, outdatedAgents, provisioningSite, provisionRefusal, shortAddress, trafficCorrection, upload, CHUNK } from "./api.ts"
import { addMonths, bytes, clockSeconds, clockTime, hubZoneName, utcOffset, zoneOffset } from "./format.ts"

// The same results as the hub's roll-over, which uses chrono's checked_add_months.
assert.equal(addMonths("2026-11-20", 1), "2026-12-20")
assert.equal(addMonths("2026-12-31", 2), "2027-02-28")
assert.equal(addMonths("2028-01-31", 1), "2028-02-29")
assert.equal(addMonths("2026-03-10", 60), "2031-03-10")
assert.equal(addMonths("2026-12-15", 12), "2027-12-15")
assert.equal(addMonths("0026-11-20", 1), "0026-12-20")
// The reset time travels as seconds from midnight; the box shows it to the second.
assert.equal(clockTime(8 * 3600 + 30 * 60 + 17), "08:30:17")
assert.equal(clockSeconds("08:30:17"), 30617)
assert.equal(clockSeconds("23:59"), 86340, "a browser dropping :00 seconds")
assert.equal(clockSeconds(""), 0)
// Written as the hub's log line writes them.
assert.equal(utcOffset(5 * 3600 + 45 * 60), "UTC+05:45")
assert.equal(utcOffset(-(3 * 3600 + 30 * 60)), "UTC-03:30")
assert.equal(utcOffset(0), "UTC+00:00")
// Twice: the second pass reads the kept formatters, and the kept null for a name the browser does not know.
for (let i = 0; i < 2; i++) {
  assert.equal(zoneOffset("Asia/Kathmandu"), "UTC+05:45")
  assert.equal(zoneOffset("UTC"), "UTC+00:00")
  assert.equal(zoneOffset("Nowhere/Gone"), undefined)
}
// Chrome's ICU name for this browser's zone, offered as the name the hub lists.
assert.equal(hubZoneName("Asia/Calcutta", ["UTC", "Asia/Colombo", "Asia/Kolkata"]), "Asia/Kolkata")
assert.equal(hubZoneName("Asia/Shanghai", ["UTC", "Asia/Shanghai"]), "Asia/Shanghai")
assert.equal(hubZoneName("Europe/Amsterdam", ["UTC", "Europe/Brussels"]), "Europe/Amsterdam", "not listed, kept for the hub to check")
assert.equal(hubZoneName("", ["UTC"]), "")
assert.deepEqual(changes({ public: true, price: 5 }, { price: 20 }), { price: 20 })
assert.deepEqual(changes({ total_rx: "100", month_tx: "2" }, { total_rx: "100", month_tx: "3" }), { month_tx: "3" })
assert.deepEqual(changes({ expires_at: "2030-01-01" as string | null }, { expires_at: null }), { expires_at: null })
assert.equal(provisioningSite("https://monitor.example.com:8443/"), "https://monitor.example.com:8443")
for (const site of ["http://monitor.example.com", "https://127.0.0.1", "https://[::1]", "https://2130706433", "https://0x7f000001", "https://localhost", "https://user@monitor.example.com", "https://monitor.example.com/path"]) {
  assert.equal(provisioningSite(site), "", site)
}
// A tunnelled panel: the hub allows it alongside --site, so the panel must read
// the same addresses as loopback, and a name merely beginning with one as not.
for (const origin of ["http://127.0.0.1:9911", "http://localhost:9911", "http://[::1]:9911", "https://127.0.0.1"]) {
  assert.equal(loopbackOrigin(origin), true, origin)
}
for (const origin of ["https://monitor.example.com", "http://127.0.0.1.example.com", "ftp://127.0.0.1", "nonsense"]) {
  assert.equal(loopbackOrigin(origin), false, origin)
}
// The refusal names the cause the operator can act on, as the hub decides it.
// A loopback --site is a bad --site, not a missing one.
for (const [origin, site, cause] of [
  ["https://monitor.example.com", "", ""],
  ["https://monitor.example.com", "https://hub.example.com", ""],
  ["http://127.0.0.1:9911", "https://hub.example.com", ""],
  ["http://127.0.0.1:9911", "", "加 --site"],
  ["http://127.0.0.1:9911", "http://127.0.0.1:28080", "不是 https 域名"],
  ["https://monitor.example.com", "https://198.51.100.1", "不是 https 域名"],
  ["http://198.51.100.1:28080", "https://hub.example.com", "请通过 HTTPS 域名"],
]) {
  const refusal = provisionRefusal(origin, site)
  assert.ok(cause ? refusal.includes(cause) : refusal === "", `${origin} ${site}: ${refusal}`)
}
// A node that never reported carries no version, an unreachable GitHub leaves no
// published one, and a locally built agent ahead of the release is not one to
// upgrade: none of the three is an upgrade to offer.
const fleet = [{ agent_version: "1.1.0" }, { agent_version: "1.0.9" }, { agent_version: "" }, { agent_version: "1.1.1" }]
assert.deepEqual(outdatedAgents(fleet, "1.1.0"), [{ agent_version: "1.0.9" }])
assert.deepEqual(outdatedAgents(fleet, ""), [])
assert.deepEqual(outdatedAgents([{ agent_version: "1.2" }], "1.2.0"), [])
assert.deepEqual(outdatedAgents([{ agent_version: "1.2.0-dev" }], "1.2.0"), [{ agent_version: "1.2.0-dev" }])
// The hub's own version goes through the same comparison.
assert.equal(behind("1.2.0", "1.10.0"), true)
assert.equal(behind("1.3.0", "1.2.0"), false)
assert.equal(behind("1.2.0", ""), false)

// An emptied traffic field means the counter is not to be corrected. Sent as 0
// it would clear a lifetime total, which must never decrease.
const shown = { total_rx: "1.5", total_tx: "2", month_rx: "0.25", month_tx: "1" }
assert.deepEqual(trafficCorrection(shown, { ...shown, total_rx: "" }, GIB), {})
assert.deepEqual(trafficCorrection(shown, { ...shown, total_rx: "   " }, GIB), {})
assert.deepEqual(trafficCorrection(shown, { ...shown, total_rx: "0" }, GIB), { total_rx: 0 })
assert.deepEqual(trafficCorrection(shown, { ...shown, total_tx: "3" }, GIB), { total_tx: 3 * GIB })
assert.deepEqual(trafficCorrection(shown, shown, GIB), {})
// A provider counting in thousands: its GB is 10⁹ bytes, and so is what it shows.
assert.equal(gbOf(1000), 1e9)
assert.equal(gbOf(1024), GIB)
assert.deepEqual(trafficCorrection(shown, { ...shown, total_tx: "3" }, gbOf(1000)), { total_tx: 3e9 })
assert.equal(bytes(1e12, undefined, 1000), "1.00 TB")
assert.equal(bytes(1e12), "931 GB")
// A long IPv6 keeps two groups each side; short ones and IPv4 are left whole,
// and a :: in what is kept survives.
assert.equal(shortAddress("2605:52c0:1:ca9:be24:11ff:fe84:2c48"), "2605:52c0…fe84:2c48")
assert.equal(shortAddress("2604:a880:800:10::7a1:e001"), "2604:a880…7a1:e001")
assert.equal(shortAddress("2a0e:1d80:ffff:ffff::1234"), "2a0e:1d80…ffff::1234")
assert.equal(shortAddress("2001:db8:1054:84::a4"), "2001:db8:1054:84::a4")
assert.equal(shortAddress("203.0.113.84"), "203.0.113.84")
console.log("partial edits, traffic corrections and provisioning checks passed")

// --iface from the two lists the install dialogs show, and back.
assert.equal(ifaceSpec({ only: " eth1, pppoe-wan ", skip: "" }), "eth1,pppoe-wan")
assert.equal(ifaceSpec({ only: "", skip: "vxlan100, nebula1" }), "-vxlan100,-nebula1")
assert.equal(ifaceSpec({ only: "enp1s0", skip: "enp5s0" }), "enp1s0,-enp5s0")
assert.equal(ifaceSpec({ only: "", skip: "" }), "", "both empty restores the default rules")
// Each of these the agent would refuse, or would match nothing without a word.
for (const bad of ["eth0 eth1", "eth*", "-eth0", "eth0;reboot", "eth0'"]) {
  assert.equal(ifaceSpec({ only: bad, skip: "" }), null, bad)
  assert.equal(ifaceSpec({ only: "", skip: bad }), null, bad)
}
// The dialog names the offender and marks the field it sits in.
assert.deepEqual(badIfaceName({ only: "eth0", skip: "vxlan100, eth*" }), { list: "skip", name: "eth*" })
assert.equal(badIfaceName({ only: "eth0", skip: "vxlan100" }), undefined)
assert.deepEqual(ifaceChoice("eth1,-vxlan100,pppoe-wan"), { only: "eth1,pppoe-wan", skip: "vxlan100" })
assert.equal(ifaceSpec(ifaceChoice("enp1s0,-enp5s0")), "enp1s0,-enp5s0")
// A node not reporting tells nothing; an agent predating --iface runs the default rules.
assert.equal(currentIface({ metrics: null }), undefined)
assert.equal(currentIface({ metrics: {} as never }), "")
assert.equal(currentIface({ metrics: { iface: "eth1,-eth0" } as never }), "eth1,-eth0")

// Groups follow the node order, and the filter keeps ungrouped nodes apart from
// a group whose name merely resembles a sentinel.
const fleet2 = [{ group: "东京" }, { group: "" }, { group: "none" }, { group: "东京" }, {}]
assert.deepEqual(groupsOf(fleet2), ["东京", "none"])
assert.equal(inGroup(fleet2, "all").length, 5)
assert.equal(inGroup(fleet2, "none").length, 2)
assert.deepEqual(inGroup(fleet2, "=none"), [{ group: "none" }])
assert.equal(inGroup(fleet2, "=东京").length, 2)

// A theme's form: malformed fields drop out one by one, a saved value the field
// can no longer hold shows the default, and only changes from a default are stored.
const entries = [
  { type: "title", label: "外观" },
  { key: "notice", type: "text", default: "" },
  { key: "layout", type: "select", default: "grid", options: [{ value: "grid" }, { value: "table" }] },
  { key: "refresh", type: "number", default: 5, min: 1, max: 60 },
  { key: "dark", type: "boolean", default: false },
  { key: "notice", type: "string", default: "duplicate" },
  { key: "odd", type: "color", default: "#000" },
  { key: "bare", type: "select", default: "a" },
  { key: "blank", type: "select", default: "", options: [{ value: "" }, { value: "a" }] },
  { key: "wrong", type: "boolean", default: "yes" },
  { key: "range", type: "number", default: 0, min: 1 },
  { key: "i18n", type: "string", default: "", label: { zh: "公告", en: "Notice" } },
  { key: "hinted", type: "boolean", default: true, help: 1 },
  { key: "labelled", type: "select", default: "a", options: [{ value: "a", label: { zh: "甲" } }] },
  "not a field",
  { type: "title" },
  { type: "title", label: "空" },
  { type: "title", label: "末尾" },
]
assert.deepEqual(configForm(entries).map((f) => (f.type === "title" ? `# ${f.label}` : f.key)), ["# 外观", "notice", "layout", "refresh", "dark"])
const form = configFields(entries)
assert.deepEqual(form.map((f) => f.key), ["notice", "layout", "refresh", "dark"])
assert.deepEqual(configFields({ notice: "x" }), [])
const saved = { layout: "cards", refresh: 10, legacy: 1 }
const initial = configValues(form, saved)
assert.deepEqual(initial, { notice: "", layout: "grid", refresh: 10, dark: false })
assert.equal(fits(form[2], 61), false)
assert.deepEqual(configOverrides(form, saved, { ...initial, refresh: 5, dark: true }), { legacy: 1, dark: true })
// 恢复默认 builds on nothing, so undeclared keys go with the overrides.
assert.deepEqual(configOverrides(form, {}, Object.fromEntries(form.map((f) => [f.key, f.default]))), {})
// Headings split the form; leading fields get a section, empty headings none.
assert.deepEqual(
  configSections(configForm([{ key: "a", type: "string", default: "" }, { type: "title", label: "空" }, { type: "title", label: "外观" }, { key: "b", type: "boolean", default: true }]))
    .map((s) => [s.label, s.fields.map((f) => f.key)]),
  [["通用", ["a"]], ["外观", ["b"]]],
)

// The same list from any starting order: 日本 (ri) before 香港 (xiang) by
// pinyin, Latin before Chinese.
const named = [
  { id: 1, name: "HK-10", group: "香港" },
  { id: 2, name: "solo", group: "" },
  { id: 3, name: "JP-1", group: "日本" },
  { id: 4, name: "香港 · 甲", group: "香港" },
  { id: 5, name: "备用机" },
  { id: 6, name: "HK-2", group: "香港" },
  { id: 7, name: "alpha" },
]
for (const start of [named, [...named].reverse()]) {
  assert.deepEqual(byName(start).map((n) => n.name), ["JP-1", "HK-2", "HK-10", "香港 · 甲", "alpha", "solo", "备用机"])
}

// Groups the numeric collation calls equal stay apart.
const close = [{ id: 1, name: "b", group: "G1" }, { id: 2, name: "a", group: "G01" }, { id: 3, name: "c", group: "G01" }]
for (const start of [close, [...close].reverse()]) {
  assert.deepEqual(byName(start).map((n) => n.name), ["a", "c", "b"])
}

// The same name twice: by id, so the order it started in leaves no trace.
const twins = [{ id: 2, name: "备用机" }, { id: 1, name: "备用机" }]
for (const start of [twins, [...twins].reverse()]) {
  assert.deepEqual(byName(start).map((n) => n.id), [1, 2])
}

// A row the hub listed while an order was held stays where the hub put it: a
// node registered mid-drag first, a probe added last, a node created in a group
// behind that group's last member even when the drag moved the next group ahead.
// A row deleted meanwhile is skipped.
{
  const rows = (...ids: number[]) => ids.map((id) => ({ id }))
  const kept = (ids: number[], hub: number[]) => keepOrder(ids, rows(...hub)).map((r) => r.id)
  assert.deepEqual(kept([3, 1, 2], [9, 8, 1, 2, 3]), [9, 8, 3, 1, 2])
  assert.deepEqual(kept([3, 1, 2], [1, 2, 3, 8, 9]), [3, 1, 2, 8, 9])
  assert.deepEqual(kept([3, 4, 1, 2], [1, 2, 9, 8, 3, 4]), [3, 4, 1, 2, 9, 8])
  assert.deepEqual(kept([3, 1, 2], [2, 3]), [3, 2])
  assert.deepEqual(kept([], [2, 1]), [2, 1])
}

// Every chunk but the last can be aborted. Once the last lands the hub applies
// it whether or not anyone waits, so an abort there would report a database
// that was replaced as one that was not.
{
  const signals: (AbortSignal | null | undefined)[] = []
  globalThis.fetch = async (_: RequestInfo | URL, init?: RequestInit) => {
    signals.push(init?.signal)
    return new Response("{}", { headers: { "content-type": "application/json" } })
  }
  const abort = new AbortController()
  await upload("/db/restore", new File([new Uint8Array(2 * CHUNK + 1)], "b.db"), undefined, abort.signal)
  assert.deepEqual(signals, [abort.signal, abort.signal, undefined])
  signals.length = 0
  await upload("/db/restore", new File([new Uint8Array(CHUNK)], "b.db"), undefined, abort.signal)
  assert.deepEqual(signals, [undefined])
}

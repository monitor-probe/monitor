import { useEffect, useState } from "react"

export type Metrics = {
  /** The agent's `--iface`, empty for the default rules; absent from an agent predating it. */
  iface?: string
  uptime: number
  cpu: number
  load: [number, number, number]
  mem_total: number
  mem_used: number
  swap_total: number
  swap_used: number
  disk_total: number
  disk_used: number
  net_rx: number
  net_tx: number
  total_rx: number
  total_tx: number
  month_rx: number
  month_tx: number
  tcp: number
  udp: number
  procs: number
}

export type Node = {
  id: number
  name: string
  public: boolean
  online: boolean
  // Seconds since the last report on the hub's clock, null for a node never
  // seen. The hub also sends the timestamp, which the panel leaves alone:
  // against this browser's clock it is off by as much as that clock is.
  last_seen_ago: number | null
  metrics: Metrics | null
  os: string
  kernel: string
  arch: string
  virt: string
  cpu_name: string
  cpu_cores: number
  mem_total: number
  swap_total: number
  disk_total: number
  agent_version: string
  price: number
  currency: string
  billing_cycle: string
  expires_at: string | null
  /** Days left on the node's billing calendar; negative once past. */
  expires_in: number | null
  traffic_limit: number
  /** How the provider counts a GB, 1000 or 1024: the allowance is entered and this node's traffic shown in it. */
  traffic_base: number
  traffic_mode: string
  traffic_reset_day: number
  /** Panel only. Seconds from midnight on the reset day, in `billing_timezone`. */
  traffic_reset_time?: number
  /** Panel only. The provider's IANA zone, which the reset and the expiry date follow; empty follows the hub's. */
  billing_timezone?: string
  total_rx: number
  total_tx: number
  month_rx: number
  month_tx: number
  /** This period's usage as the plan meters it (`traffic_mode`), computed by the hub. */
  month_used: number
  month_start: string
  /** Panel only. */
  hostname?: string
  /** ISO 3166-1 alpha-2 as shown: the one set by hand, else the one looked up from the node's address. */
  country: string
  /** Set by hand and public; empty is ungrouped. Absent from a hub predating groups. */
  group?: string
  /** Panel only. Set by hand; empty is automatic. */
  country_pin?: string
  /** Panel only. The looked-up country, which a pin hides. */
  country_auto?: string
  ip?: string
  ipv4?: string
  ipv6?: string
  /** Panel only. Set by hand, each replacing the address shown for its family. */
  ipv4_pin?: string
  ipv6_pin?: string
  /** Panel only. What the hub shows: at most one per family, v4 first. */
  addresses?: { address: string; source: Source }[]
  /** Panel only. What each family shows with its pin cleared; empty for none. */
  ipv4_auto?: string
  ipv6_auto?: string
  /** Panel only. The agent's reporting interval in seconds, read from its reports; null until two have arrived. */
  interval?: number | null
  /** Panel only. The domain in the Host header of the agent's latest WebSocket session. */
  report_domain?: string
  /** Panel only. Whether the public status page may show `report_domain`. */
  domain_public?: boolean
  remark?: string
  /** Set by hand and public. Absent from a hub predating it. */
  public_remark?: string
  /** Panel only. Whether going offline and returning are announced. */
  notify?: boolean
}

export type PingTask = { id: number; name: string; target: string; interval: number; nodes: number[]; auto_join: boolean }

/** Every group in use, in the order of the first node carrying it: the node order decides the group order. */
export function groupsOf(nodes: Pick<Node, "group">[]): string[] {
  return [...new Set(nodes.map((n) => n.group ?? "").filter(Boolean))]
}

/**
 * By group name, the ungrouped last, then by name within each group; numbers
 * by value ("HK-2" before "HK-10"), names starting in Chinese after the rest
 * and by pinyin, whatever the browser's language (the zh-CN collation alone
 * would put them before Latin); the same name by id. The result does not
 * depend on the order it starts from, so sorting twice gives the same list.
 */
export function byName<T extends Pick<Node, "id" | "name" | "group">>(nodes: T[]): T[] {
  const collator = new Intl.Collator("zh-CN", { numeric: true })
  const han = (s: string) => Number(/^\p{Script=Han}/u.test(s))
  // Spelled apart last: numeric collation calls "G01" and "G1" equal, and two
  // groups must not mix.
  const compare = (a = "", b = "") => han(a) - han(b) || collator.compare(a, b) || Number(a > b) - Number(a < b)
  return [...nodes].sort((a, b) =>
    Number(!a.group) - Number(!b.group) || compare(a.group, b.group) || compare(a.name, b.name) || a.id - b.id)
}

/**
 * The items in the order of `ids`, those no longer listed skipped. One the hub
 * has listed since keeps the place the hub gave it: first when the hub lists it
 * ahead of every ordered item, last when after every one, and otherwise right
 * after the ordered item it follows there. A new node then lands first, a new
 * probe last, and a node created in a group behind that group's last member, as
 * the hub places each, rather than wherever the next saved order would carry it.
 */
export function keepOrder<T extends { id: number }>(ids: number[], items: T[]): T[] {
  const byId = new Map(items.map((item) => [item.id, item]))
  const order = ids.flatMap((id) => byId.get(id) ?? [])
  const ordered = new Set(ids)
  const first = items.findIndex((item) => ordered.has(item.id))
  const last = items.findLastIndex((item) => ordered.has(item.id))
  if (first < 0) return items
  let previous = items[first]
  for (const item of items.slice(first + 1, last)) {
    if (!ordered.has(item.id)) order.splice(order.indexOf(previous) + 1, 0, item)
    previous = item
  }
  return [...items.slice(0, first), ...order, ...items.slice(last + 1)]
}

/** A group filter as its dropdown holds it: "all", "none" for the ungrouped, or "=" and a group's name. */
export function inGroup<T extends Pick<Node, "group">>(nodes: T[], filter: string): T[] {
  if (filter === "all") return nodes
  const group = filter === "none" ? "" : filter.slice(1)
  return nodes.filter((n) => (n.group ?? "") === group)
}

/** Form snapshots must never overwrite fields the user did not edit. */
export function changes<T extends object>(initial: T, values: Partial<T>): Partial<T> {
  return Object.fromEntries(Object.entries(values).filter(([key, value]) => value !== initial[key as keyof T])) as Partial<T>
}

/** One field of the settings form a theme declares under `config` in its `theme.json`. */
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

/** A heading between fields. It holds no value. */
export type ConfigTitle = { type: "title"; label: string }

const CONFIG_TYPES = ["string", "text", "number", "boolean", "select"]

/** Whether `value` is one the field can hold, the same test a theme applies to what it reads. */
export function fits(field: ConfigField, value: unknown): boolean {
  switch (field.type) {
    case "boolean":
      return typeof value === "boolean"
    case "number":
      return typeof value === "number" && Number.isFinite(value)
        && (field.min === undefined || value >= field.min) && (field.max === undefined || value <= field.max)
    case "select":
      return !!field.options?.some((option) => option.value === value)
    default:
      return typeof value === "string"
  }
}

/**
 * The entries of a theme's form the panel can draw, headings included, in the
 * manifest's order. The manifest is the theme author's, so a malformed entry is
 * left out rather than failing the form: a heading without a label or without
 * a field under it, a duplicate key, an unknown type, a label or help that is
 * not text (rendering one would throw and blank the panel), a select whose
 * options are not all non-empty strings (the dropdown cannot hold an empty
 * value), or a default the field could not hold.
 */
export function configForm(config: unknown): (ConfigField | ConfigTitle)[] {
  if (!Array.isArray(config)) return []
  const seen = new Set<string>()
  const text = (value: unknown) => value === undefined || typeof value === "string"
  const drawable = config.filter((field): field is ConfigField | ConfigTitle => {
    if (typeof field !== "object" || field === null) return false
    if (field.type === "title") return typeof field.label === "string" && field.label !== ""
    const { key, type, label, help, options, min, max } = field
    const ok = typeof key === "string" && key !== "" && !seen.has(key) && CONFIG_TYPES.includes(type)
      && text(label) && text(help)
      && (type !== "select" || (Array.isArray(options)
        && options.every((o) => typeof o?.value === "string" && o.value !== "" && text(o.label))))
      && [min, max].every((bound) => bound === undefined || typeof bound === "number")
      && fits(field, field.default)
    if (ok) seen.add(key)
    return ok
  })
  return drawable.filter((entry, i) => {
    const next = drawable[i + 1]
    return entry.type !== "title" || (next !== undefined && next.type !== "title")
  })
}

/** The entries of the form that hold a value. */
export function configFields(config: unknown): ConfigField[] {
  return configForm(config).filter((entry): entry is ConfigField => entry.type !== "title")
}

/**
 * The form split at its headings. Fields ahead of the first heading form a
 * section of their own; `configForm` has already dropped every heading with no
 * field under it, so every section has something to show.
 */
export function configSections(form: (ConfigField | ConfigTitle)[]): { label: string; fields: ConfigField[] }[] {
  const sections: { label: string; fields: ConfigField[] }[] = []
  for (const entry of form) {
    if (entry.type === "title") sections.push({ label: entry.label, fields: [] })
    else {
      if (!sections.length) sections.push({ label: "通用", fields: [] })
      sections[sections.length - 1].fields.push(entry)
    }
  }
  return sections
}

/** The value each field shows: the saved one while the field can still hold it, else the default. */
export function configValues(fields: ConfigField[], saved: Record<string, unknown>): Record<string, unknown> {
  return Object.fromEntries(fields.map((f) => [f.key, fits(f, saved[f.key]) ? saved[f.key] : f.default]))
}

/**
 * What the panel stores: only the fields that differ from their defaults, so a
 * default the theme changes later reaches every site that never altered it.
 * Keys in `saved` the current form does not declare are kept -- a field a
 * newer version dropped returns with a downgrade; an empty `saved` clears them.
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

export const GIB = 1024 ** 3

/** Bytes in one of the node's GB: 10⁹ for a provider counting in thousands, else 1024³. */
export const gbOf = (base: number) => (base === 1000 ? 1000 : 1024) ** 3

/**
 * The traffic fields as a `TrafficPatch`: GB of `gb` bytes entered by hand, bytes
 * on the wire, and only the counters actually given a value.
 *
 * An emptied field means the counter is left unchanged rather than set to zero.
 * The patch is entirely `Option` and `set_traffic` COALESCEs, so omitting the key
 * expresses that; sending 0 would clear a lifetime total, the one figure that may
 * never decrease and that nothing can recompute. Zeroing deliberately remains one
 * keystroke away.
 */
export function trafficCorrection(
  pristine: Record<string, string>,
  typed: Record<string, string>,
  gb: number,
): Record<string, number> {
  return Object.fromEntries(
    Object.entries(changes(pristine, typed))
      .filter(([, value]) => String(value).trim() !== "")
      .map(([key, value]) => [key, Math.round(Number(value) * gb)]),
  )
}

/**
 * An address as the node table shows it. An IPv6 longer than 22 characters --
 * a full SLAAC address runs to 39 -- keeps its first two groups and its last
 * two, which name the provider and tell machines on one prefix apart, and
 * elides the middle. The groups are cut from the text as written, so a `::`
 * inside what is kept stays intact rather than reading as a lone colon.
 */
export function shortAddress(address: string): string {
  const groups = [...address.matchAll(/[^:]+/g)]
  if (address.length <= 22 || groups.length < 5) return address
  const head = groups[1], tail = groups[groups.length - 2]
  return `${address.slice(0, head.index + head[0].length)}…${address.slice(tail.index)}`
}

/** Where a shown address comes from, which the panel gives as its tooltip. */
export type Source = "manual" | "interface" | "exit" | "connection"

/** Installation commands require a TLS origin with a domain, never an IP. */
export function provisioningSite(site: string): string {
  try {
    const u = new URL(site)
    return u.protocol === "https:" && !u.hostname.startsWith("[") && !/^\d+\.\d+\.\d+\.\d+$/.test(u.hostname)
      && u.hostname !== "localhost" && !u.hostname.endsWith(".localhost") && !u.username && !u.password
      && u.pathname === "/" && !u.search && !u.hash ? u.origin : ""
  } catch {
    return ""
  }
}

/**
 * Whether this is the hub's own machine in the address bar, which is what a
 * tunnel into the panel leaves there. The hub applies the same test: such an
 * entry is not in the clear, but it names no address a node could reach, so it
 * provisions only alongside `--site`.
 */
export function loopbackOrigin(origin: string): boolean {
  try {
    const { protocol, hostname } = new URL(origin)
    return (protocol === "https:" || protocol === "http:")
      && (hostname === "localhost" || hostname.endsWith(".localhost")
        || hostname === "[::1]" || /^127\.\d+\.\d+\.\d+$/.test(hostname))
  } catch {
    return false
  }
}

/**
 * Why nodes cannot be added or installed from this page, or "" when they can.
 * `origin` is the page's own, which reaches the hub as `Origin`; `site` is
 * `--site`, empty when none is set. The hub's `provisioning_allowed` applies the
 * same rule, and a GET carries no `Origin` for it to answer this in advance.
 */
export function provisionRefusal(origin: string, site: string): string {
  if (site && !provisioningSite(site)) return "hub 的 --site 不是 https 域名，改正后才能添加或安装节点。"
  if (provisioningSite(origin) || (loopbackOrigin(origin) && site)) return ""
  return loopbackOrigin(origin)
    ? "从隧道或回环地址进面板时，要给 hub 加 --site 指定节点可达的 https 域名。"
    : "请通过 HTTPS 域名访问面板后添加或安装节点。"
}

/** `1.2.3` as numbers, or null for anything else. */
const versionParts = (v: string) => (/^\d+(\.\d+)*$/.test(v) ? v.split(".").map(Number) : null)

/**
 * Whether `current` names an earlier release than `latest`; missing components
 * count as 0. An empty side is never behind: a node that has not reported
 * carries no version, and an unreachable GitHub leaves no latest. A build ahead
 * of the release -- one compiled locally -- is not behind either. Versions that
 * are not `1.2.3` can only be compared for equality.
 */
export function behind(current: string, latest: string): boolean {
  if (!current || !latest) return false
  const a = versionParts(current)
  const b = versionParts(latest)
  if (!a || !b) return current !== latest
  for (let i = 0; i < Math.max(a.length, b.length); i++) {
    if ((a[i] ?? 0) !== (b[i] ?? 0)) return (a[i] ?? 0) < (b[i] ?? 0)
  }
  return false
}

/** The nodes running an earlier agent than the published one. */
export function outdatedAgents<T extends { agent_version: string }>(nodes: T[], latest: string): T[] {
  return nodes.filter((n) => behind(n.agent_version, latest))
}

/** The agent's `--iface` as the install dialogs edit it: names to count alone, names to leave out. */
export type IfaceChoice = { only: string; skip: string }

// What the agent accepts as a name, less the leading `-` that marks an exclusion
// in the flag itself. Narrower than a kernel interface name, and within what
// install.sh admits into the env file OpenRC sources as shell.
const IFACE_NAME = /^[A-Za-z0-9._][A-Za-z0-9._-]*$/

const ifaceNames = (list: string) => list.split(",").map((n) => n.trim()).filter(Boolean)

/** The first name the agent would refuse, or that would silently match nothing, and the list holding it. */
export function badIfaceName(choice: IfaceChoice): { list: keyof IfaceChoice; name: string } | undefined {
  for (const list of ["only", "skip"] as const) {
    const name = ifaceNames(choice[list]).find((n) => !IFACE_NAME.test(n))
    if (name !== undefined) return { list, name }
  }
}

/** The `--iface` value for a choice; null while [badIfaceName] finds one. */
export function ifaceSpec(choice: IfaceChoice): string | null {
  if (badIfaceName(choice)) return null
  return [...ifaceNames(choice.only), ...ifaceNames(choice.skip).map((n) => `-${n}`)].join(",")
}

export function ifaceChoice(spec: string): IfaceChoice {
  const names = ifaceNames(spec)
  return {
    only: names.filter((n) => !n.startsWith("-")).join(","),
    skip: names.filter((n) => n.startsWith("-")).map((n) => n.slice(1)).join(","),
  }
}

/**
 * The `--iface` a connected node's agent runs with. Empty means the default
 * rules, which is also what an agent predating the flag applies; undefined
 * means the node is not reporting and nothing is known.
 */
export function currentIface(node: Pick<Node, "metrics">): string | undefined {
  return node.metrics ? (node.metrics.iface ?? "") : undefined
}

export class ApiError extends Error {
  status: number
  constructor(status: number, message: string) {
    super(message)
    this.status = status
  }
}

/**
 * Every error the hub answers is one line of plain text written for the reader.
 * Anything else came from something in front of it -- a proxy's error page, a
 * CDN's challenge, an empty 502 -- and is described by its status instead.
 */
async function failure(res: Response): Promise<ApiError> {
  const text = res.headers.get("content-type")?.startsWith("text/plain") ? (await res.text()).trim() : ""
  if (text) return new ApiError(res.status, text)
  return new ApiError(
    res.status,
    res.status >= 500
      ? `hub 没有正常响应（HTTP ${res.status}），检查 hub 是否在运行、反向代理是否指向它`
      : `请求被拦截（HTTP ${res.status}），不是 hub 的回复，检查反向代理或 CDN 的设置`,
  )
}

/** `fetch`, failing with a message for the reader when nothing answers at all. */
async function send(url: string, init?: RequestInit): Promise<Response> {
  try {
    return await fetch(url, init)
  } catch (e) {
    // An abort was asked for, and the caller tells it apart by name.
    if ((e as Error).name === "AbortError") throw e
    throw new ApiError(0, "连不上 hub，检查网络后重试")
  }
}

/** A success from the hub is JSON; a 200 carrying HTML is a proxy's page. */
async function json<T>(res: Response): Promise<T> {
  try {
    return await res.json()
  } catch {
    throw new ApiError(res.status, "收到的不是 hub 的回复，检查反向代理是否把 /api 转给了 hub")
  }
}

export async function api<T>(path: string, init?: RequestInit): Promise<T> {
  const res = await send(`/api${path}`, {
    ...init,
    headers: init?.body ? { "content-type": "application/json", ...init?.headers } : init?.headers,
  })
  if (!res.ok) throw await failure(res)
  return res.status === 204 ? (undefined as T) : json<T>(res)
}

/**
 * 4 MiB: the only size a reverse proxy must pass, whatever the file behind it
 * weighs. The hub accepts up to 8 MiB per request, so this can change without
 * touching the server or negotiating first.
 */
export const CHUNK = 4 * 1024 * 1024

/**
 * Uploads a file one chunk at a time. There is no upload id: the hub tracks an
 * upload by the length of what it has already written, so a chunk states only
 * where it begins. The last one carries the result.
 */
export async function upload<T>(
  path: string,
  file: File,
  onProgress?: (sent: number) => void,
  signal?: AbortSignal,
): Promise<T> {
  if (file.size === 0) throw new ApiError(400, "文件是空的")
  let last: Response | null = null
  for (let offset = 0; offset < file.size; offset += CHUNK) {
    // A chunk boundary is a genuine stopping point: the hub applies nothing until
    // the last piece lands, and `offset = 0` truncates whatever an abandoned
    // attempt left behind, so aborting here leaves the state unchanged.
    if (signal?.aborted) throw new DOMException("aborted", "AbortError")
    const res = await send(`/api${path}?offset=${offset}&total=${file.size}`, {
      method: "POST",
      headers: { "content-type": "application/octet-stream" },
      body: file.slice(offset, offset + CHUNK),
      // Not the last: once it lands the hub applies the file whether or not
      // anyone still waits for the answer, so aborting it would report a
      // change that was made as one that was not.
      signal: offset + CHUNK < file.size ? signal : undefined,
    })
    // A 413 never reached the hub: the proxy in front answered, and only its
    // own logs record it. The message names the setting responsible.
    if (res.status === 413) {
      throw new ApiError(413, "反向代理拒收了 4 MiB 的分片，把 nginx 的 client_max_body_size 调到 8m")
    }
    if (!res.ok) throw await failure(res)
    last = res
    onProgress?.(Math.min(offset + CHUNK, file.size))
  }
  return json<T>(last!)
}

/**
 * Live node list. Uses the WebSocket the hub pushes every two seconds, falling
 * back to polling if it cannot be established.
 */
export function useNodes() {
  const [nodes, setNodes] = useState<Node[] | null>(null)
  // null until a frame reports it. The panel treats an explicit false as the
  // session no longer being an admin one, so an unanswered first fetch must not
  // read as that; see App.tsx.
  const [admin, setAdmin] = useState<boolean | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [reload, setReload] = useState(0)

  useEffect(() => {
    let socket: WebSocket | null = null
    let poll: ReturnType<typeof setInterval> | null = null
    let retry: ReturnType<typeof setTimeout> | null = null
    let silent: ReturnType<typeof setTimeout> | null = null

    // Bumped by `pause`, which a refresh replacing this effect also runs. A
    // request started before then may fail or land after a newer one, and
    // neither result describes the page now; it is dropped rather than shown.
    let epoch = 0
    const fetchOnce = () => {
      const started = epoch
      return api<{ nodes: Node[]; admin: boolean }>("/nodes")
        .then((d) => {
          if (started !== epoch) return
          setNodes(d.nodes)
          setAdmin(d.admin)
          setError(null)
        })
        .catch((e: Error) => {
          if (started !== epoch) return
          setError(e.message)
          // With the public page switched off, a revoked session receives a 401
          // here and on the stream, so the frame that would report admin=false
          // never arrives and the panel would retain the list it already had.
          if (e instanceof ApiError && e.status === 401) setAdmin(false)
        })
    }

    const url = `${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/api/ws`
    // A hub restart closes every stream. Without reconnecting, a page that
    // outlives a deploy would remain on the fallback poll for the rest of its
    // life, refreshing at a fifth of the live rate with no indication.
    const connect = () => {
      let opened: WebSocket
      try {
        opened = new WebSocket(url)
      } catch {
        poll ??= setInterval(fetchOnce, 5000)
        return
      }
      socket = opened
      // Re-armed by every frame. Five of the hub's two-second pushes without one
      // mean the connection died without closing, as when a NAT on the path
      // forgets it or the hub's machine drops off the network; the browser sends
      // nothing on it and would notice only when TCP keepalive gives up, 450 s
      // later in Chrome. The stream is replaced rather
      // than closed and awaited: on a dead connection the close event arrives
      // only after the 60 s closing handshake times out. The notice stays until
      // data arrives, since with no network the fetch started alongside may hang
      // rather than fail.
      const watch = () => {
        if (silent) clearTimeout(silent)
        silent = setTimeout(() => {
          setError("实时数据中断，正在重新连接")
          resume()
        }, 10_000)
      }
      watch()
      // Only a frame that parses re-arms the watchdog, so a stream whose frames
      // cannot be read counts as silent and is replaced.
      opened.onmessage = (event) => {
        let nodes, admin
        try {
          ;({ nodes, admin } = JSON.parse(event.data))
        } catch (e) {
          console.warn("live frame dropped:", e)
          return
        }
        watch()
        setNodes(nodes)
        setAdmin(admin)
        setError(null)
        // The stream has returned; the poll was only covering for it.
        if (poll) {
          clearInterval(poll)
          poll = null
        }
      }
      opened.onerror = () => opened.close()
      opened.onclose = () => {
        if (silent) clearTimeout(silent)
        poll ??= setInterval(fetchOnce, 5000)
        retry = setTimeout(connect, 5000)
      }
    }

    // A phone suspends a page it sends to the background and drops its
    // connections without telling it. Back in front, the socket may still read
    // as open while nothing arrives, or close and wait out the retry, either
    // way leaving the figures from before; a request caught in flight fails.
    // So a hidden page lets go of the stream and starts nothing, and a visible
    // one fetches at once and opens a fresh stream.
    const pause = () => {
      epoch++
      if (socket) {
        socket.onclose = null
        socket.close()
        socket = null
      }
      if (poll) clearInterval(poll)
      if (retry) clearTimeout(retry)
      if (silent) clearTimeout(silent)
      poll = retry = silent = null
    }
    const resume = () => {
      pause()
      fetchOnce()
      connect()
    }
    const visibility = () => (document.hidden ? pause() : resume())
    document.addEventListener("visibilitychange", visibility)
    resume()

    return () => {
      document.removeEventListener("visibilitychange", visibility)
      pause()
    }
  }, [reload])

  return { nodes, admin, error, refresh: () => setReload((n) => n + 1) }
}

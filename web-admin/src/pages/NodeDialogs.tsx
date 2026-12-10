import { useRef, useState } from "react"
import { toast } from "sonner"

import { Button } from "@/components/ui/button"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"

import { Field, OptionRow, Segments } from "@/components/common"
import { nameText, NodePicker } from "@/components/pickers"
import { SuggestInput, ZoneInput } from "@/components/suggest"
import { api, changes, gbOf, type Node, trafficCorrection } from "@/lib/api"
import { addMonths, clockSeconds, clockTime, cycleMonths, utcOffset } from "@/lib/format"
import { unresolvedOf, useSettings, zonesOf } from "@/lib/settings"

// Counters the panel can correct after migration or an accounting error.
const TRAFFIC_FIELDS = [
  ["total_rx", "累计下行"],
  ["total_tx", "累计上行"],
  ["month_rx", "本月下行"],
  ["month_tx", "本月上行"],
] as const
const TRAFFIC_MODES: Record<string, string> = {
  sum: "上下行相加",
  max: "取较大值",
  up: "仅上行",
  down: "仅下行",
}

function GroupInput({ nodes, value, onChange }: {
  nodes: Pick<Node, "group">[]
  value: string
  onChange: (value: string) => void
}) {
  const counts = new Map<string, number>()
  for (const n of nodes) if (n.group) counts.set(n.group, (counts.get(n.group) ?? 0) + 1)
  if (!counts.size) {
    return <Input maxLength={13} value={value} onChange={(e) => onChange(e.target.value)} placeholder="未分组" />
  }
  return (
    <SuggestInput
      options={() => [...counts].map(([group, n]) => ({ value: group, note: `${n} 台` }))}
      empty="未分组"
      label="分组"
      value={value}
      onChange={onChange}
      maxLength={13}
      fresh={(name) => `新分组「${name}」，保存后生效`}
    />
  )
}

// Puts the nodes ticked here into one group, or, with the name left empty, out
// of any. Renaming or dissolving a group is the same act: filter the picker to
// it, tick all, then type the new name or clear it. One request, applied to all
// of them or none.
export function GroupDialog({ nodes, onClose, onSaved }: { nodes: Node[]; onClose: () => void; onSaved: (id: number, group: string) => void }) {
  const [name, setName] = useState("")
  const [chosen, setChosen] = useState<Set<number>>(new Set())
  const [saving, setSaving] = useState(false)
  const group = name.trim()
  // Counted against the live list, so a node deleted meanwhile is not sent.
  const ids = nodes.filter((n) => chosen.has(n.id)).map((n) => n.id)
  const pick = (list: Node[], on: boolean) =>
    setChosen((old) => {
      const next = new Set(old)
      for (const n of list) {
        if (on) next.add(n.id)
        else next.delete(n.id)
      }
      return next
    })

  async function save() {
    setSaving(true)
    try {
      await api("/nodes/batch", { method: "PUT", body: JSON.stringify({ ids, patch: { group } }) })
      toast.success(group ? `已把 ${ids.length} 台设为「${group}」` : `已把 ${ids.length} 台移出分组`)
      onClose()
      // The first that moved: one already in the group stays where it was.
      onSaved(nodes.find((n) => chosen.has(n.id) && n.group !== group)?.id ?? ids[0], group)
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setSaving(false)
    }
  }

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent onOpenAutoFocus={(e) => e.preventDefault()} className="sm:max-w-2xl">
        <DialogHeader>
          <DialogTitle>设置分组</DialogTitle>
          <DialogDescription className="leading-relaxed">
            勾选节点，设为同一个分组。改名或解散：先筛选出这个分组、全选，再填新名字或清空。
          </DialogDescription>
        </DialogHeader>
        <form noValidate className="contents" onSubmit={(e) => { e.preventDefault(); save() }}>
          <div className="space-y-4">
            <Field label="分组名" hint="公开页可见，最多 13 字；留空为移出分组">
              <GroupInput nodes={nodes} value={name} onChange={setName} />
            </Field>
            <NodePicker nodes={nodes} chosen={chosen} onPick={pick} />
          </div>
          <DialogFooter>
            <Button type="button" variant="ghost" onClick={onClose}>取消</Button>
            <Button type="submit" disabled={saving || !ids.length} className="max-w-full gap-0">
              <span className="truncate">{group ? `设为「${group}」` : "移出分组"}</span>
              {ids.length > 0 && <span className="tnum shrink-0">（{ids.length} 台）</span>}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}

export function CreateNode({ onClose, onSaved }: {
  onClose: () => void
  onSaved: (id: number) => void
}) {
  const [name, setName] = useState("")
  const [saving, setSaving] = useState(false)

  async function save(e: React.FormEvent) {
    e.preventDefault()
    if (!name.trim()) return toast.error("请填写节点名称")
    setSaving(true)
    try {
      const { id } = await api<{ id: number }>("/nodes", {
        method: "POST",
        body: JSON.stringify({ name: name.trim() }),
      })
      toast.success("节点已添加")
      onClose()
      onSaved(id)
    } catch (e) {
      toast.error((e as Error).message)
    } finally {
      setSaving(false)
    }
  }

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent className="sm:max-w-md">
        <DialogHeader>
          <DialogTitle>添加节点</DialogTitle>
        </DialogHeader>
        <form className="space-y-4" onSubmit={save}>
          <Field label="名称">
            <Input autoFocus maxLength={64} value={name} onChange={(e) => setName(e.target.value)} placeholder="香港 · 甲商家" />
          </Field>
          <DialogFooter className="border-t pt-4">
            <Button type="button" variant="ghost" onClick={onClose}>取消</Button>
            <Button type="submit" disabled={saving}>添加</Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}

// What a node without a billing zone follows, for the empty choice to name,
// and the zones the hub can resolve.
function useHubZone() {
  const { s } = useSettings(true)
  if (!s) return { label: "加载中", zones: [], unresolved: [] }
  const name = String(s.timezone || s.timezone_system || "")
  const offset = utcOffset(Number(s.timezone_offset ?? 0))
  return { label: name ? `${name}，${offset}` : offset, zones: zonesOf(s), unresolved: unresolvedOf(s) }
}

const CURRENCY_NAMES = new Intl.DisplayNames(["zh-CN"], { type: "currency" })

// The name confirms a code the hub can only check the shape of. DisplayNames
// echoes back a code outside ISO 4217 and throws on anything but three letters,
// which the hub refuses with its own message.
function currencyHint(code: string) {
  try {
    const name = CURRENCY_NAMES.of(code)
    return name === code ? "未知代码，照原样显示" : name
  } catch {
    return undefined
  }
}

type NodeTab = "basic" | "traffic" | "billing"
const NODE_TABS: { key: NodeTab; label: string }[] = [
  { key: "basic", label: "基本" },
  { key: "traffic", label: "流量" },
  { key: "billing", label: "计费" },
]
// The page each field is set on; the rest are on 基本.
const PAGE_OF: Partial<Record<keyof Node, NodeTab>> = {
  traffic_mode: "traffic",
  traffic_limit: "traffic",
  traffic_base: "traffic",
  traffic_reset_day: "traffic",
  traffic_reset_time: "traffic",
  billing_timezone: "traffic",
  price: "billing",
  currency: "billing",
  billing_cycle: "billing",
  expires_at: "billing",
}

// One dialog for everything set on a node, in three pages. Switching pages
// keeps what was typed, and one save sends every page's changes.
export function NodeForm({ node, nodes, onClose, onSaved }: {
  node: Node
  nodes: Node[]
  onClose: () => void
  onSaved: (group?: string) => void
}) {
  const [tab, setTab] = useState<NodeTab>("basic")
  const [form, setForm] = useState(node)
  // The GB everything on the traffic page is entered in, the provider's.
  const gb = gbOf(form.traffic_base)
  const [limitGb, setLimitGb] = useState(String(node.traffic_limit / gbOf(node.traffic_base) || ""))
  // Text, as the limit is: a number state turns an emptied box into 0.
  const [resetDay, setResetDay] = useState(String(node.traffic_reset_day))
  const [resetTime, setResetTime] = useState(clockTime(node.traffic_reset_time ?? 0))
  const hubZone = useHubZone()
  // The saved zone, still in the box, that the hub's host no longer resolves.
  const lostZone = !!form.billing_timezone && form.billing_timezone === node.billing_timezone
    && hubZone.unresolved.includes(form.billing_timezone)
  // Text rather than a number: a numeric state cannot represent an empty field,
  // so clearing it would snap back to 0 mid-entry. Empty means free.
  const [price, setPrice] = useState(node.price > 0 ? String(node.price) : "")
  // Whole years are entered in years, the way a five-year plan is sold.
  const months = cycleMonths(node.billing_cycle)
  const [unit, setUnit] = useState(months === 0 ? "once" : months % 12 ? "months" : "years")
  const [count, setCount] = useState(String(months % 12 ? months : months / 12 || 1))
  const [renewals, setRenewals] = useState(0)
  const length = Number(count) * (unit === "years" ? 12 : 1)
  const renewable = unit !== "once" && Number.isInteger(length) && length > 0 && !!form.expires_at
  const [saving, setSaving] = useState(false)
  const counters = (base: number) =>
    Object.fromEntries(TRAFFIC_FIELDS.map(([k]) => [k, String(Number((node[k] / gbOf(base)).toFixed(3)))])) as Record<string, string>
  const [traffic, setTraffic] = useState(() => counters(node.traffic_base))
  // Compared as entered rather than as bytes: rounding to GB would read as an
  // edit and zero a node that has transferred a few MB.
  const pristine = useRef(traffic)
  // The allowance as typed now counts in the new GB, which is what changing it
  // is for; a counter left as shown is shown again in it, so the switch alone
  // corrects nothing.
  const pickBase = (base: number) => {
    const before = pristine.current
    const after = counters(base)
    pristine.current = after
    setTraffic((t) => Object.fromEntries(TRAFFIC_FIELDS.map(([k]) => [k, t[k] === before[k] ? after[k] : t[k]])))
    set("traffic_base", base)
  }
  const set = <K extends keyof Node>(k: K, v: Node[K]) => setForm((f) => ({ ...f, [k]: v }))
  // What each address box falls back to when left empty.
  const automatic = (v6: boolean) => (v6 ? node.ipv6_auto : node.ipv4_auto) || "无"
  // A refusal names a field, so the page holding it is shown with the message.
  const refuse = (page: NodeTab, message: string) => {
    setTab(page)
    toast.error(message)
  }

  async function save() {
    if (!form.name.trim()) return refuse("basic", "请填写节点名称")
    const resetOn = Number(resetDay)
    if (!Number.isInteger(resetOn) || resetOn < 1 || resetOn > 31) return refuse("traffic", "每月重置日要填 1–31 之间的整数")
    // The hub refuses a length out of range and stores a named one by name, so
    // an unchanged length is compared in months, not in spelling.
    const cycle = unit === "once" ? "once" : `${length}m`
    const patch = changes(node, {
      name: form.name.trim(),
      public: form.public,
      domain_public: !!form.domain_public,
      remark: form.remark,
      public_remark: (form.public_remark ?? "").trim(),
      group: (form.group ?? "").trim(),
      traffic_mode: form.traffic_mode,
      traffic_limit: Math.round(Number(limitGb) * gb),
      traffic_base: form.traffic_base,
      traffic_reset_day: resetOn,
      traffic_reset_time: clockSeconds(resetTime),
      billing_timezone: (form.billing_timezone ?? "").trim(),
      price: Math.max(0, Number(price) || 0),
      currency: form.currency,
      billing_cycle: cycleMonths(cycle) === months ? node.billing_cycle : cycle,
      expires_at: form.expires_at || null,
      notify: !!form.notify,
      ipv4_pin: (form.ipv4_pin ?? "").trim(),
      ipv6_pin: (form.ipv6_pin ?? "").trim(),
      country_pin: (form.country_pin ?? "").trim().toUpperCase(),
    })
    const correction = trafficCorrection(pristine.current, traffic, gb)
    if ([patch.traffic_limit, ...Object.values(correction)].some((v) => v !== undefined && (!Number.isSafeInteger(v) || v < 0))) {
      return refuse("traffic", "流量必须是有效的非负数，且不能超出精确计数范围")
    }
    // The pages holding what the request in flight sends.
    let sent: NodeTab[] = []
    setSaving(true)
    try {
      // The correction belongs to the new reset period, so its day is saved
      // first.
      if (Object.keys(patch).length) {
        const keys = Object.keys(patch) as (keyof Node)[]
        sent = NODE_TABS.map((t) => t.key).filter((page) => keys.some((k) => (PAGE_OF[k] ?? "basic") === page))
        await api(`/nodes/${node.id}`, { method: "PUT", body: JSON.stringify(patch) })
      }
      if (Object.keys(correction).length) {
        sent = ["traffic"]
        await api(`/nodes/${node.id}/traffic`, {
          method: "PUT",
          body: JSON.stringify(correction),
        })
      }
      toast.success("节点设置已保存")
      onClose()
      onSaved(patch.group)
    } catch (e) {
      // The hub names the field it refused but not the page: shown from a page
      // holding none of what was sent, the first page that does is brought up.
      if (sent.length && !sent.includes(tab)) setTab(sent[0])
      toast.error((e as Error).message)
    } finally {
      setSaving(false)
    }
  }

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      {/* A fixed height from sm up, so the dialog keeps its size between
          pages; the title, the pages and the buttons stay put while the page
          between them scrolls. */}
      <DialogContent
        onOpenAutoFocus={(e) => e.preventDefault()}
        className="flex flex-col gap-0 overflow-hidden p-0 sm:h-[min(42rem,calc(100dvh-2rem))] sm:max-w-2xl"
      >
        <DialogHeader className="gap-3 border-b px-6 pt-6 pb-4">
          <DialogTitle className="pr-6">{nameText(node.name)}</DialogTitle>
          <div className="flex justify-center sm:justify-start">
            <Segments label="设置分页" options={NODE_TABS} value={tab} onPick={setTab} />
          </div>
        </DialogHeader>
        {/* noValidate here and in the other dialogs: save() checks every field.
            The browser's own check would refuse a fractional GB against the
            default step of 1, and cannot point at a field on another page or
            folded inside 流量校正, so the save button would do nothing. */}
        <form noValidate className="flex min-h-0 flex-1 flex-col" onSubmit={(e) => { e.preventDefault(); save() }}>
          {/* The scrollbar's width stays reserved: a page growing past the
              fold, as 流量校正 unfolds or a longer page is picked, would
              otherwise narrow every field by it. */}
          <div className="min-h-0 flex-1 overflow-y-auto px-6 py-5 [scrollbar-gutter:stable]">
            {tab === "basic" && (
              <div className="space-y-4">
                <div className="grid gap-4 sm:grid-cols-2">
                  <Field label="名称">
                    <Input maxLength={64} value={form.name} onChange={(e) => set("name", e.target.value)} />
                  </Field>
                  <Field label="分组" hint="公开页可见，留空为未分组">
                    <GroupInput nodes={nodes} value={form.group ?? ""} onChange={(v) => set("group", v)} />
                  </Field>
                  <Field label="公开备注">
                    <Input
                      value={form.public_remark ?? ""}
                      onChange={(e) => set("public_remark", e.target.value)}
                      placeholder="公开页可见，最多 100 字"
                    />
                  </Field>
                  <Field label="私有备注">
                    <Input value={form.remark ?? ""} onChange={(e) => set("remark", e.target.value)} placeholder="仅管理员可见" />
                  </Field>
                </div>
                <section className="space-y-3">
                  {/* The two addresses equal in width; on a phone each takes a row. */}
                  <div className="grid gap-4 sm:grid-cols-[1fr_1fr_6rem]">
                    <Field label="IPv4">
                      <Input value={form.ipv4_pin ?? ""} onChange={(e) => set("ipv4_pin", e.target.value)} placeholder={`自动：${automatic(false)}`} />
                    </Field>
                    <Field label="IPv6">
                      <Input value={form.ipv6_pin ?? ""} onChange={(e) => set("ipv6_pin", e.target.value)} placeholder={`自动：${automatic(true)}`} />
                    </Field>
                    <Field
                      label="国家/地区"
                      className="w-24 sm:w-auto"
                      helpWidth="max-w-72"
                      help={
                        <>
                          <p>填两个字母的国家或地区代码，大小写都行；留空按地址自动识别。</p>
                          <p>
                            例如：
                            {["中国 CN", "中国香港 HK", "日本 JP", "新加坡 SG", "美国 US", "德国 DE"].map((c, i) => (
                              <span key={c}>{i > 0 && "、"}<span className="whitespace-nowrap">{c}</span></span>
                            ))}
                          </p>
                        </>
                      }
                    >
                      <Input
                        value={form.country_pin ?? ""}
                        maxLength={2}
                        onChange={(e) => set("country_pin", e.target.value.toUpperCase())}
                        placeholder={`自动：${node.country_auto || "无"}`}
                      />
                    </Field>
                  </div>
                  <p className="text-xs leading-relaxed text-muted-foreground">
                    留空为自动；手填的值会一直显示，IP 变了要自己改。
                  </p>
                </section>
                <div className="grid gap-3 sm:grid-cols-2">
                  <OptionRow title="公开显示" hint="关闭后只在管理后台可见" toggle>
                    <Switch checked={form.public} onCheckedChange={(v) => set("public", v)} />
                  </OptionRow>
                  <OptionRow title="公开上报域名" hint="状态页访问者可看到 Agent 使用的域名" toggle>
                    <Switch checked={!!form.domain_public} onCheckedChange={(v) => set("domain_public", v)} />
                  </OptionRow>
                  <OptionRow title="离线通知" hint="掉线超过宽限期、恢复时各推一条" toggle>
                    <Switch checked={!!form.notify} onCheckedChange={(v) => set("notify", v)} />
                  </OptionRow>
                </div>
              </div>
            )}
            {tab === "traffic" && (
              <div className="space-y-6">
                {/* Allowance and mode share a row; the reset and the zone it is
                    read in share the next, each taking a row of its own on a
                    phone, where the time with its seconds needs the width. */}
                <div className="grid grid-cols-2 gap-4">
                  <Field label="每月额度 (GB)">
                    <Input type="number" value={limitGb} onChange={(e) => setLimitGb(e.target.value)} placeholder="不限" />
                  </Field>
                  <Field label="计算方式">
                    <Select value={form.traffic_mode} onValueChange={(v) => set("traffic_mode", v)}>
                      <SelectTrigger className="w-full"><SelectValue /></SelectTrigger>
                      <SelectContent position="popper">
                        {Object.entries(TRAFFIC_MODES).map(([k, v]) => (
                          <SelectItem key={k} value={k}>{v}</SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                  </Field>
                  <Field label="商家计量" hint="照商家后台的算法选，本页的 GB 与这台节点的流量显示都按它换算" className="col-span-2">
                    <Segments
                      label="商家计量"
                      options={[
                        { key: "1024", label: "1 GB = 1024 MB" },
                        { key: "1000", label: "1 GB = 1000 MB" },
                      ]}
                      value={form.traffic_base === 1000 ? "1000" : "1024"}
                      onPick={(k) => pickBase(Number(k))}
                    />
                  </Field>
                  <Field label="每月重置" hint="按商家时区，可精确到秒；改后本月重算" className="col-span-2 sm:col-span-1">
                    <div className="flex items-center gap-2">
                      <Input
                        type="number"
                        min={1}
                        max={31}
                        aria-label="重置日"
                        className="w-16 shrink-0"
                        value={resetDay}
                        onChange={(e) => setResetDay(e.target.value)}
                      />
                      <span className="shrink-0 text-sm text-muted-foreground">号</span>
                      <Input
                        type="time"
                        step={1}
                        aria-label="重置时刻"
                        className="min-w-0 flex-1"
                        value={resetTime}
                        onChange={(e) => setResetTime(e.target.value)}
                      />
                    </div>
                  </Field>
                  <Field
                    label="商家时区"
                    hint={lostZone ? undefined : `hub 现为 ${hubZone.label}`}
                    className="col-span-2 sm:col-span-1"
                  >
                    <ZoneInput
                      zones={hubZone.zones}
                      empty="跟随 hub"
                      value={form.billing_timezone ?? ""}
                      onChange={(v) => set("billing_timezone", v)}
                    />
                    {lostZone && (
                      <p className="text-xs text-amber-600 dark:text-amber-400">
                        hub 所在机器上找不到这个时区，现跟随 hub；装上 tzdata 即恢复
                      </p>
                    )}
                  </Field>
                </div>
                <details className="rounded-lg border bg-muted/30 px-3 py-2.5">
                  <summary className="cursor-pointer text-sm font-medium">流量校正</summary>
                  <p className="mt-2 text-xs leading-relaxed text-muted-foreground">
                    按 GB 填入需要校正的值，未修改的计数器继续正常累计。
                  </p>
                  <div className="mt-3 grid grid-cols-2 gap-4">
                    {TRAFFIC_FIELDS.map(([key, label]) => (
                      <Field key={key} label={`${label} (GB)`}>
                        <Input
                          type="number"
                          step="0.001"
                          value={traffic[key]}
                          onChange={(e) => setTraffic((t) => ({ ...t, [key]: e.target.value }))}
                        />
                      </Field>
                    ))}
                  </div>
                </details>
              </div>
            )}
            {tab === "billing" && (
              <div className="grid grid-cols-2 gap-4">
                <Field label="价格">
                  <Input
                    type="number"
                    min="0"
                    step="0.01"
                    value={price}
                    onChange={(e) => setPrice(e.target.value)}
                    placeholder="免费"
                  />
                </Field>
                <Field
                  label="货币"
                  hint={currencyHint(form.currency.toUpperCase())}
                  helpWidth="max-w-72"
                  help={
                    <>
                      <p>填三个字母的货币代码，大小写都行。</p>
                      <p>
                        例如：
                        {["美元 USD", "人民币 CNY", "港币 HKD", "新台币 TWD", "欧元 EUR", "日元 JPY"].map((c, i) => (
                          <span key={c}>{i > 0 && "、"}<span className="whitespace-nowrap">{c}</span></span>
                        ))}
                      </p>
                    </>
                  }
                >
                  {/* Uppercased by CSS: rewriting the value mid-composition would
                      break an input method, and the hub stores it uppercased. */}
                  <Input
                    maxLength={3}
                    autoCapitalize="characters"
                    spellCheck={false}
                    className="uppercase"
                    value={form.currency}
                    onChange={(e) => set("currency", e.target.value)}
                    placeholder="USD"
                  />
                </Field>
                <Field label="付款周期" className="col-span-2 sm:col-span-1">
                  <div className="flex gap-2">
                    {unit !== "once" && (
                      <Input
                        type="number"
                        min="1"
                        step="1"
                        aria-label="周期长度"
                        className="w-16 shrink-0"
                        value={count}
                        onChange={(e) => setCount(e.target.value)}
                      />
                    )}
                    <Select value={unit} onValueChange={setUnit}>
                      <SelectTrigger className="min-w-0 flex-1"><SelectValue /></SelectTrigger>
                      <SelectContent position="popper">
                        <SelectItem value="months">月</SelectItem>
                        <SelectItem value="years">年</SelectItem>
                        <SelectItem value="once">一次性</SelectItem>
                      </SelectContent>
                    </Select>
                  </div>
                </Field>
                <Field
                  label="到期时间"
                  hint="按商家时区跨日"
                  className="col-span-2 sm:col-span-1"
                  action={renewable && (
                    <Button
                      type="button"
                      variant="outline"
                      size="xs"
                      className="-my-1"
                      title="提前续费后点这里，到期时间往后加一个付款周期，保存后生效"
                      onClick={() => {
                        set("expires_at", addMonths(form.expires_at!, length))
                        setRenewals((n) => n + 1)
                      }}
                    >
                      续期
                    </Button>
                  )}
                >
                  <div className="relative">
                    <Input type="date" value={form.expires_at ?? ""} onChange={(e) => set("expires_at", e.target.value)} />
                    {/* Keyed by the count so that every click replays the animation. */}
                    {renewals > 0 && (
                      <span
                        key={renewals}
                        aria-hidden
                        className="pointer-events-none absolute -top-4 left-1/2 -translate-x-1/2 text-sm font-semibold text-primary animate-[renewed_900ms_ease-out_forwards] motion-reduce:hidden"
                      >
                        +1
                      </span>
                    )}
                  </div>
                </Field>
              </div>
            )}
          </div>
          <DialogFooter className="border-t px-6 py-4">
            <Button type="button" variant="ghost" onClick={onClose}>取消</Button>
            <Button type="submit" disabled={saving}>保存</Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}

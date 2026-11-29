import { useEffect, useId, useRef, useState } from "react"
import { Check, ChevronDown } from "lucide-react"

import { Input } from "@/components/ui/input"
import { Popover, PopoverAnchor, PopoverContent } from "@/components/ui/popover"

import { zoneNames, zoneOffset } from "@/lib/format"

// Free text with known values offered beneath it: the groups in use, so a group
// is picked rather than retyped, where a typo would start a second one; the
// time zones, whose spelling the hub holds exactly. A list of its own rather
// than a <datalist>: Chrome draws that as a tooltip and filters it by the text
// already in the box, so a grouped node was offered only its own group. The
// whole list shows on opening, with "" -- what an empty box means -- last;
// typing narrows it by the value, and with `searchNotes` by the note as well
// (a zone's offset; a group's count would match every group). `pickFirst` highlights
// the first match as one types, so Enter takes a listed value; without it Enter
// keeps a new name that merely prefixes an existing one.
type Suggestion = { value: string; note?: string }

export function SuggestInput({ options, empty, label, value, onChange, maxLength, pickFirst, searchNotes, fresh }: {
  options: () => Suggestion[]
  empty: string
  label: string
  value: string
  onChange: (value: string) => void
  maxLength?: number
  pickFirst?: boolean
  searchNotes?: boolean
  /** Said under the list when the typed value is not one of the options. */
  fresh?: (typed: string) => string
}) {
  const id = useId()
  const [open, setOpen] = useState(false)
  const [typed, setTyped] = useState(false)
  const [active, setActive] = useState(0)
  const input = useRef<HTMLInputElement>(null)
  // Built as the list opens, afresh each time: a zone's offset is read as of
  // that moment, and the options can change while the box is on screen, as the
  // hub's zones arriving after the dialog opened.
  const [known, setKnown] = useState<Suggestion[] | null>(null)
  const all = known ?? []
  const name = value.trim()
  const query = typed ? name.toLowerCase() : ""
  const matches = all.filter((o) => o.value.toLowerCase().includes(query) || (searchNotes && o.note?.toLowerCase().includes(query)))
  const items = query ? matches : [...matches, { value: "" }]
  const unknown = typed && name !== "" && !all.some((o) => o.value === name)
  const shown = open && (matches.length > 0 || (unknown && !!fresh))

  useEffect(() => {
    if (shown) document.getElementById(`${id}-${active}`)?.scrollIntoView({ block: "nearest" })
  }, [id, active, shown])

  const show = () => {
    const list = known ?? options()
    if (!known) setKnown(list)
    setTyped(false)
    setActive(Math.max(0, [...list.map((o) => o.value), ""].indexOf(name)))
    setOpen(true)
  }
  const close = () => {
    setOpen(false)
    setKnown(null)
  }
  const pick = (picked: string) => {
    onChange(picked)
    setTyped(false)
    close()
  }
  const onKeyDown = (e: React.KeyboardEvent) => {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault()
      if (!shown) return show()
      if (!items.length) return
      const down = e.key === "ArrowDown"
      setActive((i) => (i < 0 ? (down ? 0 : items.length - 1) : (i + (down ? 1 : -1) + items.length) % items.length))
    } else if (e.key === "Enter" && shown) {
      e.preventDefault()
      if (items[active] !== undefined) pick(items[active].value)
      else close()
    }
  }

  return (
    <Popover open={shown} onOpenChange={(o) => (o ? setOpen(true) : close())}>
      <PopoverAnchor asChild>
        <div className="relative">
          <Input
            ref={input}
            role="combobox"
            aria-expanded={shown}
            aria-controls={id}
            aria-autocomplete="list"
            aria-activedescendant={shown && items[active] !== undefined ? `${id}-${active}` : undefined}
            maxLength={maxLength}
            spellCheck={false}
            value={value}
            placeholder={empty}
            className="pr-9"
            onChange={(e) => {
              if (!known) setKnown(options())
              onChange(e.target.value)
              setTyped(true)
              setActive(pickFirst ? 0 : -1)
              setOpen(true)
            }}
            onClick={show}
            onKeyDown={onKeyDown}
          />
          {/* Not a tab stop, and keeps the focus in the box it opens a list for. */}
          <button
            type="button"
            tabIndex={-1}
            aria-label={`选择${label}`}
            className="absolute inset-y-0 right-0 flex w-9 items-center justify-center text-muted-foreground"
            onMouseDown={(e) => {
              e.preventDefault()
              if (shown) return close()
              input.current?.focus()
              show()
            }}
          >
            <ChevronDown className={`size-4 opacity-50 transition-transform ${shown ? "rotate-180" : ""}`} />
          </button>
        </div>
      </PopoverAnchor>
      <PopoverContent
        align="start"
        className="w-(--radix-popover-trigger-width) p-1"
        onOpenAutoFocus={(e) => e.preventDefault()}
        onCloseAutoFocus={(e) => e.preventDefault()}
        // The box and its button sit outside the list; pressing them is not a dismissal.
        onInteractOutside={(e) => input.current?.parentElement?.contains(e.target as Element) && e.preventDefault()}
        onMouseDown={(e) => e.preventDefault()}
      >
        {/* The scrollbar's width stays reserved: typing narrows the list past
            the point where it scrolls, which would otherwise shift each note. */}
        <div role="listbox" id={id} aria-label={label} className="max-h-60 overflow-y-auto [scrollbar-gutter:stable]">
          {items.map((o, i) => (
            <div key={o.value || "\0"}>
              {o.value === "" && <div className="my-1 h-px bg-border" />}
              <div
                id={`${id}-${i}`}
                role="option"
                aria-selected={o.value === name}
                onMouseEnter={() => setActive(i)}
                onClick={() => pick(o.value)}
                className={`relative flex cursor-default items-center gap-2 rounded-sm py-1.5 pr-8 pl-2 text-sm select-none ${i === active ? "bg-accent text-accent-foreground" : ""}`}
              >
                <span className={`truncate ${o.value ? "" : "text-muted-foreground"}`}>{o.value || empty}</span>
                {o.note && <span className="tnum ml-auto shrink-0 text-xs text-muted-foreground">{o.note}</span>}
                {o.value === name && <Check className="absolute right-2 size-4" />}
              </div>
            </div>
          ))}
          {unknown && fresh && <p className="px-2 py-1.5 text-xs text-muted-foreground">{fresh(name)}</p>}
        </div>
      </PopoverContent>
    </Popover>
  )
}

// The zones the hub's tzdata lists (`timezones` in its settings), each with
// its offset now, for the hub's zone and a node's billing zone. The browser's
// own list stands in only when the hub sent none.
export function ZoneInput({ zones, empty, value, onChange }: {
  zones: string[]
  empty: string
  value: string
  onChange: (value: string) => void
}) {
  return (
    <SuggestInput
      options={() => (zones.length ? zones : zoneNames()).map((zone) => ({ value: zone, note: zoneOffset(zone) }))}
      empty={empty}
      label="时区"
      value={value}
      onChange={onChange}
      pickFirst
      searchNotes
      fresh={() => "列表里没有这个时区名，保存时由 hub 核对"}
    />
  )
}

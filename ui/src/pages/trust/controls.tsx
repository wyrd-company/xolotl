// ---
// relationships:
//   implements: ../../../../docs/design/model-trust.md
// ---
import { useEffect, useId, useRef, useState } from "react";
import { Plus, X } from "lucide-react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { clock, dateTime } from "@/lib/format";
import {
  addModel,
  addType,
  effortKey,
  INDEXES,
  LEVELS,
  modelKey,
  rank,
  removeType,
  setLevel,
  setMatch,
  setNote,
  typeId,
  usd,
  type IndexKey,
  type Level,
  type Model,
  type SourceKey,
  type TrustRow,
} from "@/lib/trust";
import { cn } from "@/lib/utils";

import { useTrust, type LayoutId } from "./state";

const time = (at: number) => (new Date(at * 1000).toDateString() === new Date().toDateString() ? clock(at) : dateTime(at));

/** Trust up to a level: every cell up to the chosen one is filled. */
export function LevelControl({ model, row, work, name, compact }: { model: Model; row: TrustRow; work: string; name: string; compact?: boolean }) {
  const { level, before, edit, isConfigured } = useTrust();
  const group = useId();
  const effort = effortKey(row.effort);
  const value = level(model.key, effort, work);
  const disabled = isConfigured(model.key);
  return (
    <div
      role="radiogroup"
      aria-label={`${name}, up to: ${model.model} ${row.effort ?? ""}`.trim()}
      className={cn(
        "border-input bg-card inline-flex h-8 w-fit overflow-hidden rounded-md border text-xs",
        value !== before(model.key, effort, work) && "ring-primary ring-2",
        disabled && "opacity-60",
      )}
    >
      {[null, ...LEVELS].map((l, i) => {
        const chosen = (value ?? null) === l;
        const below = l !== null && rank(value) > i;
        return (
          <label
            key={l ?? "none"}
            className={cn(
              "border-input has-focus-visible:ring-ring relative flex cursor-pointer items-center justify-center border-l px-2.5 first:border-l-0 has-focus-visible:z-10 has-focus-visible:ring-2 has-focus-visible:ring-inset",
              compact ? "w-6.5 px-0" : l ? "min-w-12" : "w-8 px-0",
              l === null && "text-muted-foreground",
              below && "bg-secondary text-secondary-foreground",
              chosen && (l ? "bg-foreground text-background font-medium" : "bg-muted text-foreground"),
              disabled ? "cursor-not-allowed" : !chosen && "hover:bg-accent hover:text-accent-foreground",
            )}
          >
            <input
              type="radio"
              className="absolute inset-0 cursor-[inherit] appearance-none outline-none"
              name={group}
              checked={chosen}
              disabled={disabled}
              aria-label={l ?? "none"}
              onChange={() => edit((d) => setLevel(d, model.key, effort, work, l))}
            />
            <span aria-hidden title={compact && l ? l : undefined}>
              {l === null ? "–" : compact ? l[0].toUpperCase() : l}
            </span>
          </label>
        );
      })}
    </div>
  );
}

export function Reach({ row }: { row: TrustRow }) {
  if (row.reachable) return null;
  if (row.reachable === null) return <Badge variant="outline">Not through xolotl</Badge>;
  return <Badge variant="warning">{row.reachable_at ? `Not reachable until ${time(row.reachable_at)}` : "Not reachable"}</Badge>;
}

export function ModelName({ model, className }: { model: Model; className?: string }) {
  const { view, isConfigured, isTrusted } = useTrust();
  const isNew = !isTrusted(model.key) && Object.values(view.sources).some((s) => s.reason === model.model);
  return (
    <span className={cn("flex flex-wrap items-center gap-x-2 gap-y-1", className)}>
      <span className="font-mono text-sm font-medium break-all">{model.model}</span>
      <span className="text-muted-foreground font-mono text-xs">{model.provider}</span>
      {isNew && <Badge variant="info">New</Badge>}
      {isConfigured(model.key) && <Badge variant="secondary">Set in the configuration</Badge>}
      <Reach row={model.rows[0]} />
    </span>
  );
}

export function Note({ model }: { model: Model }) {
  const { document, edit, isConfigured } = useTrust();
  const [open, setOpen] = useState(false);
  const area = useRef<HTMLTextAreaElement>(null);
  const button = useRef<HTMLButtonElement>(null);
  const note = document.models[model.key]?.note ?? "";
  useEffect(() => {
    if (!open || !area.current) return;
    area.current.focus();
    area.current.setSelectionRange(area.current.value.length, area.current.value.length);
  }, [open]);
  if (isConfigured(model.key)) return model.rows[0].note ? <p className="text-sm">{model.rows[0].note}</p> : null;
  if (open)
    return (
      <Textarea
        ref={area}
        aria-label={`Note on ${model.model}`}
        className="min-h-10 max-w-[75ch]"
        value={note}
        onChange={(e) => edit((d) => setNote(d, model.key, e.target.value))}
        onBlur={() => setOpen(false)}
        onKeyDown={(e) => {
          if (e.key === "Escape" || (e.key === "Enter" && !e.shiftKey)) {
            e.preventDefault();
            setOpen(false);
            setTimeout(() => button.current?.focus());
          }
        }}
      />
    );
  return (
    <button
      ref={button}
      type="button"
      onClick={() => setOpen(true)}
      className={cn(
        "hover:bg-accent focus-visible:ring-ring/50 -mx-1.5 min-h-6 max-w-[75ch] rounded px-1.5 py-0.5 text-left text-sm whitespace-pre-line outline-none focus-visible:ring-[3px]",
        !note && "text-muted-foreground",
      )}
    >
      {note || "Add a note"}
    </button>
  );
}

const choicesId = (source: SourceKey) => `trust-choices-${source}`;

/** The names a match can be chosen from, once for the page: a source has hundreds. */
export function Choices() {
  const { view } = useTrust();
  return (Object.keys(view.choices) as SourceKey[]).map((source) => (
    <datalist key={source} id={choicesId(source)}>
      {view.choices[source].map((c) => (
        <option key={c.identity} value={c.slug}>
          {c.title}
        </option>
      ))}
    </datalist>
  ));
}

/** Which of a source's models this one is: found by name, or chosen here. */
export function Match({ model, source }: { model: Model; source: SourceKey }) {
  const { view, preview, changes, edit, isConfigured } = useTrust();
  const [open, setOpen] = useState(false);
  const [text, setText] = useState("");
  const { name } = view.sources[source];
  const match = ((changes ? preview?.matches : undefined) ?? view.matches)[model.key]?.[source] ?? null;
  const choose = (choice: string | false | null) => {
    edit((d) => setMatch(d, model.key, source, choice));
    setOpen(false);
    setText("");
  };
  if (!open)
    return (
      <Button
        type="button"
        size="sm"
        variant="outline"
        disabled={isConfigured(model.key)}
        aria-label={`${model.model} on ${name}: ${match?.title ?? "no match"}`}
        onClick={() => setOpen(true)}
        className={cn("h-8 max-w-60 px-2.5 text-xs font-normal", !match?.identity && "text-warning")}
      >
        <span className="truncate">{match?.title ?? "No match"}</span>
      </Button>
    );
  return (
    <span className="flex flex-wrap items-center gap-1">
      <Input
        autoFocus
        aria-label={`${model.model} on ${name}`}
        list={choicesId(source)}
        className="h-8 w-56 text-xs"
        value={text}
        onChange={(e) => {
          setText(e.target.value);
          const found = view.choices[source].find((c) => c.slug === e.target.value);
          if (found) choose(found.identity);
        }}
        onKeyDown={(e) => e.key === "Escape" && setOpen(false)}
      />
      <Button type="button" size="sm" variant="ghost" className="h-8 px-2 text-xs" onClick={() => choose(false)}>
        No match
      </Button>
      <Button type="button" size="sm" variant="ghost" className="h-8 px-2 text-xs" onClick={() => choose(null)}>
        By name
      </Button>
      <Button type="button" size="sm" variant="ghost" className="h-8 px-2 text-xs" onClick={() => setOpen(false)}>
        Cancel
      </Button>
    </span>
  );
}

/** What each source has for the model as a whole, with the model it is there. */
export function ModelFigures({ model }: { model: Model }) {
  const { view } = useTrust();
  const best = model.rows[0].best_effort;
  const has = (source: SourceKey) => view.sources[source].fetched_at != null;
  return (
    <span className="text-muted-foreground flex flex-wrap items-center gap-x-4 gap-y-1 text-xs">
      {has("artificial_analysis") && (
        <span className="flex items-center gap-1.5">
          {view.sources.artificial_analysis.name} <Match model={model} source="artificial_analysis" />
        </span>
      )}
      {has("openrouter") && (
        <span className="flex flex-wrap items-center gap-x-3 gap-y-1">
          <span className="flex items-center gap-1.5">
            {view.sources.openrouter.name} <Match model={model} source="openrouter" />
          </span>
          {best && (
            <>
              <span>
                Coding agents <span className="text-foreground tabular-nums">{best.coding_agent_index?.toFixed(0) ?? "–"}</span>
              </span>
              <span>
                Design Arena <span className="text-foreground tabular-nums">{best.design_arena.codecategories?.toFixed(0) ?? "–"}</span>
              </span>
              <span>at its best effort</span>
            </>
          )}
        </span>
      )}
    </span>
  );
}

const ANY = "any";

/** What a question gets, for each work type and level. */
export function Offered() {
  const { preview, previewError, workTypes, view, apart, setApart } = useTrust();
  const makers = [...new Set(view.models.filter((r) => Object.keys(r.trust).length).flatMap((r) => (r.maker ? [r.maker] : [])))].sort();
  const id = (r?: TrustRow) => (r ? `${modelKey(r)} ${r.effort ?? ""}` : "nothing");
  const reachable = (r: TrustRow) => r.reachable !== false;
  return (
    <Card className="gap-0 overflow-hidden py-0" role="region" aria-label="Offered">
      <div className="flex min-h-12 items-center justify-between gap-3 border-b px-4 py-1.5">
        <h2 className="font-semibold">Offered</h2>
        <Select value={apart ?? ANY} onValueChange={(v) => setApart(v === ANY ? null : v)}>
          <SelectTrigger aria-label="Makers" className="h-8 w-auto gap-1.5 px-2.5 text-xs">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value={ANY}>Every maker</SelectItem>
            {[...new Set([...makers, ...(apart ? [apart] : [])])].map((m) => (
              <SelectItem key={m} value={m}>
                Apart from {m}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>
      {previewError && <p className="bg-danger-muted text-destructive px-4 py-2 text-sm">{previewError.message}</p>}
      <table className="w-full table-fixed max-md:block">
        <thead className="border-b text-sm max-md:sr-only">
          <tr>
            <th className="bg-muted text-muted-foreground h-9 w-44 px-4 text-left font-medium">Work type</th>
            {LEVELS.map((l) => (
              <th key={l} className="bg-muted text-muted-foreground h-9 px-4 text-left font-medium">
                {l}
              </th>
            ))}
          </tr>
        </thead>
        <tbody className="divide-y max-md:block">
          {workTypes.map((t) => (
            <tr key={t.id} className="divide-x max-md:block max-md:divide-x-0">
              <th scope="row" className="px-4 py-3 text-left align-top text-sm font-medium max-md:block max-md:pb-0">
                <span className="flex items-center justify-between gap-1">
                  {t.name}
                  <RemoveType type={t} />
                </span>
              </th>
              {LEVELS.map((l) => {
                const rows = preview?.draft[t.id]?.[l] ?? [];
                const first = rows.find(reachable);
                const was = preview?.saved[t.id]?.[l]?.find(reachable);
                const changed = !!preview && id(first) !== id(was);
                // The unreachable ones before the first stay visible: they say why it is not them.
                const shown = Math.max(3, first ? rows.indexOf(first) + 1 : 0);
                return (
                  <td key={l} className={cn("min-w-0 px-4 py-3 align-top max-md:block max-md:py-2", changed && "bg-primary/5")}>
                    <span className="text-muted-foreground text-xs md:hidden">{l}</span>
                    {preview && rows.length === 0 && <p className={cn("text-xs", view.models.some((r) => Object.keys(r.trust).length) ? "text-warning" : "text-muted-foreground")}>Nothing</p>}
                    <ol className="flex flex-col gap-1">
                      {rows.slice(0, shown).map((r) => (
                        <li key={id(r)} className={cn("flex min-w-0 flex-wrap items-baseline gap-x-2 text-xs", r !== first && "text-muted-foreground")}>
                          <span className={cn("font-mono break-all", r === first && "font-medium", !reachable(r) && "line-through")} title={modelKey(r)}>
                            {r.model}
                          </span>
                          <span className="tabular-nums">
                            {[r.effort, usd(r.cost_per_task)].filter(Boolean).join(" · ")}
                            {r.reachable === false && <span className="text-warning"> · {r.reachable_at ? `until ${time(r.reachable_at)}` : "not reachable"}</span>}
                          </span>
                        </li>
                      ))}
                    </ol>
                    {rows.length > shown && <p className="text-muted-foreground pt-1 text-xs">and {rows.length - shown} more</p>}
                    {changed && <p className="text-primary pt-1 text-xs">Now: {was ? `${was.model} ${was.effort ?? ""}` : "nothing"}</p>}
                  </td>
                );
              })}
            </tr>
          ))}
        </tbody>
      </table>
    </Card>
  );
}

export function RemoveType({ type }: { type: { id: string; name: string; fixed: boolean } }) {
  const { edit } = useTrust();
  if (type.fixed) return null;
  return (
    <button
      type="button"
      aria-label={`Remove ${type.name}`}
      onClick={() => edit((d) => removeType(d, type.id))}
      className="text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:ring-ring/50 rounded p-1.5 outline-none focus-visible:ring-[3px]"
    >
      <X className="size-3.5" aria-hidden />
    </button>
  );
}

function AddModel() {
  const { edit, models, view } = useTrust();
  const [open, setOpen] = useState(false);
  const [provider, setProvider] = useState("");
  const [name, setName] = useState("");
  const id = useId();
  const key = `${provider.trim()}/${name.trim()}`;
  const routed = view.models.some((r) => r.provider === provider.trim() && r.reachable !== null);
  const problem = models.some((m) => m.key === key) ? "Already there" : routed ? "Listed by its provider" : null;
  if (!open)
    return (
      <Button size="sm" variant="outline" aria-label="Add a model" onClick={() => setOpen(true)}>
        <Plus aria-hidden /> Model
      </Button>
    );
  return (
    <form
      className="flex flex-wrap items-center gap-2"
      onSubmit={(e) => {
        e.preventDefault();
        edit((d) => addModel(d, key));
        setOpen(false);
        setName("");
      }}
    >
      <Label htmlFor={`${id}p`}>Provider</Label>
      <Input id={`${id}p`} className="h-9 w-36 font-mono text-xs" placeholder="antigravity" autoFocus value={provider} onChange={(e) => setProvider(e.target.value)} />
      <Label htmlFor={`${id}m`}>Model</Label>
      <Input id={`${id}m`} className="h-9 w-56 font-mono text-xs" value={name} aria-invalid={!!problem} onChange={(e) => setName(e.target.value)} />
      {problem && <span className="text-destructive text-sm">{problem}</span>}
      <Button size="sm" disabled={!provider.trim() || !name.trim() || provider.includes("/") || !!problem}>
        Add
      </Button>
      <Button type="button" size="sm" variant="ghost" onClick={() => setOpen(false)}>
        Cancel
      </Button>
    </form>
  );
}

function AddType() {
  const { edit, workTypes } = useTrust();
  const [open, setOpen] = useState(false);
  const [name, setName] = useState("");
  const id = useId();
  const taken = workTypes.some((t) => t.id === typeId(name));
  if (!open)
    return (
      <Button size="sm" variant="outline" aria-label="Add a work type" onClick={() => setOpen(true)}>
        <Plus aria-hidden /> Work type
      </Button>
    );
  return (
    <form
      className="flex flex-wrap items-center gap-2"
      onSubmit={(e) => {
        e.preventDefault();
        edit((d) => addType(d, name));
        setOpen(false);
        setName("");
      }}
    >
      <Label htmlFor={id}>Work type</Label>
      <Input id={id} className="h-9 w-44" autoFocus maxLength={40} aria-invalid={taken} value={name} onChange={(e) => setName(e.target.value)} />
      {taken && <span className="text-destructive text-sm">Already there</span>}
      <Button size="sm" disabled={!typeId(name) || taken}>
        Add
      </Button>
      <Button type="button" size="sm" variant="ghost" onClick={() => setOpen(false)}>
        Cancel
      </Button>
    </form>
  );
}

const LAYOUTS: [LayoutId, string][] = [
  ["table", "Table"],
  ["chart", "Chart"],
  ["work", "By work"],
];

/** The same bar over each layout, so that nothing moves when the layout changes. */
export function Bar({ filter, onFilter }: { filter?: string; onFilter?: (f: string) => void }) {
  const { layout, setLayout, index, setIndex, changes, discard, save, saving, outdated, previewError } = useTrust();
  return (
    <div role="region" aria-label="Ratings" className="bg-card sticky top-0 z-20 flex flex-wrap items-center gap-2 rounded-lg border px-4 py-2.5 shadow-sm">
      <div role="group" aria-label="Layout" className="border-input flex h-9 overflow-hidden rounded-md border">
        {LAYOUTS.map(([id, label]) => (
          <button
            key={id}
            type="button"
            aria-pressed={layout === id}
            onClick={() => setLayout(id)}
            className={cn(
              "border-input focus-visible:ring-ring border-l px-3 text-sm outline-none first:border-l-0 focus-visible:ring-2 focus-visible:ring-inset",
              layout === id ? "bg-foreground text-background font-medium" : "hover:bg-accent",
            )}
          >
            {label}
          </button>
        ))}
      </div>
      <Select value={index} onValueChange={(v) => setIndex(v as IndexKey)}>
        <SelectTrigger aria-label="Index" className="h-9 w-auto gap-2">
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          {INDEXES.map(([k, l]) => (
            <SelectItem key={k} value={k}>
              {l}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      {onFilter && <Input type="search" aria-label="Filter models" placeholder="Filter, e.g. opus" className="h-9 w-full sm:w-48" value={filter} onChange={(e) => onFilter(e.target.value)} />}
      <AddModel />
      <AddType />
      <span className="grow" />
      <span className="text-muted-foreground text-sm tabular-nums" role="status">
        {outdated ? <span className="text-warning">Someone else has saved since</span> : changes === 0 ? "" : changes === 1 ? "1 change" : `${changes} changes`}
      </span>
      <Button size="sm" variant="ghost" disabled={!changes || saving} onClick={discard}>
        {outdated ? "Discard and reload" : "Discard"}
      </Button>
      <Button size="sm" disabled={!changes || saving || outdated || !!previewError} onClick={save}>
        Save
      </Button>
    </div>
  );
}

export type { Level };

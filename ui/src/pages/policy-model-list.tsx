import { useMemo, useState } from "react";
import { ArrowDown, ArrowUp, Plus, Trash2 } from "lucide-react";

import { CatalogRefresh } from "@/components/catalog-refresh";
import { Empty, Mono } from "@/components/layout";
import { Section, SectionContent } from "@/components/section";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import type { PolicyView } from "@/lib/api";
import {
  decide,
  isOverride,
  matching,
  move,
  qualified,
  setToggles,
  sortRows,
  switchOf,
  usable,
  type Candidate,
  type Decision,
  type Health,
  type ModelRules,
  type SortBy,
} from "@/lib/policy-models";
import { cn } from "@/lib/utils";

import { rowId, type Draft, type SetDraft } from "./policies";

const ALL = "__all";
const SORTS: [SortBy, string][] = [
  ["allowed", "Allowed first"],
  ["name", "Name"],
  ["provider", "Provider"],
];

export function HealthBadge({ health }: { health: Health }) {
  if (health.kind === "pool") {
    const { total, available } = health;
    if (total === 0) return <Badge variant="secondary">no accounts</Badge>;
    if (available === 0) return <Badge variant="warning">0 of {total} available</Badge>;
    return (
      <Badge variant="success">{available === total ? `${total} account${total === 1 ? "" : "s"}` : `${available} of ${total} available`}</Badge>
    );
  }
  if (health.kind === "gateway" && !health.ready) return <Badge variant="warning">no key</Badge>;
  return null;
}

const SHOW_DENIED = "policy-models:show-denied";
const MODE = "policy-models:mode";
type Mode = "rules" | "models";

type RuleRow = Draft["rules"][number];

/**
 * What keys under the policy may use, in two modes: the rules as written
 * (in the order they apply) and the effective model list. The first rule
 * that matches a model decides; else its switch; else the default.
 */
export function ModelList({
  allowedProviders,
  draft,
  set,
  view,
  fetching,
  error,
  health,
}: {
  allowedProviders: string[];
  draft: Draft;
  set: SetDraft;
  view: PolicyView | undefined;
  fetching: boolean;
  error: Error | null;
  health: (provider: string) => Health;
}) {
  const [mode, setModeState] = useState<Mode>(() => (localStorage.getItem(MODE) === "rules" ? "rules" : "models"));
  const setMode = (m: Mode) => {
    localStorage.setItem(MODE, m);
    setModeState(m);
  };
  const [provider, setProvider] = useState(ALL);
  const [query, setQuery] = useState("");
  const [sortBy, setSortBy] = useState<SortBy>("allowed");
  const [showDenied, setShowDeniedState] = useState(() => localStorage.getItem(SHOW_DENIED) !== "0");
  const setShowDenied = (on: boolean) => {
    localStorage.setItem(SHOW_DENIED, on ? "1" : "0");
    setShowDeniedState(on);
  };

  const rules: ModelRules = { rules: draft.rules, models: draft.models, denyOther: draft.denyOther };
  // Decided as edited, before the debounced preview catches up.
  const decided = new Map<string, Decision>();
  const rows: Candidate[] = (view?.catalog ?? []).map((c) => {
    const d = decide(rules, c);
    decided.set(qualified(c), d);
    return { ...c, allowed: d.allowed };
  });
  const byName = new Map(rows.map((c) => [qualified(c), c]));
  // The order is kept while toggling, so rows don't move under the pointer:
  // it is sorted again only when the rows or the sort change.
  const rowsKey = rows.map(qualified).join("\n");
  const order = useMemo(() => sortRows(rows, sortBy).map(qualified), [rowsKey, sortBy]);
  const q = query.trim().toLowerCase();
  const hit = (...texts: string[]) => !q || texts.some((s) => s.toLowerCase().includes(q));
  const shown = order
    .map((k) => byName.get(k))
    .filter((c): c is Candidate => !!c)
    .filter((c) => provider === ALL || c.provider === provider)
    .filter((c) => showDenied || c.allowed)
    .filter((c) => hit(qualified(c), draft.renames[qualified(c)] ?? ""));
  const providers = [...new Set(rows.map((c) => c.provider))];
  const allowedCount = rows.filter((c) => c.allowed).length;

  const setRules = (next: RuleRow[]) => set("rules", next);
  const setRule = (id: string, r: RuleRow | null) => setRules(r ? draft.rules.map((x) => (x.id === id ? r : x)) : draft.rules.filter((x) => x.id !== id));
  const addRule = (allow: boolean, pattern = "") => setRules([{ id: rowId(), pattern, allow }, ...draft.rules]);
  function rename(target: string, name: string) {
    const r = { ...draft.renames };
    if (name) r[target] = name;
    else delete r[target];
    set("renames", r);
  }
  // Only switches no rule masks.
  const switchable = shown.filter((c) => !decided.get(qualified(c))?.rule);
  const filtered = shown.length < rows.length;
  const switches = Object.values(draft.models);
  const on = switches.filter(Boolean).length;

  return (
    <Section
      id="policy-models"
      className="pb-0"
      title="Models"
      summary={view ? `${allowedCount} of ${rows.length} allowed` : undefined}
      description={
        <>
          What keys under this policy see{view ? ` (${allowedCount} of ${rows.length} allowed)` : ""}. The first rule that matches a model decides,
          else its switch, else the default. A name given here replaces the model's own in the list of its
          provider's path, and both work in requests.
        </>
      }
    >
      <SectionContent className="flex flex-col gap-3">
        <CatalogRefresh providers={provider === ALL ? allowedProviders : allowedProviders.filter((p) => p === provider)} />
        <div className="flex flex-wrap items-center gap-2">
          <Tabs value={mode} onValueChange={(v) => setMode(v as Mode)}>
            <TabsList aria-label="Show">
              <TabsTrigger value="rules">Rules</TabsTrigger>
              <TabsTrigger value="models">Effective models</TabsTrigger>
            </TabsList>
          </Tabs>
          <Input aria-label="Filter" placeholder="Filter" className="h-9 w-56" value={query} onChange={(e) => setQuery(e.target.value)} />
          {mode === "models" && (
            <>
              <Select value={provider} onValueChange={setProvider}>
                <SelectTrigger aria-label="Provider" className="h-9 w-48">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value={ALL}>All providers</SelectItem>
                  {providers.map((p) => (
                    <SelectItem key={p} value={p}>
                      {p}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
              <Select value={sortBy} onValueChange={(v) => setSortBy(v as SortBy)}>
                <SelectTrigger aria-label="Sort by" className="h-9 w-40">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {SORTS.map(([v, label]) => (
                    <SelectItem key={v} value={v}>
                      {label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
              <label className="flex items-center gap-2 px-1 text-sm">
                <Switch checked={showDenied} onCheckedChange={setShowDenied} />
                Show denied
              </label>
            </>
          )}
        </div>
        {mode === "rules" ? (
          <div className="flex flex-wrap items-center gap-2">
            <Button type="button" variant="outline" size="sm" onClick={() => addRule(true)}>
              <Plus /> Allow rule
            </Button>
            <Button type="button" variant="outline" size="sm" onClick={() => addRule(false)}>
              <Plus /> Deny rule
            </Button>
          </div>
        ) : (
          <div className="flex flex-wrap items-center gap-2">
            <div className="grow" />
            <Button type="button" variant="ghost" size="sm" disabled={!switchable.length} onClick={() => set("models", setToggles(draft.models, switchable, true))}>
              Turn on {filtered ? `${switchable.length} shown` : "all"}
            </Button>
            <Button type="button" variant="ghost" size="sm" disabled={!switchable.length} onClick={() => set("models", setToggles(draft.models, switchable, false))}>
              Turn off {filtered ? `${switchable.length} shown` : "all"}
            </Button>
          </div>
        )}
        {error && <p className="bg-danger-muted text-destructive rounded-md px-3 py-2 text-sm">{error.message}</p>}
      </SectionContent>
      <Table className="min-w-[720px]">
        <TableHeader>
          <TableRow>
            <TableHead className="w-16">{mode === "rules" ? "Allow" : "On"}</TableHead>
            <TableHead>Name</TableHead>
            <TableHead>{mode === "rules" ? "Matches" : "Provider"}</TableHead>
            <TableHead className="w-28">
              <span className="sr-only">Actions</span>
            </TableHead>
          </TableRow>
        </TableHeader>
        <TableBody className={cn(fetching && "opacity-60")}>
          {mode === "rules" ? (
            <>
              {draft.rules.map((r, i) =>
                hit(r.pattern) ? (
                  <RuleTableRow
                    key={r.id}
                    rule={r}
                    index={i}
                    last={i === draft.rules.length - 1}
                    matched={matching(r.pattern.trim(), rows).length}
                    decides={rows.filter((c) => decided.get(qualified(c))?.rule?.index === i).length}
                    onChange={(next) => setRule(r.id, next)}
                    onMove={(by) => setRules(move(draft.rules, i, by))}
                  />
                ) : null,
              )}
              <TableRow className="bg-muted/30">
                <TableCell />
                <TableCell>
                  <div className="flex flex-col gap-1">
                    <span className="text-sm font-medium">Model switches</span>
                    <span className="text-muted-foreground text-xs">
                      A model no rule matches follows its own switch. {switches.length === 0 ? "None set." : `${on} on, ${switches.length - on} off.`}
                    </span>
                  </div>
                </TableCell>
                <TableCell />
                <TableCell>
                  <Button type="button" variant="link" size="sm" className="h-auto p-0 text-xs" onClick={() => setMode("models")}>
                    Set switches
                  </Button>
                </TableCell>
              </TableRow>
              <TableRow className="bg-muted/30">
                <TableCell>
                  <Switch checked={!draft.denyOther} aria-label="Allow every other model" onCheckedChange={(v) => set("denyOther", !v)} />
                </TableCell>
                <TableCell>
                  <div className="flex flex-col gap-1">
                    <span className="text-sm font-medium">Every other model</span>
                    <span className="text-muted-foreground text-xs">
                      {draft.denyOther ? "Denied" : "Allowed"}: a model no rule matches and no switch sets. New models in the catalog land here.
                    </span>
                  </div>
                </TableCell>
                <TableCell className="text-muted-foreground text-xs">
                  {rows.filter((c) => !decided.get(qualified(c))?.rule && !(qualified(c) in draft.models)).length} models
                </TableCell>
                <TableCell />
              </TableRow>
            </>
          ) : (
            <>
              {shown.map((c) => {
                const k = qualified(c);
                const h = health(c.provider);
                const d = decided.get(k);
                const rule = d?.rule ? draft.rules[d.rule.index] : undefined;
                const override = !!rule && isOverride(rule.pattern, c);
                const masked = !!rule && !override;
                return (
                  <TableRow key={k} className={cn(!c.allowed && "text-muted-foreground", masked && "bg-muted/40")}>
                    <TableCell>
                      {override ? (
                        <Switch
                          checked={c.allowed}
                          className="data-[state=checked]:bg-warning data-[state=unchecked]:bg-warning/40 outline-warning outline-2 outline-offset-2 outline-dashed"
                          aria-label={`Override ${k}`}
                          title={`Overridden by rule ${d!.rule!.index + 1}`}
                          onCheckedChange={(v) => setRule(rule.id, { ...rule, allow: v })}
                        />
                      ) : (
                        <Switch
                          checked={switchOf(rules, c)}
                          disabled={masked}
                          aria-label={`Allow ${k}`}
                          title={masked ? `Masked by rule ${d!.rule!.index + 1}: ${rule.pattern}` : undefined}
                          onCheckedChange={(v) => set("models", setToggles(draft.models, [c], v))}
                        />
                      )}
                    </TableCell>
                    <TableCell>
                      <div className="flex flex-col gap-1">
                        <Input
                          aria-label={`Name for ${k}`}
                          className="h-8 w-64 font-mono text-xs"
                          placeholder={c.model}
                          value={draft.renames[k] ?? ""}
                          onChange={(e) => rename(k, e.target.value)}
                        />
                        <span className="text-muted-foreground flex flex-wrap items-center gap-x-2 gap-y-1 text-xs">
                          <span className="font-mono">{k}</span>
                          {d?.rule && (
                            <span className={cn(override && "text-warning")}>
                              {d.rule.allow ? "allowed" : "denied"} by {override ? "an override" : "rule"} {d.rule.index + 1}
                              {!override && (
                                <>
                                  {" "}
                                  <Mono>{d.rule.pattern}</Mono>
                                </>
                              )}
                            </span>
                          )}
                          <RowNote candidate={c} name={draft.renames[k] || c.model} />
                        </span>
                      </div>
                    </TableCell>
                    <TableCell>
                      <span className={cn("flex items-center gap-2", !usable(h) && "text-muted-foreground")}>
                        <span className="font-mono text-xs">{c.provider}</span>
                        <HealthBadge health={h} />
                      </span>
                    </TableCell>
                    <TableCell>
                      {masked && (
                        <Button
                          type="button"
                          variant="link"
                          size="sm"
                          className="h-auto p-0 text-xs"
                          title={`Add a rule for ${k} above rule ${d!.rule!.index + 1}`}
                          onClick={() => addRule(!c.allowed, k)}
                        >
                          {c.allowed ? "Deny" : "Allow"} anyway
                        </Button>
                      )}
                      {override && (
                        <Button type="button" variant="link" size="sm" className="h-auto p-0 text-xs" onClick={() => setRule(rule.id, null)}>
                          Remove override
                        </Button>
                      )}
                    </TableCell>
                  </TableRow>
                );
              })}
            </>
          )}
        </TableBody>
      </Table>
      {draft.providers.length === 0 && <Empty>No providers: keys under this policy see no models.</Empty>}
      {view && rows.length === 0 && draft.providers.length > 0 && <Empty>The allowed providers have no models in the catalog.</Empty>}
      {mode === "models" && rows.length > 0 && shown.length === 0 && (
        <Empty>{showDenied ? "No models match the filter." : "No allowed models match the filter."}</Empty>
      )}
    </Section>
  );
}

/** A rule as written: allow or deny, its glob, and its place in the order. */
function RuleTableRow({
  rule: r,
  index,
  last,
  matched,
  decides,
  onChange,
  onMove,
}: {
  rule: RuleRow;
  index: number;
  last: boolean;
  matched: number;
  /** Models this rule decides: it matches them and no earlier rule does. */
  decides: number;
  onChange: (r: RuleRow | null) => void;
  onMove: (by: number) => void;
}) {
  const label = r.pattern || "new rule";
  return (
    <TableRow>
      <TableCell>
        <Switch checked={r.allow} aria-label={`Rule ${index + 1}: allow`} onCheckedChange={(allow) => onChange({ ...r, allow })} />
      </TableCell>
      <TableCell>
        <div className="flex flex-col gap-1">
          <div className="flex items-center gap-2">
            <span className="text-muted-foreground w-5 text-right font-mono text-xs">{index + 1}</span>
            <Input
              aria-label={`Rule ${index + 1}`}
              autoFocus={!r.pattern}
              className="h-8 w-64 font-mono text-xs"
              placeholder={r.allow ? "claude-*" : "*-preview"}
              value={r.pattern}
              onChange={(e) => onChange({ ...r, pattern: e.target.value })}
            />
          </div>
          <span className="text-muted-foreground pl-7 text-xs">
            {r.allow ? "Allow" : "Deny"} rule: {r.allow ? "allows" : "denies"} the models it matches that no earlier rule matched. Globs match{" "}
            <Mono>model</Mono> or <Mono>provider/model</Mono>.
          </span>
        </div>
      </TableCell>
      <TableCell className="text-muted-foreground text-xs">
        {r.pattern.trim() ? (
          <>
            {matched} model{matched === 1 ? "" : "s"}
            {decides < matched && <span className="block">{decides === 0 ? "all matched by earlier rules" : `${decides} not matched earlier`}</span>}
          </>
        ) : null}
      </TableCell>
      <TableCell>
        <div className="flex items-center">
          <Button type="button" size="icon" variant="ghost" className="size-7" aria-label={`Move ${label} up`} disabled={index === 0} onClick={() => onMove(-1)}>
            <ArrowUp />
          </Button>
          <Button type="button" size="icon" variant="ghost" className="size-7" aria-label={`Move ${label} down`} disabled={last} onClick={() => onMove(1)}>
            <ArrowDown />
          </Button>
          <Button type="button" size="icon" variant="ghost" className="size-7" aria-label={`Remove ${label}`} onClick={() => onChange(null)}>
            <Trash2 />
          </Button>
        </div>
      </TableCell>
    </TableRow>
  );
}

/** What took the row's name. */
function RowNote({ candidate: c, name }: { candidate: Candidate; name: string }) {
  if (!c.allowed || !c.taken_by) return null;
  return (
    <span>
      <Mono>{name}</Mono> is taken by <Mono>{c.taken_by}</Mono> (renamed)
    </span>
  );
}

export const lines = (s: string) =>
  s
    .split("\n")
    .map((l) => l.trim())
    .filter(Boolean);

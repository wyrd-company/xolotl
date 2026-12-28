// ---
// relationships:
//   implements: ../../../../docs/design/model-trust.md
// ---
import { useMemo, useState, type CSSProperties } from "react";
import { Check, ChevronDown, ChevronRight } from "lucide-react";

import { Empty } from "@/components/layout";
import { Card } from "@/components/ui/card";
import { price } from "@/lib/format";
import { pareto, rowId, usd, type Model } from "@/lib/trust";
import { cn } from "@/lib/utils";

import { Bar, LevelControl, ModelFigures, ModelName, Note, Offered } from "./controls";
import { useTrust } from "./state";

/** Up to this many work types, their levels are written out. */
const WIDE = 2;
const FIGURES = [128, 190, 120, 90, 76];

/** The same widths in both tables, so that their columns line up. The work types share what the figures leave. */
function Columns() {
  const { workTypes } = useTrust();
  return (
    <colgroup className="max-md:hidden">
      {FIGURES.map((w, i) => (
        <col key={i} style={{ width: w }} />
      ))}
      {workTypes.map((t) => (
        <col key={t.id} />
      ))}
    </colgroup>
  );
}

const minWidth = (types: number) => ({ "--min": `${FIGURES.reduce((a, b) => a + b, 0) + types * (types > WIDE ? 124 : 192)}px` }) as CSSProperties;

function Head() {
  const { workTypes, indexName } = useTrust();
  const th = "text-muted-foreground bg-muted h-10 px-3 text-left font-medium whitespace-nowrap first:pl-4 last:pr-4";
  return (
    <thead className="border-b text-sm max-md:sr-only">
      <tr>
        <th className={th}>Effort</th>
        <th className={th}>{indexName} index</th>
        <th className={cn(th, "text-right")}>Cost per task</th>
        <th className={cn(th, "text-right")}>Tokens/s</th>
        <th className={cn(th, "text-center")}>Pareto</th>
        {workTypes.map((t) => (
          <th key={t.id} className={cn(th, "truncate")} title={t.name}>
            {t.name}
            {workTypes.length <= WIDE && ", up to"}
          </th>
        ))}
      </tr>
    </thead>
  );
}

function Efforts({ model, best }: { model: Model; best: Set<string> }) {
  const { workTypes, index } = useTrust();
  const cell = "px-3 py-1.5 align-middle first:pl-4 last:pr-4 max-md:px-0 max-md:py-0 max-md:first:pl-0 max-md:last:pr-0";
  return model.rows.map((row) => {
    const score = row.scores?.[index];
    return (
      <tr key={rowId(row)} className="hover:bg-muted/60 max-md:grid max-md:grid-cols-4 max-md:gap-x-3 max-md:gap-y-2 max-md:border-b max-md:px-4 max-md:py-3">
        <th scope="row" className={cn(cell, "text-left text-sm font-normal md:pl-8!")}>
          {row.effort ?? "–"}
        </th>
        <td className={cn(cell, "text-sm tabular-nums")}>
          {score == null ? (
            <span className="text-muted-foreground">–</span>
          ) : (
            <span className="flex items-center gap-2">
              <span className="w-6 text-right">{score.toFixed(0)}</span>
              <span aria-hidden className="bg-secondary hidden h-1.5 w-20 overflow-hidden rounded-full lg:block">
                <span className="bg-muted-foreground block h-full rounded-full" style={{ width: `${Math.min(100, score)}%` }} />
              </span>
            </span>
          )}
        </td>
        <td className={cn(cell, "text-right text-sm tabular-nums", row.cost_per_task == null && "text-muted-foreground")}>{usd(row.cost_per_task)}</td>
        <td className={cn(cell, "text-muted-foreground text-right text-sm tabular-nums")}>{row.tokens_per_second?.toFixed(0) ?? "–"}</td>
        <td className={cn(cell, "text-center max-md:hidden")}>{best.has(rowId(row)) && <Check aria-label="Yes" className="text-success mx-auto size-4" />}</td>
        {workTypes.map((t) => (
          <td key={t.id} className={cn(cell, "max-md:col-span-4 max-md:flex max-md:items-center max-md:justify-between")}>
            <span className="text-muted-foreground text-xs md:hidden">{t.name}, up to</span>
            <LevelControl model={model} row={row} work={t.id} name={t.name} compact={workTypes.length > WIDE} />
          </td>
        ))}
      </tr>
    );
  });
}

function ModelHead({ model, toggle }: { model: Model; toggle?: () => void }) {
  const { workTypes } = useTrust();
  return (
    <tr className="max-md:block">
      <td colSpan={5 + workTypes.length} className="px-4 pt-4 pb-1.5 max-md:block">
        <div className="flex flex-col gap-1">
          <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-1">
            {toggle ? (
              <button type="button" aria-expanded onClick={toggle} className="focus-visible:ring-ring/50 flex items-center gap-2 rounded text-left outline-none focus-visible:ring-[3px]">
                <ChevronDown className="text-muted-foreground size-4 shrink-0" aria-hidden />
                <ModelName model={model} />
              </button>
            ) : (
              <ModelName model={model} />
            )}
            <ModelFigures model={model} />
          </div>
          <div>
            <Note model={model} />
          </div>
        </div>
      </td>
    </tr>
  );
}

function Folded({ model, open }: { model: Model; open: () => void }) {
  const { workTypes, index, view, document } = useTrust();
  const costs = model.rows.flatMap((r) => (r.cost_per_task == null ? [] : [r.cost_per_task]));
  const scores = model.rows.flatMap((r) => r.scores?.[index] ?? []);
  const [low, high] = [Math.min(...costs), Math.max(...costs)];
  const { input_cost_per_token: input, output_cost_per_token: output } = model.rows[0];
  const figures = costs.length
    ? [scores.length ? Math.max(...scores).toFixed(0) : null, low === high ? usd(low) : `${usd(low)} to ${usd(high)}`].filter(Boolean).join(" · ")
    : input != null && output != null
      ? `${price(input, 2)} / ${price(output, 2)} per Mtok`
      : "–";
  const note = document.models[model.key]?.note ?? (view.configured.models.includes(model.key) ? model.rows[0].note : null);
  return (
    <tr className="hover:bg-muted/60 max-md:block">
      <td colSpan={5 + workTypes.length} className="p-0 max-md:block">
        <button
          type="button"
          aria-expanded={false}
          onClick={open}
          className="focus-visible:ring-ring/50 flex w-full flex-wrap items-center gap-x-3 gap-y-1 px-4 py-2.5 text-left outline-none focus-visible:ring-[3px] focus-visible:ring-inset"
        >
          <ChevronRight className="text-muted-foreground size-4 shrink-0" aria-hidden />
          <span className="min-w-0 flex-1">
            <ModelName model={model} />
            {note && <span className="text-muted-foreground block pt-0.5 text-sm">{note}</span>}
          </span>
          <span className="text-muted-foreground text-sm tabular-nums max-md:w-full max-md:pl-7">{figures}</span>
        </button>
      </td>
    </tr>
  );
}

function List({ title, note, models, children }: { title: string; note?: string; models: Model[]; children: React.ReactNode }) {
  const { workTypes } = useTrust();
  return (
    <Card className="gap-0 overflow-hidden py-0">
      <div className="flex h-12 items-center gap-2 border-b px-4">
        <h2 className="font-semibold">{title}</h2>
        <span className="text-muted-foreground text-sm tabular-nums">{models.length}</span>
        {note && <span className="text-muted-foreground text-sm">· {note}</span>}
      </div>
      <div className="overflow-x-auto">
        <table aria-label={title} className="w-full max-md:block md:min-w-(--min) md:table-fixed" style={minWidth(workTypes.length)}>
          <Columns />
          {children}
        </table>
      </div>
      {models.length === 0 && <Empty>No model matches.</Empty>}
    </Card>
  );
}

const section = "border-b last:border-0 max-md:block";

export function TableLayout() {
  const { models, isTrusted, isConfigured, document, view, index } = useTrust();
  const [filter, setFilter] = useState("");
  const [open, setOpen] = useState<Record<string, boolean>>({});
  const best = useMemo(() => pareto(models.flatMap((m) => m.rows), index), [models, index]);
  const f = filter.trim().toLowerCase();
  const hit = (m: Model) => !f || `${m.key} ${view.matches[m.key]?.artificial_analysis?.title ?? ""} ${document.models[m.key]?.note ?? ""}`.toLowerCase().includes(f);
  // By what is stored, so that a row stays where it is while it is changed.
  const trusted = models.filter((m) => isTrusted(m.key) && hit(m));
  const others = models.filter((m) => !isTrusted(m.key) && hit(m));
  const stored = view.document.models;
  const isNew = (m: Model) => Object.values(view.sources).some((s) => s.reason === m.model);
  // One that is added or new is open, and then the ones with a note come first.
  const isOpen = (m: Model) => open[m.key] ?? (isNew(m) || (!(m.key in stored) && !!document.models[m.key]?.outside));
  const first = (m: Model) => (isOpen(m) ? 0 : document.models[m.key]?.note || isConfigured(m.key) ? 1 : 2);
  const ordered = others.map((m, i) => ({ m, i, o: first(m) })).sort((a, b) => a.o - b.o || a.i - b.i);
  const anyTrusted = models.some((m) => isTrusted(m.key));

  return (
    <>
      <Bar filter={filter} onFilter={setFilter} />
      <Offered />
      {anyTrusted && (
        <List title="Trusted" models={trusted}>
          <Head />
          {trusted.map((m) => (
            <tbody key={m.key} className={section}>
              <ModelHead model={m} />
              <Efforts model={m} best={best} />
              <tr aria-hidden className="h-2" />
            </tbody>
          ))}
        </List>
      )}
      <List title="Not trusted" note="Never offered" models={others}>
        {others.some(isOpen) && <Head />}
        {ordered.map(({ m }) =>
          isOpen(m) ? (
            <tbody key={m.key} className={section}>
              <ModelHead model={m} toggle={() => setOpen((o) => ({ ...o, [m.key]: false }))} />
              <Efforts model={m} best={best} />
              <tr aria-hidden className="h-2" />
            </tbody>
          ) : (
            <tbody key={m.key} className={section}>
              <Folded model={m} open={() => setOpen((o) => ({ ...o, [m.key]: true }))} />
            </tbody>
          ),
        )}
      </List>
    </>
  );
}

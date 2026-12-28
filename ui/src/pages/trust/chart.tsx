// ---
// relationships:
//   implements: ../../../../docs/design/model-trust.md
// ---
import { useEffect, useMemo, useRef, useState } from "react";

import { Empty } from "@/components/layout";
import { Card } from "@/components/ui/card";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { cn } from "@/lib/utils";

import { effortKey, pareto, rowId, usd, type Model, type TrustRow } from "@/lib/trust";

import { Bar, LevelControl, ModelFigures, Note, Offered, Reach } from "./controls";
import { useTrust } from "./state";

/** The round costs on a logarithmic axis: 1, 2 and 5 of each power of ten. */
const TICKS = [-3, -2, -1, 0, 1, 2, 3].flatMap((p) => [1, 2, 5].map((n) => Number((n * 10 ** p).toPrecision(1))));
const H = 600;
const PAD = { l: 40, r: 132, t: 16, b: 44 };

interface Dot {
  model: Model;
  row: TrustRow;
  x: number;
  y: number;
}

/** The found models, on the scale and with the Pareto line of all of them. */
function Plot({ found, selected, onSelect }: { found: Model[]; selected: string; onSelect: (k: string) => void }) {
  const { models, index, indexName, workTypes, level, isTrusted } = useTrust();
  const box = useRef<HTMLDivElement>(null);
  const [w, setW] = useState(760);
  const [hover, setHover] = useState<Dot | null>(null);
  useEffect(() => {
    const o = new ResizeObserver(([e]) => setW(Math.max(320, e.contentRect.width)));
    o.observe(box.current!);
    return () => o.disconnect();
  }, []);
  const narrow = w < 560;
  const right = narrow ? 16 : PAD.r;
  const known = useMemo(() => models.flatMap((m) => m.rows).filter((r) => (r.cost_per_task ?? 0) > 0 && r.scores?.[index] != null), [models, index]);
  // From round values around the figures there are.
  const costs = known.map((r) => r.cost_per_task!);
  const values = known.map((r) => r.scores![index]!);
  const [dear, cheap] = [Math.max(...costs), Math.min(...costs)];
  const from = TICKS.filter((t) => t <= cheap).at(-1) ?? cheap;
  const to = TICKS.find((t) => t >= dear) ?? dear;
  const inRange = TICKS.filter((t) => t >= from && t <= to);
  // All of them where they fit, else the powers of ten.
  const shown = (w - PAD.l - right) / inRange.length > 48 ? inRange : inRange.filter((t) => String(t).replace(/[0.]/g, "") === "1");
  const bottom = Math.floor(Math.min(...values) / 10) * 10;
  const top = Math.max(bottom + 10, Math.ceil(Math.max(...values) / 10) * 10);
  const x = (c: number) => PAD.l + ((Math.log10(c) - Math.log10(from)) / (Math.log10(to) - Math.log10(from) || 1)) * (w - PAD.l - right);
  const y = (s: number) => PAD.t + ((top - s) / (top - bottom)) * (H - PAD.t - PAD.b);
  const place = (row: TrustRow) => ({ x: x(row.cost_per_task!), y: y(row.scores![index]!) });
  const lines = useMemo(() => {
    const scored = new Set(known);
    return found.map((model) => ({ model, dots: model.rows.filter((row) => scored.has(row)).map((row): Dot => ({ model, row, ...place(row) })) })).filter((l) => l.dots.length);
  }, [found, known, index, w]);
  const edge = useMemo(() => {
    const best = pareto(known, index);
    return known.filter((row) => best.has(rowId(row))).map(place).sort((a, b) => a.x - b.x);
  }, [known, index, w]);
  const steps = edge.length ? `M${edge[0].x},${edge[0].y}` + edge.slice(1).map((d) => `H${d.x}V${d.y}`).join("") + `H${w - right}` : "";

  // Only the trusted ones and the selected one: the rest name themselves under the pointer.
  // A name goes to the first place beside its line where it covers no point and no other name.
  const taken: { x: number; y: number; w: number }[] = [];
  const dots = lines.flatMap((l) => l.dots);
  const labels = lines
    .filter((l) => isTrusted(l.model.key) || l.model.key === selected)
    .map((l) => {
      const text = l.model.model.split("/").at(-1)!;
      const width = text.length * 7.3;
      const first = l.dots[0];
      const last = l.dots.at(-1)!;
      const places = [
        { x: last.x + 14, y: last.y + 4 },
        { x: last.x - width - 14, y: last.y - 6 },
        { x: last.x + 10, y: last.y + 20 },
        { x: last.x + 10, y: last.y - 12 },
        { x: last.x - width / 2, y: last.y - 14 },
        { x: first.x - width - 14, y: first.y + 4 },
        { x: first.x + 14, y: first.y + 16 },
      ];
      const clear = (p: { x: number; y: number }) =>
        !dots.some((d) => d.x > p.x - 8 && d.x < p.x + width + 8 && d.y > p.y - 18 && d.y < p.y + 10) &&
        !taken.some((t) => p.x < t.x + t.w + 6 && t.x < p.x + width + 6 && Math.abs(p.y - t.y) < 15);
      const at = places.find(clear) ?? places[0];
      taken.push({ ...at, w: width });
      return { l, text, ...at };
    });

  if (!lines.length)
    return (
      <div ref={box} className="text-muted-foreground flex h-60 items-center justify-center text-sm">
        {known.length ? "No scores" : "No scores yet"}
      </div>
    );
  return (
    <div ref={box} className="relative">
      <svg width={w} height={H} role="group" aria-label={`${indexName} index by cost per task`} className="block text-xs">
        {Array.from({ length: (top - bottom) / 10 + 1 }, (_, i) => bottom + i * 10).map((s) => (
          <g key={s}>
            <line x1={PAD.l} x2={w - right} y1={y(s)} y2={y(s)} className="stroke-border" />
            <text x={PAD.l - 8} y={y(s) + 4} textAnchor="end" className="fill-muted-foreground tabular-nums">
              {s}
            </text>
          </g>
        ))}
        {shown.map((c) => (
          <text key={c} x={x(c)} y={H - PAD.b + 18} textAnchor="middle" className="fill-muted-foreground tabular-nums">
            ${c}
          </text>
        ))}
        <text x={PAD.l + (w - PAD.l - right) / 2} y={H - 6} textAnchor="middle" className="fill-muted-foreground">
          Cost per task
        </text>
        <path d={steps} fill="none" className="stroke-success" strokeWidth={1.5} strokeDasharray="6 4" />
        {!narrow && edge.length > 0 && (
          <text x={edge[0].x + 10} y={edge[0].y + 16} className="fill-muted-foreground">
            Pareto
          </text>
        )}
        {lines.map(({ model, dots }) => {
          const on = model.key === selected;
          return (
            <polyline
              key={model.key}
              points={dots.map((d) => `${d.x},${d.y}`).join(" ")}
              fill="none"
              strokeWidth={2}
              strokeLinejoin="round"
              className={on ? "stroke-foreground" : "stroke-input"}
            />
          );
        })}
        {!narrow &&
          labels.map(({ l, text, x: lx, y: ly }) => (
            <text
              key={l.model.key}
              x={lx}
              y={ly}
              strokeWidth={5}
              style={{ paintOrder: "stroke" }}
              className={cn("stroke-card cursor-pointer font-mono", l.model.key === selected ? "fill-foreground font-medium" : "fill-muted-foreground")}
              onClick={() => onSelect(l.model.key)}
            >
              {text}
            </text>
          ))}
        {lines.flatMap(({ model, dots }) =>
          dots.map((d) => {
            const trusted = workTypes.some((t) => level(model.key, effortKey(d.row.effort), t.id));
            const on = model.key === selected;
            return (
              <g
                key={rowId(d.row)}
                role="button"
                tabIndex={0}
                aria-label={`${model.model} ${d.row.effort ?? ""}`}
                aria-pressed={on}
                className="group cursor-pointer outline-none"
                onClick={() => onSelect(model.key)}
                onKeyDown={(e) => (e.key === "Enter" || e.key === " ") && (e.preventDefault(), onSelect(model.key))}
                onPointerEnter={() => setHover(d)}
                onPointerLeave={() => setHover(null)}
                onFocus={() => setHover(d)}
                onBlur={() => setHover(null)}
              >
                <circle cx={d.x} cy={d.y} r={13} fill="transparent" className="group-focus-visible:stroke-ring group-focus-visible:stroke-2" />
                <circle cx={d.x} cy={d.y} r={7} className="fill-card" />
                <circle cx={d.x} cy={d.y} r={5} strokeWidth={2} className={trusted ? "fill-primary stroke-primary" : on ? "fill-card stroke-foreground" : "fill-card stroke-muted-foreground"} />
              </g>
            );
          }),
        )}
      </svg>
      {hover && (
        <div
          className="bg-popover pointer-events-none absolute z-10 w-max rounded-md border px-3 py-2 text-xs shadow-md"
          style={{ left: Math.min(hover.x + 14, w - 190), top: Math.max(0, hover.y - 76) }}
        >
          <div className="font-mono font-medium">
            {hover.model.model} {hover.row.effort}
          </div>
          <div className="text-muted-foreground tabular-nums">
            {hover.row.scores![index]!.toFixed(0)} · {usd(hover.row.cost_per_task)}
            {hover.row.tokens_per_second != null && ` · ${hover.row.tokens_per_second.toFixed(0)} tokens/s`}
          </div>
          <div>
            {workTypes
              .flatMap((t) => level(hover.model.key, effortKey(hover.row.effort), t.id) ?? [])
              .length
              ? workTypes.flatMap((t) => (level(hover.model.key, effortKey(hover.row.effort), t.id) ? `${t.name} ${level(hover.model.key, effortKey(hover.row.effort), t.id)}` : [])).join(" · ")
              : "Not trusted"}
          </div>
        </div>
      )}
    </div>
  );
}

function Inspector({ model }: { model: Model }) {
  const { workTypes, index } = useTrust();
  return (
    <div className="flex flex-col gap-3">
      <Reach row={model.rows[0]} />
      <ModelFigures model={model} />
      <Note model={model} />
      <div className="flex flex-col divide-y">
        {model.rows.map((row) => (
          <div key={rowId(row)} className="flex flex-col gap-1.5 py-2.5">
            <div className="flex items-baseline justify-between text-sm">
              <h3 className="font-medium">{row.effort ?? "–"}</h3>
              <span className="text-muted-foreground tabular-nums">
                {row.scores?.[index]?.toFixed(0) ?? "–"} · {usd(row.cost_per_task)}
              </span>
            </div>
            {workTypes.map((t) => (
              <div key={t.id} className="flex items-center justify-between gap-3">
                <span className="text-muted-foreground text-xs">{t.name}, up to</span>
                <LevelControl model={model} row={row} work={t.id} name={t.name} />
              </div>
            ))}
          </div>
        ))}
      </div>
    </div>
  );
}

export function ChartLayout() {
  const { models, isTrusted, isFound } = useTrust();
  const [selected, setSelected] = useState<string | null>(null);
  const found = useMemo(() => models.filter(isFound), [models, isFound]);
  const model = found.find((m) => m.key === selected) ?? found.find((m) => isTrusted(m.key)) ?? found[0];
  return (
    <>
      <Bar />
      <Offered />
      {model ? (
        <Card className="grid gap-0 py-0 xl:grid-cols-[minmax(0,1fr)_24rem] xl:divide-x">
          <div className="min-w-0 p-4">
            <div className="text-muted-foreground flex gap-4 pb-2 text-xs">
              <span className="flex items-center gap-1.5">
                <span className="bg-primary size-2.5 rounded-full" /> Trusted
              </span>
              <span className="flex items-center gap-1.5">
                <span className="border-muted-foreground size-2.5 rounded-full border-2" /> Not trusted
              </span>
            </div>
            <Plot found={found} selected={model.key} onSelect={setSelected} />
          </div>
          <div className="flex flex-col gap-3 p-4 max-xl:border-t">
            <Select value={model.key} onValueChange={setSelected}>
              <SelectTrigger aria-label="Model" className="font-mono text-xs">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {found.map((m) => (
                  <SelectItem key={m.key} value={m.key} className="font-mono text-xs">
                    {m.key}
                    {!isTrusted(m.key) && " · not trusted"}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
            <Inspector key={model.key} model={model} />
          </div>
        </Card>
      ) : (
        <Card className="py-0">
          <Empty>No model matches.</Empty>
        </Card>
      )}
    </>
  );
}

// ---
// relationships:
//   implements: ../../../../docs/design/model-trust.md
// ---
import { useId, useState, type DragEvent } from "react";
import { X } from "lucide-react";

import { Empty } from "@/components/layout";
import { Card } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { effortKey, LEVELS, modelKey, offer, rank, rowId, setLevel, usd, type Level, type TrustRow } from "@/lib/trust";
import { cn } from "@/lib/utils";

import { Bar, ModelFigures, ModelName, Note, OfferedHead, RemoveType } from "./controls";
import { useTrust } from "./state";

const EFFORTS = "trust-efforts";

/** Every effort that can be put in a lane, once for the page. */
function Efforts() {
  const { models, isConfigured } = useTrust();
  return (
    <datalist id={EFFORTS}>
      {models
        .filter((m) => !isConfigured(m.key))
        .flatMap((m) => m.rows)
        .map((r) => (
          <option key={rowId(r)} value={rowId(r)}>
            {[r.scores?.intelligence_index?.toFixed(0), usd(r.cost_per_task)].filter(Boolean).join(" · ")}
          </option>
        ))}
    </datalist>
  );
}

function Lane({ type, level }: { type: { id: string; name: string }; level: Level }) {
  const { preview, edit, models, index, level: trusted, isConfigured } = useTrust();
  const [over, setOver] = useState(false);
  const [text, setText] = useState("");
  const field = useId();
  const { rows, first, was, changed } = offer(preview, type.id, level);
  const name = `${type.name} ${level}`;
  const put = (id: string) => {
    const row = models.flatMap((m) => m.rows).find((r) => rowId(r) === id);
    if (!row || isConfigured(modelKey(row))) return false;
    const effort = effortKey(row.effort);
    // One that is trusted with more is in this lane already.
    if (rank(trusted(modelKey(row), effort, type.id)) < rank(level)) edit((d) => setLevel(d, modelKey(row), effort, type.id, level));
    return true;
  };
  const remove = (r: TrustRow) => edit((d) => setLevel(d, modelKey(r), effortKey(r.effort), type.id, LEVELS[LEVELS.indexOf(level) - 1] ?? null));
  return (
    <section
      aria-label={name}
      className={cn("flex min-w-0 flex-col gap-2 rounded-md p-2", over ? "bg-primary/10" : "bg-muted")}
      onDragOver={(e) => (e.preventDefault(), setOver(true))}
      onDragLeave={() => setOver(false)}
      onDrop={(e: DragEvent) => {
        e.preventDefault();
        setOver(false);
        put(e.dataTransfer.getData("text/plain"));
      }}
    >
      <h4 className="text-muted-foreground px-1 text-sm">{level}</h4>
      <ol className="flex flex-col gap-1.5">
        {rows.map((r) => {
          const own = r.trust[type.id] === level;
          return (
            <li key={rowId(r)} className={cn("bg-card flex items-center gap-1 rounded border py-1.5 pr-1 pl-2.5", !own && "border-dashed bg-transparent", r === first && "border-primary border-solid")}>
              <span className="min-w-0 flex-1">
                <span className={cn("block truncate font-mono text-xs", r === first && "font-medium", r.reachable === false && "line-through")} title={modelKey(r)}>
                  {r.model}
                </span>
                <span className="text-muted-foreground block text-xs tabular-nums">{[r.effort, r.scores?.[index]?.toFixed(0) ?? "–", usd(r.cost_per_task)].filter(Boolean).join(" · ")}</span>
              </span>
              {!isConfigured(modelKey(r)) && (
                <button
                  type="button"
                  aria-label={`Remove ${r.model} ${r.effort ?? ""} from ${name}`}
                  onClick={() => remove(r)}
                  className="text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:ring-ring/50 rounded p-1.5 outline-none focus-visible:ring-[3px]"
                >
                  <X className="size-3.5" aria-hidden />
                </button>
              )}
            </li>
          );
        })}
      </ol>
      {changed && <p className="text-primary px-1 text-xs">Now: {was}</p>}
      <Input
        id={field}
        aria-label={`Add to ${name}`}
        placeholder="Add"
        list={EFFORTS}
        className="h-8 border-dashed bg-transparent px-2.5 text-xs shadow-none md:text-xs"
        value={text}
        onChange={(e) => setText(put(e.target.value) ? "" : e.target.value)}
      />
    </section>
  );
}

export function ByWorkLayout() {
  const { models, index, workTypes, level, isConfigured, isTrusted, isFound } = useTrust();
  const shown = models.filter(isFound);
  const ordered = [...shown.filter((m) => isTrusted(m.key)), ...shown.filter((m) => !isTrusted(m.key))];
  return (
    <>
      <Efforts />
      <Bar />
      <Card className="gap-0 py-0" role="region" aria-label="Offered">
        <OfferedHead />
        <div className="grid gap-x-6 gap-y-4 p-4 2xl:grid-cols-2">
          {workTypes.map((t) => (
            <div key={t.id} className="flex min-w-0 flex-col gap-2">
              <div className="flex min-h-7 items-center gap-1">
                <h3 className="text-sm font-medium">{t.name}</h3>
                <RemoveType type={t} />
              </div>
              <div className="grid grow gap-3 sm:grid-cols-3">
                {LEVELS.map((l) => (
                  <Lane key={l} type={t} level={l} />
                ))}
              </div>
            </div>
          ))}
        </div>
      </Card>
      <Card className="gap-0 py-0">
        <div className="flex h-12 items-center gap-2 border-b px-4">
          <h2 className="font-semibold">Models</h2>
          <span className="text-muted-foreground text-sm tabular-nums">{shown.length}</span>
        </div>
        <ul className="divide-y">
          {ordered.map((m) => (
            <li key={m.key} className="flex flex-col gap-1.5 px-4 py-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <ModelName model={m} />
                <ModelFigures model={m} />
              </div>
              <div>
                <Note model={m} />
              </div>
              <ul className="flex flex-wrap gap-1.5">
                {m.rows.map((r) => {
                  const fixed = isConfigured(m.key);
                  const on = workTypes.some((t) => level(m.key, effortKey(r.effort), t.id));
                  return (
                    <li
                      key={rowId(r)}
                      draggable={!fixed}
                      onDragStart={(e) => e.dataTransfer.setData("text/plain", rowId(r))}
                      className={cn("rounded border px-2.5 py-1 text-xs tabular-nums", fixed ? "cursor-default" : "cursor-grab active:cursor-grabbing", on ? "border-foreground" : "border-dashed")}
                    >
                      <span className="font-medium">{r.effort ?? "default"}</span>{" "}
                      <span className="text-muted-foreground">
                        {r.scores?.[index]?.toFixed(0) ?? "–"} · {usd(r.cost_per_task)}
                      </span>
                    </li>
                  );
                })}
              </ul>
            </li>
          ))}
        </ul>
        {shown.length === 0 && <Empty>No model matches.</Empty>}
      </Card>
    </>
  );
}

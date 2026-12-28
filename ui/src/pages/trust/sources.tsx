// ---
// relationships:
//   implements: ../../../../docs/design/model-trust.md
// ---
import { useId, useState } from "react";

import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { del, post, put } from "@/lib/api";
import { clock, dateTime, relative } from "@/lib/format";
import { useAction } from "@/lib/hooks";
import { SOURCE_PATH, toggleAccount, type ScoreSource, type SourceKey } from "@/lib/trust";

import { useTrust } from "./state";

const GET_A_KEY: Record<SourceKey, string> = {
  artificial_analysis: "https://artificialanalysis.ai/data-api",
  openrouter: "https://openrouter.ai/settings/keys",
};

const today = (at: number) => new Date(at * 1000).toDateString() === new Date().toDateString();
const when = (at: number) => (today(at) ? clock(at) : dateTime(at));

function State({ source: s }: { source: ScoreSource }) {
  if (s.fetching) return <span role="status">Fetching…</span>;
  const limited = s.requests_left === 0 && s.resets_at != null && s.resets_at * 1000 > Date.now();
  const age = s.fetched_at == null ? "Not fetched yet" : relative(s.fetched_at);
  if (limited || s.error)
    return (
      <>
        <span className="text-warning font-medium">{limited ? `No requests left until ${when(s.resets_at!)}.` : `The fetch failed: ${s.error}.`}</span>{" "}
        {s.fetched_at == null ? "Not fetched yet" : `Figures from ${relative(s.fetched_at)}`}
      </>
    );
  return (
    <>
      {s.index_version != null && <>Index {s.index_version} · </>}
      {age}
      {s.reason && <>, for {s.reason}</>}
      {s.requests_left != null && <> · {s.requests_left} requests left</>}
    </>
  );
}

function Source({ id }: { id: SourceKey }) {
  const { view } = useTrust();
  const source = view.sources[id];
  const [changing, setChanging] = useState(false);
  const [removing, setRemoving] = useState(false);
  const [key, setKey] = useState("");
  const field = useId();
  const path = `/admin/scores/${SOURCE_PATH[id]}`;
  const refresh = { invalidate: [["trust"]] };
  const close = () => {
    setChanging(false);
    setRemoving(false);
    setKey("");
  };
  const save = useAction((api_key: string) => put<ScoreSource>(`${path}/key`, { api_key }), { ...refresh, onSuccess: close });
  const remove = useAction(() => del<ScoreSource>(`${path}/key`), { ...refresh, success: "Key and figures removed", onSuccess: close });
  const fetchNow = useAction(() => post<ScoreSource>(`${path}/fetch`), refresh);
  const busy = save.isPending || remove.isPending;

  return (
    <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-2 px-4 py-2.5 text-sm">
      <a href={source.url} target="_blank" rel="noreferrer" className="font-medium underline-offset-4 hover:underline">
        {source.name}
      </a>
      {!source.key || changing ? (
        <form
          className="flex min-w-0 flex-1 flex-wrap items-center gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            save.mutate(key);
          }}
        >
          <Label htmlFor={field}>Key</Label>
          <Input id={field} type="password" autoComplete="off" className="h-9 min-w-32 flex-1" value={key} onChange={(e) => setKey(e.target.value)} />
          <Button size="sm" disabled={!key.trim() || busy}>
            Save key
          </Button>
          {changing ? (
            <>
              <Button
                type="button"
                size="sm"
                variant={removing ? "destructive" : "ghost"}
                disabled={busy}
                onClick={() => (removing ? remove.mutate(undefined) : setRemoving(true))}
              >
                {removing ? "Remove key and figures" : "Remove key"}
              </Button>
              <Button type="button" size="sm" variant="ghost" onClick={close}>
                Cancel
              </Button>
            </>
          ) : (
            <a href={GET_A_KEY[id]} target="_blank" rel="noreferrer" className="text-primary text-sm underline-offset-4 hover:underline">
              Get a key
            </a>
          )}
        </form>
      ) : (
        <>
          <span className="text-muted-foreground min-w-48 flex-1">
            <State source={fetchNow.isPending ? { ...source, fetching: true } : source} />
          </span>
          <span className="flex gap-1">
            <Button size="sm" variant="ghost" disabled={source.fetching || fetchNow.isPending} onClick={() => fetchNow.mutate(undefined)}>
              Fetch now
            </Button>
            <Button size="sm" variant="ghost" onClick={() => setChanging(true)}>
              Change key
            </Button>
          </span>
        </>
      )}
    </div>
  );
}

export function Sources() {
  const { view, document, edit } = useTrust();
  const fixed = view.configured.fetch_for;
  const chosen = fixed ? view.fetch_for : document.fetch_for;
  return (
    <Card className="gap-0 divide-y py-0" role="region" aria-label="Sources">
      <div className="grid divide-y xl:grid-cols-2 xl:divide-x xl:divide-y-0">
        <Source id="artificial_analysis" />
        <Source id="openrouter" />
      </div>
      {Object.values(view.sources).some((s) => s.key) && view.accounts.length > 0 && (
        <fieldset className="flex flex-wrap items-center gap-x-4 gap-y-1 px-4 py-2 text-sm" disabled={fixed}>
          <legend className="contents">
            <span className="text-muted-foreground">Fetch also when a model is added to</span>
          </legend>
          {view.accounts.map((a) => (
            <label key={a.id} className="flex min-h-6 items-center gap-2">
              <Checkbox checked={chosen.includes(a.id)} disabled={fixed} onCheckedChange={() => edit((d) => toggleAccount(d, a.id))} />
              <span className="font-mono text-xs">{a.provider}</span>
              {a.label && <span className="text-muted-foreground text-xs">{a.label}</span>}
            </label>
          ))}
        </fieldset>
      )}
    </Card>
  );
}

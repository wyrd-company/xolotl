// ---
// relationships:
//   implements: ../../../docs/design/model-trust.md
// ---
/** What an owner trusts each model with: the API's types, and the changes a person makes to a draft. */

export const LEVELS = ["low", "normal", "high"] as const;
export type Level = (typeof LEVELS)[number];
export const rank = (l: Level | undefined) => (l ? LEVELS.indexOf(l) + 1 : 0);

export interface WorkType {
  id: string;
  name: string;
}

export type SourceKey = "artificial_analysis" | "openrouter";
/** The name of a source in its routes. */
export const SOURCE_PATH: Record<SourceKey, string> = { artificial_analysis: "artificial-analysis", openrouter: "openrouter" };

/** An identity at the source, or `false` for no match. */
export type Choice = string | false;

export interface TrustEntry {
  note?: string;
  match?: Partial<Record<SourceKey, Choice>>;
  outside?: boolean;
  /** Effort -> work type -> the highest level. */
  efforts?: Record<string, Record<string, Level>>;
}

export interface TrustDocument {
  work_types: WorkType[];
  fetch_for: string[];
  models: Record<string, TrustEntry>;
}

export const INDEXES = [
  ["intelligence_index", "Intelligence"],
  ["engineering_index", "Engineering"],
  ["strategy_and_ops_index", "Strategy & ops"],
  ["finance_and_accounting_index", "Finance & accounting"],
  ["economics_index", "Economics"],
  ["healthcare_and_medical_index", "Healthcare"],
  ["legal_index", "Legal"],
] as const;
export type IndexKey = (typeof INDEXES)[number][0];

/** One effort of one model. */
export interface TrustRow {
  provider: string;
  model: string;
  effort: string | null;
  maker: string | null;
  trust: Record<string, Level>;
  note: string | null;
  input_cost_per_token: number | null;
  output_cost_per_token: number | null;
  cost_per_task: number | null;
  scores: Record<IndexKey, number | null> | null;
  tokens_per_second: number | null;
  best_effort: { coding_agent_index: number | null; design_arena: Record<string, number> } | null;
  reachable: boolean | null;
  reachable_at: number | null;
}

export interface ScoreSource {
  name: string;
  url: string;
  key: boolean;
  index_version: number | null;
  fetched_at: number | null;
  attempted_at: number | null;
  error: string | null;
  requests_left: number | null;
  resets_at: number | null;
  reason: string | null;
  fetching: boolean;
}

export type Matches = Record<string, Record<SourceKey, { identity: string | null; title?: string; chosen: boolean } | null>>;

export interface TrustView {
  version: number;
  document: TrustDocument;
  configured: { work_types: string[]; models: string[]; fetch_for: boolean };
  work_types: WorkType[];
  fetch_for: string[];
  models: TrustRow[];
  matches: Matches;
  accounts: { id: string; provider: string; label: string | null }[];
  sources: Record<SourceKey, ScoreSource>;
  choices: Record<SourceKey, { identity: string; title: string; slug: string }[]>;
}

/** Work type -> level -> the models offered, in their order. */
export type Offers = Record<string, Record<Level, TrustRow[]>>;

export interface TrustPreview {
  draft: Offers;
  saved: Offers;
  models: TrustRow[];
  matches: Matches;
}

/** The row of a model that has no efforts, as the document names it. */
export const effortKey = (effort: string | null) => effort ?? "default";
export const modelKey = (m: { provider: string; model: string }) => `${m.provider}/${m.model}`;
export const usd = (n: number | null) => (n == null ? "–" : `$${n < 0.1 ? n.toFixed(3) : n.toFixed(2)}`);

export interface Model {
  key: string;
  provider: string;
  model: string;
  rows: TrustRow[];
}

/** The rows of the API as models, in the API's order, with the ones that a draft adds in front. */
export function models(rows: TrustRow[], draft: TrustDocument): Model[] {
  const out = new Map<string, Model>();
  for (const row of rows) {
    const key = modelKey(row);
    const model = out.get(key) ?? { key, provider: row.provider, model: row.model, rows: [] };
    model.rows.push(row);
    out.set(key, model);
  }
  const added = Object.keys(draft.models)
    .filter((key) => !out.has(key))
    .map((key): Model => {
      const at = key.indexOf("/");
      const [provider, model] = [key.slice(0, at), key.slice(at + 1)];
      const row: TrustRow = {
        provider,
        model,
        effort: null,
        maker: null,
        trust: {},
        note: null,
        input_cost_per_token: null,
        output_cost_per_token: null,
        cost_per_task: null,
        scores: null,
        tokens_per_second: null,
        best_effort: null,
        reachable: null,
        reachable_at: null,
      };
      return { key, provider, model, rows: [row] };
    });
  return [...added, ...out.values()];
}

const change = (doc: TrustDocument, key: string, f: (e: TrustEntry) => TrustEntry): TrustDocument => {
  const entry = f(doc.models[key] ?? {});
  const { [key]: _, ...others } = doc.models;
  const empty = !entry.note && !entry.outside && !entry.match && !entry.efforts;
  return { ...doc, models: empty ? others : { ...doc.models, [key]: entry } };
};

export function setLevel(doc: TrustDocument, key: string, effort: string, work: string, level: Level | null): TrustDocument {
  return change(doc, key, (e) => {
    const { [work]: _, ...others } = e.efforts?.[effort] ?? {};
    const trust = level ? { ...others, [work]: level } : others;
    const { [effort]: __, ...rest } = e.efforts ?? {};
    const efforts = Object.keys(trust).length ? { ...rest, [effort]: trust } : rest;
    return { ...e, efforts: Object.keys(efforts).length ? efforts : undefined };
  });
}

export const setNote = (doc: TrustDocument, key: string, note: string) => change(doc, key, (e) => ({ ...e, note: note || undefined }));

/** `null` matches by name again. */
export function setMatch(doc: TrustDocument, key: string, source: SourceKey, choice: Choice | null): TrustDocument {
  return change(doc, key, (e) => {
    const { [source]: _, ...others } = e.match ?? {};
    const match = choice === null ? others : { ...others, [source]: choice };
    return { ...e, match: Object.keys(match).length ? match : undefined };
  });
}

export const addModel = (doc: TrustDocument, key: string) => change(doc, key, (e) => ({ ...e, outside: true }));

export const typeId = (name: string) =>
  name
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-|-$/g, "");

export const addType = (doc: TrustDocument, name: string): TrustDocument => ({ ...doc, work_types: [...doc.work_types, { id: typeId(name), name: name.trim() }] });

/** Remove a work type with the trust that models have for it. */
export function removeType(doc: TrustDocument, id: string): TrustDocument {
  const without = { ...doc, work_types: doc.work_types.filter((t) => t.id !== id) };
  return Object.entries(doc.models).reduce(
    (d, [key, e]) => Object.keys(e.efforts ?? {}).reduce((d, effort) => setLevel(d, key, effort, id, null), d),
    without,
  );
}

export const toggleAccount = (doc: TrustDocument, id: string): TrustDocument => ({
  ...doc,
  fetch_for: doc.fetch_for.includes(id) ? doc.fetch_for.filter((a) => a !== id) : [...doc.fetch_for, id],
});

/** How many things a draft changes: levels, notes, matches, models, work types and accounts. */
export function changes(saved: TrustDocument, draft: TrustDocument): number {
  const facts = (d: TrustDocument) => {
    const out = new Map<string, string>();
    for (const t of d.work_types) out.set(`type ${t.id}`, t.name);
    for (const a of d.fetch_for) out.set(`account ${a}`, "");
    for (const [key, e] of Object.entries(d.models)) {
      if (e.outside) out.set(`outside ${key}`, "");
      if (e.note) out.set(`note ${key}`, e.note);
      for (const [source, choice] of Object.entries(e.match ?? {})) out.set(`match ${source} ${key}`, String(choice));
      for (const [effort, trust] of Object.entries(e.efforts ?? {}))
        for (const [work, level] of Object.entries(trust)) out.set(`level ${work} ${effort} ${key}`, level);
    }
    return out;
  };
  const [a, b] = [facts(saved), facts(draft)];
  return [...new Set([...a.keys(), ...b.keys()])].filter((k) => a.get(k) !== b.get(k)).length;
}

/** What a question gets, and what the first one was before the draft, when it is another. */
export function offer(preview: TrustPreview | undefined, work: string, level: Level) {
  const reachable = (r: TrustRow) => r.reachable !== false;
  const rows = preview?.draft[work]?.[level] ?? [];
  const first = rows.find(reachable);
  const was = preview?.saved[work]?.[level]?.find(reachable);
  const changed = !!preview && (first && rowId(first)) !== (was && rowId(was));
  return { rows, first, changed, was: was ? `${was.model} ${was.effort ?? ""}`.trim() : "nothing" };
}

/** The efforts that no cheaper one scores as high as. */
export function pareto(rows: TrustRow[], index: IndexKey): Set<string> {
  const id = (r: TrustRow) => `${modelKey(r)} ${effortKey(r.effort)}`;
  const known = rows
    .filter((r) => r.cost_per_task != null && r.scores?.[index] != null)
    .map((r) => ({ id: id(r), cost: r.cost_per_task!, score: r.scores![index]! }));
  return new Set(known.filter((r) => !known.some((o) => o.cost < r.cost && o.score >= r.score)).map((r) => r.id));
}
export const rowId = (r: TrustRow) => `${modelKey(r)} ${effortKey(r.effort)}`;

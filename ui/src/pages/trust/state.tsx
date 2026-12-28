// ---
// relationships:
//   implements: ../../../../docs/design/model-trust.md
// ---
import { createContext, useContext, useEffect, useMemo, useState, type ReactNode } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";

import { ApiError, get, post, put } from "@/lib/api";
import { useAction } from "@/lib/hooks";
import { changes, INDEXES, models, type IndexKey, type Level, type Model, type TrustDocument, type TrustPreview, type TrustView } from "@/lib/trust";

export type LayoutId = "table" | "chart" | "work";
const LAYOUT = "model-trust:layout";

interface Trust {
  view: TrustView;
  /** The document as it is edited, or as it is stored. */
  document: TrustDocument;
  edit: (f: (d: TrustDocument) => TrustDocument) => void;
  changes: number;
  discard: () => void;
  save: () => void;
  saving: boolean;
  /** Someone else saved while this draft was edited. */
  outdated: boolean;
  workTypes: { id: string; name: string; fixed: boolean }[];
  models: Model[];
  /** The highest level of an effort for a work type, as edited. */
  level: (key: string, effort: string, work: string) => Level | undefined;
  /** The same, as stored. */
  before: (key: string, effort: string, work: string) => Level | undefined;
  isConfigured: (key: string) => boolean;
  /** Trusted with anything, as stored. */
  isTrusted: (key: string) => boolean;
  preview: TrustPreview | undefined;
  previewError: Error | null;
  layout: LayoutId;
  setLayout: (l: LayoutId) => void;
  index: IndexKey;
  indexName: string;
  setIndex: (i: IndexKey) => void;
  apart: string | null;
  setApart: (maker: string | null) => void;
  filter: string;
  setFilter: (f: string) => void;
  /** Whether the filter finds a model, by its name, its name at the source or its note. */
  isFound: (m: Model) => boolean;
}

const Context = createContext<Trust | null>(null);
export const useTrust = () => useContext(Context)!;

function useDebounced<T>(value: T, ms: number): T {
  const [v, setV] = useState(value);
  useEffect(() => {
    const t = setTimeout(() => setV(value), ms);
    return () => clearTimeout(t);
  }, [value, ms]);
  return v;
}

export function useTrustView() {
  return useQuery({
    queryKey: ["trust"],
    queryFn: () => get<TrustView>("/admin/trust"),
    refetchInterval: (q) => (Object.values(q.state.data?.sources ?? {}).some((s) => s.fetching) ? 1_000 : 30_000),
  });
}

const storedLayout = (): LayoutId => {
  const l = typeof localStorage === "undefined" ? null : localStorage.getItem(LAYOUT);
  return l === "chart" || l === "work" ? l : "table";
};

export function TrustProvider({ view, children }: { view: TrustView; children: ReactNode }) {
  const qc = useQueryClient();
  // What was read when the first change was made, and the document with the changes.
  const [draft, setDraft] = useState<{ version: number; base: TrustDocument; document: TrustDocument } | null>(null);
  const [outdated, setOutdated] = useState(false);
  const [layout, setLayoutState] = useState<LayoutId>(storedLayout);
  const [index, setIndex] = useState<IndexKey>("intelligence_index");
  const [apart, setApart] = useState<string | null>(null);
  const [filter, setFilter] = useState("");

  const document = draft?.document ?? view.document;
  const count = draft ? changes(draft.base, draft.document) : 0;
  const asked = useDebounced(document, 150);
  const scores = Object.values(view.sources).map((s) => s.fetched_at).join();
  const preview = useQuery({
    queryKey: ["trust-preview", asked, apart, view.version, scores],
    queryFn: () => post<TrustPreview>("/admin/trust/preview", { document: asked, ...(apart ? { apart_from: apart } : {}) }),
    retry: false,
  });
  // What the last draft gets stays while the next one is looked up or when it is
  // refused, as long as its scores are the ones there are: a removed key takes them away.
  const [last, setLast] = useState<{ scores: string; preview: TrustPreview }>();
  if (preview.data && preview.data !== last?.preview) setLast({ scores, preview: preview.data });
  const shown = last?.scores === scores ? last.preview : undefined;

  const save = useAction(() => put<TrustView>("/admin/trust", { version: draft!.version, document: draft!.document }), {
    onSuccess: async (saved) => {
      // One that was asked for before the save would put back what it has replaced.
      await qc.cancelQueries({ queryKey: ["trust"] });
      qc.setQueryData(["trust"], saved);
      setDraft(null);
      setOutdated(false);
      toast.success("Saved");
    },
  });
  const saveError = save.error;
  useEffect(() => {
    if (saveError instanceof ApiError && saveError.status === 409) setOutdated(true);
  }, [saveError]);

  const trust = useMemo<Trust>(() => {
    const configured = new Set(view.configured.models);
    const rows = new Map(view.models.map((r) => [`${r.provider}/${r.model} ${r.effort ?? "default"}`, r.trust]));
    const before = (key: string, effort: string, work: string) => rows.get(`${key} ${effort}`)?.[work];
    const fixed = new Set(["execute", "review", ...view.configured.work_types]);
    const own = document.work_types.filter((t) => !fixed.has(t.id));
    const f = filter.trim().toLowerCase();
    const trusted = new Set(view.models.filter((r) => Object.keys(r.trust).length > 0).map((r) => `${r.provider}/${r.model}`));
    return {
      view,
      document,
      edit: (f) => setDraft((d) => ({ version: d?.version ?? view.version, base: d?.base ?? view.document, document: f(d?.document ?? view.document) })),
      changes: count,
      discard: () => {
        setDraft(null);
        setOutdated(false);
        void qc.invalidateQueries({ queryKey: ["trust"] });
      },
      save: () => save.mutate(undefined),
      saving: save.isPending,
      outdated,
      workTypes: [...view.work_types.filter((t) => fixed.has(t.id)).map((t) => ({ ...t, fixed: true })), ...own.map((t) => ({ ...t, fixed: false }))],
      models: models((count > 0 ? shown?.models : undefined) ?? view.models, document),
      level: (key, effort, work) => (configured.has(key) ? before(key, effort, work) : document.models[key]?.efforts?.[effort]?.[work]),
      before,
      isConfigured: (key) => configured.has(key),
      isTrusted: (key) => trusted.has(key),
      preview: shown,
      previewError: preview.error,
      layout,
      setLayout: (l) => {
        localStorage.setItem(LAYOUT, l);
        setLayoutState(l);
      },
      index,
      indexName: INDEXES.find(([k]) => k === index)![1],
      setIndex,
      apart,
      setApart,
      filter,
      setFilter,
      isFound: (m) => !f || `${m.key} ${view.matches[m.key]?.artificial_analysis?.title ?? ""} ${document.models[m.key]?.note ?? ""}`.toLowerCase().includes(f),
    };
  }, [view, document, count, shown, preview.error, outdated, save.isPending, layout, index, apart, filter, qc]);

  return <Context.Provider value={trust}>{children}</Context.Provider>;
}

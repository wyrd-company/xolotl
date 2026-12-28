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

  const document = draft?.document ?? view.document;
  const count = draft ? changes(draft.base, draft.document) : 0;
  const asked = useDebounced(document, 150);
  const fetched = Object.values(view.sources).map((s) => s.fetched_at);
  const preview = useQuery({
    queryKey: ["trust-preview", asked, apart, view.version, fetched],
    queryFn: () => post<TrustPreview>("/admin/trust/preview", { document: asked, ...(apart ? { apart_from: apart } : {}) }),
    placeholderData: (prev) => prev,
    retry: false,
  });

  const save = useAction(() => put<TrustView>("/admin/trust", { version: draft!.version, document: draft!.document }), {
    onSuccess: (saved) => {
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
      models: models((count > 0 ? preview.data?.models : undefined) ?? view.models, document),
      level: (key, effort, work) => (configured.has(key) ? before(key, effort, work) : document.models[key]?.efforts?.[effort]?.[work]),
      before,
      isConfigured: (key) => configured.has(key),
      isTrusted: (key) => trusted.has(key),
      preview: preview.data,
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
    };
  }, [view, document, count, preview.data, preview.error, outdated, save.isPending, layout, index, apart, qc]);

  return <Context.Provider value={trust}>{children}</Context.Provider>;
}

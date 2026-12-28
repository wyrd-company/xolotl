import { describe, expect, test } from "vitest";

import { addModel, addType, changes, models, offer, pareto, removeType, setLevel, setMatch, setNote, toggleAccount, typeId, usd, type TrustDocument, type TrustRow } from "./trust";

const empty: TrustDocument = { work_types: [], fetch_for: [], models: {} };

const row = (model: string, effort: string | null, cost: number | null, index: number | null): TrustRow => ({
  provider: "codex",
  model,
  effort,
  maker: "openai",
  trust: {},
  note: null,
  input_cost_per_token: null,
  output_cost_per_token: null,
  cost_per_task: cost,
  scores: { intelligence_index: index, engineering_index: null, strategy_and_ops_index: null, finance_and_accounting_index: null, economics_index: null, healthcare_and_medical_index: null, legal_index: null },
  tokens_per_second: null,
  best_effort: null,
  reachable: true,
  reachable_at: null,
});

describe("a draft", () => {
  test("goes back to where it was when each change is taken back", () => {
    let d = setLevel(empty, "codex/m", "high", "execute", "normal");
    d = setNote(d, "codex/m", "Careful.");
    d = setMatch(d, "codex/m", "openrouter", false);
    d = toggleAccount(d, "claude-1");
    expect(d.models["codex/m"]).toEqual({ efforts: { high: { execute: "normal" } }, note: "Careful.", match: { openrouter: false } });
    expect(changes(empty, d)).toBe(4);
    d = setLevel(d, "codex/m", "high", "execute", null);
    d = setNote(d, "codex/m", "");
    d = setMatch(d, "codex/m", "openrouter", null);
    d = toggleAccount(d, "claude-1");
    expect(changes(empty, d)).toBe(0);
    expect(d).toEqual(empty);
  });

  test("counts a level that changes once", () => {
    const a = setLevel(empty, "codex/m", "high", "execute", "low");
    expect(changes(a, setLevel(a, "codex/m", "high", "execute", "high"))).toBe(1);
  });

  test("loses the trust for a work type that is removed", () => {
    let d = addType(empty, " UI  design ");
    expect(d.work_types).toEqual([{ id: "ui-design", name: "UI  design" }]);
    d = setLevel(setLevel(d, "codex/m", "high", "ui-design", "low"), "codex/m", "high", "execute", "low");
    d = setLevel(d, "codex/n", "low", "ui-design", "high");
    expect(removeType(d, "ui-design")).toEqual(setLevel(empty, "codex/m", "high", "execute", "low"));
  });

  test("shows a model that it adds before the server lists it", () => {
    const d = addModel(empty, "antigravity/a/b");
    const all = models([row("m", "low", 1, 1), row("m", "high", 2, 2)], d);
    expect(all.map((m) => [m.key, m.rows.length])).toEqual([
      ["antigravity/a/b", 1],
      ["codex/m", 2],
    ]);
    expect(all[0]).toMatchObject({ provider: "antigravity", model: "a/b" });
  });
});

test("a work type gets the ID that the server gives it", () => {
  expect(["UI design", "  Write -- docs ", "!"].map(typeId)).toEqual(["ui-design", "write-docs", ""]);
});

test("an effort is on the frontier when nothing cheaper scores as high", () => {
  const rows = [row("a", "low", 1, 50), row("a", "high", 3, 70), row("b", "low", 2, 50), row("b", "high", 3, 60), row("c", null, null, 99), row("d", null, 0.5, null)];
  expect([...pareto(rows, "intelligence_index")]).toEqual(["codex/a low", "codex/a high", "codex/b high"]);
});

test("a cost keeps its first figures", () => {
  expect([null, 0.012, 0.5, 12].map(usd)).toEqual(["–", "$0.012", "$0.50", "$12.00"]);
});

test("an offer says what was first before the draft, passing over what can't be reached", () => {
  const down = { ...row("down", "high", 0.1, 90), reachable: false };
  const [cheap, dear] = [row("cheap", "low", 0.5, 50), row("dear", "high", 2, 80)];
  const preview = (draft: TrustRow[], saved: TrustRow[]) => {
    const at = (rows: TrustRow[]) => ({ execute: { low: rows, normal: rows, high: rows } });
    return { draft: at(draft), saved: at(saved), models: [], matches: {} };
  };
  expect(offer(preview([down, cheap, dear], [down, dear]), "execute", "low")).toMatchObject({ first: cheap, changed: true, was: "dear high" });
  expect(offer(preview([dear], [down, dear]), "execute", "low")).toMatchObject({ first: dear, changed: false });
  expect(offer(preview([dear], [down]), "execute", "low")).toMatchObject({ changed: true, was: "nothing" });
  expect(offer(undefined, "execute", "low")).toMatchObject({ rows: [], changed: false });
});

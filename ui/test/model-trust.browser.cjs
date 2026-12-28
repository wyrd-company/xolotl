// Run against the built UI with a synthetic API. Every figure is made up.
const assert = require("node:assert/strict");
const { chromium } = require("playwright");
const { serveBuild } = require("./serve-build.cjs");

const LEVELS = ["low", "normal", "high"];
const indexes = (n) => ({ intelligence_index: n, engineering_index: n - 5, strategy_and_ops_index: null, finance_and_accounting_index: null, economics_index: null, healthcare_and_medical_index: null, legal_index: null });

/** The efforts that the API lists: provider, model, effort, index, cost. */
const EFFORTS = [
  ["codex", "example-large", "low", 60, 0.9],
  ["codex", "example-large", "high", 80, 2.4],
  ["codex", "example-swift", "low", 44, 0.11],
  ["codex", "example-swift", "high", 57, 0.46],
  ["local", "homemade", null, null, null],
];

/** The parts of the API that the page uses, over a document kept here. */
function api() {
  const state = {
    version: 1,
    document: { work_types: [], fetch_for: [], models: { "codex/example-large": { note: "Careful.", efforts: { high: { execute: "high", review: "high" } } } } },
    keys: { artificial_analysis: true, openrouter: false },
    saves: [],
    conflict: false,
  };
  const rows = (document) =>
    [
      ...EFFORTS,
      ...Object.keys(document.models).filter((k) => document.models[k].outside).map((k) => [...k.split("/"), null, null, null]),
    ].map(([provider, model, effort, index, cost]) => {
      const entry = document.models[`${provider}/${model}`];
      const figures = state.keys.artificial_analysis && index != null;
      return {
        provider, model, name: model, effort, maker: provider === "codex" ? "openai" : null, trust: entry?.efforts?.[effort ?? "default"] ?? {},
        note: entry?.note ?? null, input_cost_per_token: null, output_cost_per_token: null, cost_per_task: figures ? cost : null,
        scores: figures ? indexes(index) : null, tokens_per_second: figures ? 80 : null, best_effort: null,
        reachable: entry?.outside ? null : true, reachable_at: null,
      };
    });
  const types = (document) => [{ id: "execute", name: "Execute" }, { id: "review", name: "Review" }, ...document.work_types];
  const offers = (document, apart) =>
    Object.fromEntries(types(document).map((t) => [t.id, Object.fromEntries(LEVELS.map((l, i) => [
      l,
      rows(document).filter((r) => LEVELS.indexOf(r.trust[t.id]) >= i && (!apart || (r.maker && r.maker !== apart))).sort((a, b) => (a.cost_per_task ?? 1e9) - (b.cost_per_task ?? 1e9)),
    ]))]));
  const source = (id, name, url) => ({
    name, url, key: state.keys[id], index_version: state.keys[id] && id === "artificial_analysis" ? 1.5 : null, fetched_at: state.keys[id] ? 1_800_000_000 : null,
    attempted_at: null, error: null, requests_left: state.keys[id] ? 95 : null, resets_at: null, reason: null, fetching: false,
  });
  const matches = Object.fromEntries(EFFORTS.map(([p, m, , index]) => [`${p}/${m}`, { artificial_analysis: index == null ? null : { identity: m, title: m, chosen: false }, openrouter: null }]));
  const view = () => ({
    version: state.version, document: state.document, configured: { work_types: [], models: [], fetch_for: false }, work_types: types(state.document),
    fetch_for: state.document.fetch_for, models: rows(state.document), matches,
    accounts: [{ id: "codex-1", provider: "codex", label: "First" }, { id: "codex-2", provider: "codex", label: "Second" }],
    sources: { artificial_analysis: source("artificial_analysis", "Artificial Analysis", "https://artificialanalysis.ai"), openrouter: source("openrouter", "OpenRouter", "https://openrouter.ai") },
    choices: { artificial_analysis: [{ identity: "x", title: "Something Else", slug: "something-else" }], openrouter: [] },
  });
  const answer = (method, path, body) => {
    if (path === "/admin/session") return [200, { authenticated: true, configured: true, user: "Fixture operator" }];
    if (path === "/admin/status") return [200, { version: "0", vault: { ok: true }, database: { ok: true } }];
    if (path === "/admin/trust/preview") {
      if (Object.values(body.document.models).some((m) => m.note?.includes("!"))) return [400, { error: { message: "the note has an exclamation mark" } }];
      return [200, { draft: offers(body.document, body.apart_from), saved: offers(state.document, body.apart_from), models: rows(body.document), matches }];
    }
    if (path === "/admin/trust" && method === "PUT") {
      if (state.conflict || body.version !== state.version) return [409, { error: { type: "conflict", message: "someone else has saved since you read this; read it again" } }];
      state.saves.push(body);
      state.document = body.document;
      state.version += 1;
    }
    if (path === "/admin/trust") return [200, view()];
    if (path === "/admin/scores/artificial-analysis/key" && method === "DELETE") {
      state.keys.artificial_analysis = false;
      return [200, view().sources.artificial_analysis];
    }
    return [404, { error: { message: `${method} ${path}` } }];
  };
  return { state, answer };
}

async function main() {
  const { server, url } = await serveBuild();
  let browser;
  try {
    browser = await chromium.launch();
    const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
    const errors = [];
    page.on("pageerror", (e) => errors.push(String(e)));
    const { state, answer } = api();
    let hold = null;
    await page.route("**/admin/**", async (route) => {
      const request = route.request();
      const path = new URL(request.url()).pathname;
      const [status, json] = answer(request.method(), path, request.postDataJSON());
      if (hold && request.method() === "GET" && path === "/admin/trust") {
        const { asked, release } = hold;
        hold = null;
        asked();
        await release;
      }
      return route.fulfill({ status, json });
    });
    await page.goto(url + "/#/models");
    const offered = page.getByRole("region", { name: "Offered" });
    const bar = page.getByRole("region", { name: "Ratings" });
    const cell = (type, i) => offered.getByRole("row").filter({ hasText: type }).getByRole("cell").nth(i);
    const level = (name) => page.getByRole("radiogroup", { name, exact: true });
    await cell("Execute", 1).getByText("example-large").waitFor();

    // A level changes what is offered before it is saved, beside what is offered now.
    await page.getByRole("button", { name: "example-swift codex" }).click();
    await level("Execute, up to: example-swift high").getByRole("radio", { name: "normal" }).check();
    await cell("Execute", 1).getByText("Now: example-large high").waitFor();
    await bar.getByText("1 change", { exact: true }).waitFor();
    assert.equal(state.saves.length, 0);

    // The keyboard changes it as well.
    await page.keyboard.press("ArrowRight");
    await cell("Execute", 2).getByText("Now: example-large high").waitFor();

    // The other layouts show the same draft, and nothing in the bar moves.
    const save = bar.getByRole("button", { name: "Save", exact: true });
    const where = await save.boundingBox();
    await bar.getByRole("button", { name: "By work" }).click();
    const lane = page.getByRole("region", { name: "Execute high" });
    await lane.getByText("example-swift").waitFor();
    assert.deepEqual(await save.boundingBox(), where);
    await lane.getByRole("button", { name: "Remove example-swift high from Execute high" }).click();
    await page.getByRole("region", { name: "Execute normal" }).getByText("example-swift").waitFor();
    await page.getByRole("region", { name: "Execute normal" }).getByText("Now: example-large high").waitFor();
    await lane.getByText("example-swift").waitFor({ state: "detached" });
    await page.getByRole("region", { name: "Review low" }).getByLabel("Add to Review low").fill("codex/example-swift low");
    await page.getByRole("region", { name: "Review low" }).getByText("example-swift").waitFor();
    const chip = page.locator("li[draggable=true]").filter({ hasText: "44 · $0.11" });
    await chip.dragTo(page.getByRole("region", { name: "Execute low" }));
    await page.getByRole("region", { name: "Execute low" }).getByText("low · 44 · $0.11").waitFor();
    await bar.getByRole("button", { name: "Chart" }).click();
    await page.getByRole("button", { name: "example-swift low" }).click();
    assert.equal(await level("Execute, up to: example-swift low").getByRole("radio", { name: "low" }).isChecked(), true);

    // So does what narrows them: the filter finds the same models in each,
    const filter = bar.getByRole("searchbox", { name: "Filter models" });
    const points = page.getByRole("group", { name: "Intelligence index by cost per task" }).getByRole("button");
    assert.equal(await points.count(), 4);
    await filter.fill("large");
    await points.nth(2).waitFor({ state: "detached" });
    assert.deepEqual(await points.evaluateAll((all) => all.map((p) => p.getAttribute("aria-label"))), ["example-large low", "example-large high"]);
    await page.getByRole("combobox", { name: "Model", exact: true }).getByText("codex/example-large").waitFor();
    await filter.fill("nothing like it");
    await page.getByText("No model matches.").waitFor();
    await filter.fill("swift");
    await bar.getByRole("button", { name: "By work" }).click();
    assert.equal(await filter.inputValue(), "swift");
    assert.equal(await page.locator("li[draggable=true]").count(), 2);
    await filter.fill("");

    // and the maker that is left out can be put back where it is missed.
    const makers = offered.getByRole("combobox", { name: "Makers" });
    await makers.click();
    await page.getByRole("option", { name: "Apart from openai" }).click();
    const swift = page.getByRole("region", { name: "Execute normal" }).getByText("example-swift");
    await swift.waitFor({ state: "detached" });
    for (const layout of ["Table", "Chart", "By work"]) {
      await bar.getByRole("button", { name: layout }).click();
      assert.equal(await makers.innerText(), "Apart from openai", layout);
    }
    await makers.click();
    await page.getByRole("option", { name: "Every maker" }).click();
    await swift.waitFor();

    // Each says why a draft can't be saved.
    await page.getByRole("button", { name: "Careful." }).click();
    await page.keyboard.type("!");
    for (const layout of ["By work", "Chart", "Table"]) {
      await bar.getByRole("button", { name: layout }).click();
      await bar.getByRole("alert").getByText("the note has an exclamation mark").waitFor();
      assert.equal(await save.isDisabled(), true, layout);
      if (layout === "By work") assert.equal(await swift.isVisible(), true, "the lanes stay");
    }
    await page.getByRole("button", { name: "Careful.!" }).click();
    await page.keyboard.press("Backspace");
    await page.keyboard.press("Enter");
    await bar.getByRole("alert").waitFor({ state: "detached" });

    // A work type, a model that xolotl doesn't route, a note, and an account.
    await bar.getByRole("button", { name: "Add a work type" }).click();
    await bar.getByLabel("Work type", { exact: true }).fill("review");
    await bar.getByText("Already there").waitFor();
    await bar.getByLabel("Work type", { exact: true }).fill("UI design");
    await page.keyboard.press("Enter");
    await bar.getByRole("button", { name: "Add a model" }).click();
    await bar.getByLabel("Provider").fill("elsewhere");
    await bar.getByLabel("Model", { exact: true }).fill("example-pro");
    await page.keyboard.press("Enter");
    await level("UI design, up to: example-pro").getByRole("radio", { name: "high" }).check();
    await page.getByRole("button", { name: "Careful." }).click();
    const link = `https://example.com/${"x".repeat(80)}`;
    await page.keyboard.type(` And slow. ${link}`);
    await page.keyboard.press("Enter");
    await page.getByRole("checkbox", { name: "codex Second" }).click();
    // The page asks again shortly before, and is answered after the save with what was there then.
    let release;
    const asked = new Promise((asked) => (hold = { asked, release: new Promise((r) => (release = r)) }));
    await page.evaluate(() => window.dispatchEvent(new Event("visibilitychange")));
    await asked;
    await save.click();
    await page.getByText("Saved", { exact: true }).waitFor();
    release();
    await page.waitForTimeout(300);
    // Without waiting for it: the next refresh would bring it back.
    assert.equal(await level("UI design, up to: example-pro").count(), 1, "a late answer took the place of what was saved");
    assert.deepEqual(state.saves, [{
      version: 1,
      document: {
        work_types: [{ id: "ui-design", name: "UI design" }],
        fetch_for: ["codex-2"],
        models: {
          "codex/example-large": { note: `Careful. And slow. ${link}`, efforts: { high: { execute: "high", review: "high" } } },
          "codex/example-swift": { efforts: { high: { execute: "normal" }, low: { review: "low", execute: "low" } } },
          "elsewhere/example-pro": { outside: true, efforts: { default: { "ui-design": "high" } } },
        },
      },
    }]);
    await bar.getByText(/change/).waitFor({ state: "detached" });

    // Removing a work type removes its trust. Discarding brings both back.
    await offered.getByRole("button", { name: "Remove UI design" }).click();
    await bar.getByText("2 changes", { exact: true }).waitFor();
    await bar.getByRole("button", { name: "Discard" }).click();
    await offered.getByText("UI design").waitFor();

    // Someone else saves in between. The draft stays, and can't undo what they saved.
    state.conflict = true;
    await level("Review, up to: example-swift high").getByRole("radio", { name: "high" }).check();
    await save.click();
    await bar.getByText("Someone else has saved since").waitFor();
    assert.equal(await save.isDisabled(), true);
    assert.equal(await level("Review, up to: example-swift high").getByRole("radio", { name: "high" }).isChecked(), true);
    state.conflict = false;
    await bar.getByRole("button", { name: "Discard and reload" }).click();
    assert.equal(await level("Review, up to: example-swift high").getByRole("radio", { name: "none" }).isChecked(), true);

    // Removing a key takes two presses, and its figures go too, also from what a refused draft leaves shown.
    await page.getByRole("button", { name: "Careful. And slow." }).click();
    await page.keyboard.type("!");
    await bar.getByRole("alert").waitFor();
    await offered.getByText("$2.40").first().waitFor();
    const sources = page.getByRole("region", { name: "Sources" });
    await sources.getByRole("button", { name: "Change key" }).click();
    await sources.getByRole("button", { name: "Remove key", exact: true }).click();
    assert.equal(state.keys.artificial_analysis, true);
    await sources.getByRole("button", { name: "Remove key and figures" }).click();
    await page.getByRole("table", { name: "Trusted" }).getByText("$2.40").waitFor({ state: "detached" });
    await page.waitForTimeout(300);
    assert.equal(await bar.getByRole("alert").isVisible(), true);
    for (const layout of ["By work", "Chart", "Table"]) {
      await bar.getByRole("button", { name: layout }).click();
      assert.equal(await page.getByText("$").count(), 0, `${layout} shows figures of a source without a key`);
    }
    await bar.getByRole("button", { name: "Discard" }).click();
    await cell("Execute", 0).getByText("example-large").waitFor();

    // On a phone nothing is wider than the screen, in any layout.
    await page.setViewportSize({ width: 390, height: 844 });
    for (const layout of ["Table", "Chart", "By work"]) {
      await bar.getByRole("button", { name: layout }).click();
      const over = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
      assert.equal(over, 0, `${layout} is ${over}px wider than a phone`);
    }
    assert.deepEqual(errors, []);
    console.log("Trust drafts, layouts, filters, lanes, rejections, conflicts, keys and phone width passed.");
  } finally {
    if (browser) await browser.close();
    await new Promise((resolve) => server.close(resolve));
  }
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});

// ---
// relationships:
//   tests: reset-credits
// ---
import { expect, test } from "vitest";
import { dateTime } from "./format";
import { heldResets, resetCreditsSummary } from "./reset-credits";

const account = (count: number | null | undefined) => ({ usage: { account_id: "example", fetched_at: 0, windows: [], raw: { reset_credits: count } } });

test("sums the whole pool, including disabled and cooling accounts", () => {
  expect(resetCreditsSummary([account(1)])).toBe("1 reset credit available");
  expect(resetCreditsSummary([account(0)])).toBe("0 reset credits available");
  const pool = [account(1), { ...account(2), enabled: false }, { ...account(3), cooldown_until: 9999999999 }];
  expect(resetCreditsSummary(pool)).toBe("6 reset credits available");
});

test("distinguishes unknown counts from zero and labels partial totals", () => {
  expect(resetCreditsSummary([])).toBe("Reset credits unknown");
  expect(resetCreditsSummary([{ usage: null }, account(null)])).toBe("Reset credits unknown");
  expect(resetCreditsSummary([account(0), { usage: { ...account(0).usage, raw: null } }])).toBe("0 reset credits available · 1 account unknown");
  expect(resetCreditsSummary([account(2), account(undefined)])).toBe("2 reset credits available · 1 account unknown");
  expect(resetCreditsSummary([account(2), account(undefined), { usage: null }])).toBe("2 reset credits available · 2 accounts unknown");
});

test("rejects malformed counts without hiding known zero", () => {
  expect(resetCreditsSummary([account(NaN), account(-1), account(1.5), account(Infinity), account(0)])).toBe("0 reset credits available · 4 accounts unknown");
});

test("says what each held reset refills, and does not take an unknown kind for a full reset", () => {
  const usage = (raw: unknown) => ({ account_id: "example", fetched_at: 0, windows: [], raw });
  const expires_at = 4_070_908_800;
  const held = [
    { expires_at, count: 1, refills: ["7d-fable"], gives_back_weekly: true },
    { expires_at, count: 2, refills: ["5h", "7d"], gives_back_weekly: false },
    { expires_at: null, count: 1, refills: null, gives_back_weekly: null },
    { expires_at: null, count: 1 },
  ];
  expect(heldResets(usage({ reset_credits: 5, held_resets: held }))).toEqual([
    `1 × 7d-fable and part of 7d · expires ${dateTime(expires_at)}`,
    `2 × 5h + 7d · expires ${dateTime(expires_at)}`,
    "1 × Unknown kind · does not expire",
    "1 × Unknown kind · does not expire",
  ]);
  for (const none of [null, usage(null), usage({}), usage({ held_resets: null }), usage({ held_resets: [] })]) expect(heldResets(none)).toEqual([]);
});

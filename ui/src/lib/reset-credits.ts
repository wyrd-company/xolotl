// ---
// relationships:
//   references: ../../../docs/user/accounts.md
// ---
import type { Account, AccountUsage } from "./api";
import { dateTime } from "./format";

/** Snapshots from before 0.9.6 lack the last two. */
type HeldReset = { expires_at: number | null; count: number; refills?: string[] | null; gives_back_weekly?: boolean | null };

export function resetCredits(usage: AccountUsage | null): number | undefined {
  const raw = usage?.raw;
  if (!raw || typeof raw !== "object" || !("reset_credits" in raw)) return undefined;
  const count = raw.reset_credits;
  return typeof count === "number" && Number.isSafeInteger(count) && count >= 0 ? count : undefined;
}

/** What each held reset of the last poll refills and when it expires, one line for each kind and expiry. */
export function heldResets(usage: AccountUsage | null): string[] {
  const raw = usage?.raw;
  if (!raw || typeof raw !== "object" || !("held_resets" in raw) || !Array.isArray(raw.held_resets)) return [];
  return (raw.held_resets as HeldReset[]).map((r) => {
    const refills = r.refills ? r.refills.join(" + ") : "Unknown kind";
    const part = r.gives_back_weekly ? " and part of 7d" : "";
    return `${r.count} × ${refills}${part} · ${r.expires_at == null ? "does not expire" : `expires ${dateTime(r.expires_at)}`}`;
  });
}

/** A partial pool total must not imply unknown accounts have zero credits. */
export function resetCreditsSummary(pool: Pick<Account, "usage">[]): string {
  const known = pool.map((a) => resetCredits(a.usage)).filter((count) => count !== undefined);
  if (known.length === 0) return "Reset credits unknown";
  const total = known.reduce((sum, count) => sum + count, 0);
  const label = `${total} reset credit${total === 1 ? "" : "s"} available`;
  const unknown = pool.length - known.length;
  return unknown === 0 ? label : `${label} · ${unknown} account${unknown === 1 ? "" : "s"} unknown`;
}

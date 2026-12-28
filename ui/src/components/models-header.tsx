// ---
// relationships:
//   implements: ../../../docs/design/model-trust.md
// ---
import type { ReactNode } from "react";
import { NavLink } from "react-router";

import { PageHeader } from "@/components/layout";
import { cn } from "@/lib/utils";

const TABS = [
  { to: "/models", label: "Trust", end: true },
  { to: "/models/catalog", label: "Catalog", end: false },
];

/** The title of both views of the models, with the way from one to the other. */
export function ModelsHeader({ description }: { description?: ReactNode }) {
  return (
    <PageHeader title="Models" description={description}>
      <nav aria-label="Models" className="flex flex-wrap gap-2">
        {TABS.map((t) => (
          <NavLink
            key={t.to}
            to={t.to}
            end={t.end}
            className={({ isActive }) =>
              cn(
                "border-input bg-card focus-visible:ring-ring/50 inline-flex h-9 items-center rounded-full border px-4 text-sm transition-colors outline-none focus-visible:ring-[3px]",
                isActive && "bg-foreground text-background border-foreground",
              )
            }
          >
            {t.label}
          </NavLink>
        ))}
      </nav>
    </PageHeader>
  );
}

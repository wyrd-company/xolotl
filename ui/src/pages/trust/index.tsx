// ---
// relationships:
//   implements: ../../../../docs/design/model-trust.md
// ---
import { ModelsHeader } from "@/components/models-header";
import { QueryError } from "@/components/layout";

import { ByWorkLayout } from "./by-work";
import { ChartLayout } from "./chart";
import { Choices } from "./controls";
import { Sources } from "./sources";
import { TrustProvider, useTrust, useTrustView } from "./state";
import { TableLayout } from "./table";

function Layout() {
  const { layout } = useTrust();
  return layout === "chart" ? <ChartLayout /> : layout === "work" ? <ByWorkLayout /> : <TableLayout />;
}

export function TrustPage() {
  const view = useTrustView();
  return (
    <>
      <ModelsHeader />
      <QueryError error={view.error} />
      {view.isPending && (
        <p role="status" className="text-muted-foreground text-sm">
          Loading models…
        </p>
      )}
      {view.data && (
        <TrustProvider view={view.data}>
          <Choices />
          <Sources />
          <Layout />
        </TrustProvider>
      )}
    </>
  );
}

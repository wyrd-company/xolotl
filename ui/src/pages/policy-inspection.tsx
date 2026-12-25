import { Empty, Mono } from "@/components/layout";
import { Section, SectionContent } from "@/components/section";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { ApiError, type PolicyView } from "@/lib/api";

export function SavedPolicyWarnings({ warnings }: { warnings: string[] }) {
  if (!warnings.length) return null;
  return (
    <Alert variant="warning" role="status" aria-label="Saved policy warnings">
      <AlertTitle>Policy saved with warnings</AlertTitle>
      <AlertDescription><ul className="list-disc pl-5">{warnings.map((warning, i) => <li key={i}>{warning}</li>)}</ul></AlertDescription>
    </Alert>
  );
}

/** Server-resolved draft, just like policies view. */
export function PolicyInspection({ view, error, pending, retry }: { view?: PolicyView; error: Error | null; pending: boolean; retry: () => void }) {
  const validationError = error instanceof ApiError && error.status === 400;
  return (
    <Section id="policy-routes" title="Resolved models" description="The model names keys see on each provider's path. This preview includes unsaved changes.">
      <SectionContent className="flex flex-col gap-4" aria-busy={pending}>
        {pending && <p role="status" className="text-muted-foreground text-sm">Resolving policy…</p>}
        {validationError ? (
          <p className="text-muted-foreground text-sm">Correct the policy validation message above to resolve models.</p>
        ) : error ? (
          <Alert variant="destructive" role="alert"><AlertTitle>Could not resolve policy</AlertTitle><AlertDescription><p>{error.message}</p><Button type="button" variant="outline" disabled={pending} onClick={retry}>Retry</Button></AlertDescription></Alert>
        ) : view && (
          <>
            {view.models.length ? (
              <Table aria-label="Resolved models">
                <TableHeader><TableRow><TableHead>Path</TableHead><TableHead>Model name</TableHead><TableHead>Provider's name</TableHead><TableHead>Endpoints</TableHead></TableRow></TableHeader>
                <TableBody>{view.models.map((model) => (
                  <TableRow key={`${model.provider} ${model.name}`}>
                    <TableCell><Mono>/{model.provider}</Mono></TableCell>
                    <TableCell><Mono className="break-all">{model.name}</Mono></TableCell>
                    <TableCell><Mono className="break-all">{model.model}</Mono></TableCell>
                    <TableCell>{model.endpoints.join(", ")}</TableCell>
                  </TableRow>
                ))}</TableBody>
              </Table>
            ) : <Empty>No resolved models. Choose providers and allow models.</Empty>}
            <h3 className="text-sm font-semibold">Subscription accounts</h3>
            {view.accounts === null ? (
              <Alert variant="destructive" role="alert"><AlertTitle>Could not read the accounts</AlertTitle><AlertDescription><p>Account availability is unknown. The resolved models can still be inspected.</p><Button type="button" variant="outline" disabled={pending} onClick={retry}>Retry accounts</Button></AlertDescription></Alert>
            ) : Object.keys(view.accounts).length ? (
              <dl className="grid gap-x-4 gap-y-2 text-sm sm:grid-cols-[auto_1fr]">{Object.entries(view.accounts).map(([provider, ids]) => (
                <div key={provider} className="contents"><dt className="font-mono">{provider}</dt><dd className="break-all">{ids.length ? ids.join(", ") : "No accounts"}</dd></div>
              ))}</dl>
            ) : <p className="text-muted-foreground text-sm">No subscription providers allowed.</p>}
          </>
        )}
        {!error && !view && !pending && <p className="text-muted-foreground text-sm">Configure the policy to preview its models.</p>}
      </SectionContent>
    </Section>
  );
}

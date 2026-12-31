import { useState } from "react";
import { toast } from "sonner";
import { AccountLogin } from "@/pages/add-account";
import { useQuery } from "@tanstack/react-query";
import { Link, useSearchParams } from "react-router";

import { CatalogRefresh } from "@/components/catalog-refresh";
import { accountName, AccountStateBadge, AccountUsageSnapshot, WindowsSummary } from "@/components/account-state";
import { Confirm } from "@/components/confirm";
import { Empty, Mono, PageHeader, QueryError } from "@/components/layout";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle, DialogTrigger } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { del, get, post, PROVIDER_NAMES, SUB_PROVIDERS, type Account, type AccountKindInfo, type AccountUsage, type CatalogRefreshResult, type ProviderAccount, type Status } from "@/lib/api";
import { ProviderAccounts } from "@/pages/provider-accounts";
import { heldResets, resetCredits, resetCreditsSummary } from "@/lib/reset-credits";
import { dateTime, relative } from "@/lib/format";
import { useAction } from "@/lib/hooks";
import { priorityError, normalizePriority } from "@/lib/priority";

export function AccountsPage() {
  const [search, setSearch] = useSearchParams();
  const [filter, setFilter] = useState(search.get("kind") === "providers" ? "providers" : "all");
  const accounts = useQuery({
    queryKey: ["accounts"],
    queryFn: () => get<Account[]>("/admin/accounts"),
    refetchInterval: 30_000,
  });
  const providers = useQuery({ queryKey: ["providers"], queryFn: () => get<ProviderAccount[]>("/admin/providers") });
  const kinds = useQuery({ queryKey: ["account-kinds"], queryFn: () => get<AccountKindInfo[]>("/admin/account-kinds"), staleTime: Infinity });
  const status = useQuery({
    queryKey: ["status"],
    queryFn: () => get<Status>("/admin/status"),
  });
  const all = accounts.data ?? [];
  const shown = filter === "all" ? all : all.filter((a) => a.provider === filter);
  const providerAccounts = providers.data ?? [];
  const showPools = filter !== "providers";
  const showProviders = filter === "all" || filter === "providers";
  const refreshing =
    filter === "all"
      ? [...SUB_PROVIDERS, ...providerAccounts.filter((p) => p.enabled).map((p) => p.name)]
      : filter === "providers"
        ? providerAccounts.filter((p) => p.enabled).map((p) => p.name)
        : [filter];
  const sub = status.data?.subscription;

  return (
    <>
      <PageHeader
        title="Accounts"
        description={
          sub && (
            <>
              Pools: strategy {sub.strategy} · session affinity {Math.round(sub.session_affinity_secs / 60)} min · accounts above{" "}
              {sub.soft_limit_percent}% are used last
            </>
          )
        }
      >
        <Button asChild>
          <Link to="/accounts/add">Add account</Link>
        </Button>
      </PageHeader>
      <QueryError error={accounts.error ?? providers.error} />

      <Tabs value={filter} onValueChange={setFilter}>
        <TabsList aria-label="Account kind">
          <TabsTrigger value="all">All ({all.length + providerAccounts.length})</TabsTrigger>
          {SUB_PROVIDERS.map((p) => (
            <TabsTrigger key={p} value={p}>
              {PROVIDER_NAMES[p]} ({all.filter((a) => a.provider === p).length})
            </TabsTrigger>
          ))}
          <TabsTrigger value="providers">Providers ({providerAccounts.length})</TabsTrigger>
        </TabsList>
      </Tabs>

      <CatalogRefresh providers={refreshing} />

      {showPools && (
      <Card className="py-0">
        <Table className="min-w-[960px]">
          <TableHeader>
            <TableRow>
              <TableHead>Account</TableHead>
              <TableHead>Plan</TableHead>
              <TableHead>State</TableHead>
              <TableHead>Usage</TableHead>
              <TableHead>Priority</TableHead>
              <TableHead>Last used</TableHead>
              <TableHead>
                <span className="sr-only">Actions</span>
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {shown.map((a) => (
              <AccountRow
                key={a.id}
                account={a}
                open={search.get("account") === a.id}
                onOpenChange={(open) => setSearch(open ? { account: a.id } : {})}
              />
            ))}
          </TableBody>
        </Table>
        {accounts.isSuccess && shown.length === 0 && (
          <Empty>
            No subscription accounts yet. <Link to="/accounts/add">Add one</Link>.
          </Empty>
        )}
      </Card>
      )}
      {showProviders && <ProviderAccounts providers={providerAccounts} kinds={kinds.data} loaded={providers.isSuccess} />}
    </>
  );
}

function AccountRow({ account: a, open, onOpenChange }: { account: Account; open: boolean; onOpenChange: (open: boolean) => void }) {
  const [lastUsage, setLastUsage] = useState<AccountUsage | null>(null);
  const inv = {
    invalidate: [["accounts"], ["status"], ["catalog"], ["catalog-routes"], ["catalog-status"], ["policy-view"]],
  };
  const refresh = useAction(() => post<AccountUsage>(`/admin/accounts/${a.id}/usage`), {
    ...inv,
    success: "Usage refreshed",
    onSuccess: setLastUsage,
  });
  const usage = a.usage && (!lastUsage || a.usage.fetched_at >= lastUsage.fetched_at) ? a.usage : lastUsage;
  const toggle = useAction(() => post(`/admin/accounts/${a.id}/${a.enabled ? "disable" : "enable"}`), {
    ...inv,
    success: a.enabled ? "Account disabled" : "Account enabled",
  });

  return (
    <TableRow>
      <TableCell>
        <div className="font-medium">{accountName(a)}</div>
        <Mono className="text-muted-foreground text-xs">
          {a.provider} · {a.id}
        </Mono>
      </TableCell>
      <TableCell>{a.plan ?? "-"}</TableCell>
      <TableCell>
        <AccountStateBadge account={a} />
      </TableCell>
      <TableCell>
        <div className="flex flex-col gap-1">
          <WindowsSummary windows={usage?.windows} />
          {(a.provider === "codex" || a.provider === "claude") && (
            <span className="text-muted-foreground text-xs">{resetCreditsSummary([{ usage }])}</span>
          )}
        </div>
      </TableCell>
      <TableCell className="font-mono">{a.priority_decimal}</TableCell>
      <TableCell className="whitespace-nowrap">{relative(a.last_used_at)}</TableCell>
      <TableCell>
        <div className="flex justify-end gap-2">
          <Button size="sm" variant="outline" disabled={refresh.isPending} onClick={() => refresh.mutate(undefined)}>
            {refresh.isPending ? "Refreshing…" : "Refresh usage"}
          </Button>
          <RefreshModels account={a} />
          <Button size="sm" variant="outline" disabled={toggle.isPending} onClick={() => toggle.mutate(undefined)}>
            {a.enabled ? "Disable" : "Enable"}
          </Button>
          <AccountDetails
            account={a}
            open={open}
            onOpenChange={onOpenChange}
            usage={usage}
            usageError={refresh.error}
            refreshingUsage={refresh.isPending}
            onRefreshUsage={() => refresh.mutate(undefined)}
          />
        </div>
      </TableCell>
    </TableRow>
  );
}

function AccountDetails({
  account: a,
  open,
  onOpenChange: setOpen,
  usage,
  usageError,
  refreshingUsage,
  onRefreshUsage,
}: {
  account: Account;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  usage: AccountUsage | null;
  usageError: Error | null;
  refreshingUsage: boolean;
  onRefreshUsage: () => void;
}) {
  const [priority, setPriority] = useState(a.priority_decimal);
  const inv = {
    invalidate: [["accounts"], ["status"], ["catalog"], ["catalog-routes"], ["catalog-status"], ["policy-view"]],
  };
  const [priorityTouched, setPriorityTouched] = useState(false);
  const error = priorityTouched ? priorityError(priority) : null;
  const setPrio = useAction((p: string) => post(`/admin/accounts/${a.id}/priority`, { priority: p }), {
    ...inv,
    success: "Priority saved",
  });
  const reset = useAction(() => post<{ catalog_refresh: CatalogRefreshResult }>(`/admin/accounts/${a.id}/reset`), {
    ...inv,
    success: "Cooldown and auth failure cleared",
    onSuccess: (r) => showModels(r.catalog_refresh),
  });
  const remove = useAction(() => del(`/admin/accounts/${a.id}`), {
    ...inv,
    success: "Account removed",
    onSuccess: () => setOpen(false),
  });

  return (
    <Dialog
      open={open}
      onOpenChange={(o) => {
        setOpen(o);
        if (o) {
          setPriority(a.priority_decimal);
          setPriorityTouched(false);
        }
      }}
    >
      <DialogTrigger asChild>
        <Button size="sm" variant="ghost" aria-label={`Details for ${accountName(a)}`}>
          Details
        </Button>
      </DialogTrigger>
      <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-xl">
        <DialogHeader>
          <DialogTitle>{accountName(a)}</DialogTitle>
          <DialogDescription>
            <Mono>
              {a.provider} · {a.id}
            </Mono>
          </DialogDescription>
        </DialogHeader>
        <CatalogRefresh providers={[a.provider]} />
        <dl className="grid grid-cols-[max-content_1fr] gap-x-4 gap-y-2 text-sm">
          <dt className="text-muted-foreground">State</dt>
          <dd>
            <AccountStateBadge account={a} />
          </dd>
          {a.label && a.label !== a.email && (
            <>
              <dt className="text-muted-foreground">Label</dt>
              <dd>{a.label}</dd>
            </>
          )}
          <dt className="text-muted-foreground">Plan</dt>
          <dd>{a.plan ?? "-"}</dd>
          {(a.provider === "codex" || a.provider === "claude") && (
            <>
              <dt className="text-muted-foreground">Reset credits</dt>
              <dd>
                {resetCredits(usage) ?? "Unknown"}
                {heldResets(usage).map((line, i) => (
                  <div key={i} className="text-muted-foreground text-xs">
                    {line}
                  </div>
                ))}
              </dd>
            </>
          )}
          {a.cooldown_reason && (
            <>
              <dt className="text-muted-foreground">Cooldown reason</dt>
              <dd>{a.cooldown_reason}</dd>
            </>
          )}
          {a.last_error && (
            <>
              <dt className="text-muted-foreground">Last error</dt>
              <dd className="break-words">{a.last_error}</dd>
            </>
          )}
          {a.expires_at != null && (
            <>
              <dt className="text-muted-foreground">Token expires</dt>
              <dd>{relative(a.expires_at)}</dd>
            </>
          )}
          {a.unsaved && (
            <>
              <dt className="text-muted-foreground">Vault</dt>
              <dd className="text-warning">Writing the refreshed token to OpenBao failed. Xolotl is retrying.</dd>
            </>
          )}
          <dt className="text-muted-foreground">Added</dt>
          <dd>{dateTime(a.created_at)}</dd>
          <dt className="text-muted-foreground">Hub index</dt>
          <dd>
            <Mono>{a.auth_index}</Mono>
          </dd>
        </dl>
        {usage && <AccountUsageSnapshot usage={usage} />}
        {usageError && (
          <div role="alert" className="bg-danger-muted text-destructive rounded-md px-4 py-3 text-sm wrap-anywhere">
            <p className="font-medium">Usage refresh failed</p>
            <p>{usageError.message}</p>
            {usage && <p>The last fetched usage is still shown.</p>}
          </div>
        )}
        <Button className="self-start" variant="outline" disabled={refreshingUsage} onClick={onRefreshUsage}>
          {refreshingUsage ? "Refreshing…" : usageError ? "Retry usage fetch" : "Refresh usage"}
        </Button>
        <form
          className="flex flex-col gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            setPriorityTouched(true);
            if (priorityError(priority)) {
              e.currentTarget.querySelector("input")?.focus();
              return;
            }
            setPrio.mutate(normalizePriority(priority));
          }}
        >
          <div className="flex flex-col gap-2">
            <Label htmlFor={`prio-${a.id}`}>Priority (higher is used first)</Label>
            <Input
              id={`prio-${a.id}`}
              type="text"
              inputMode="text"
              className="font-mono"
              aria-invalid={!!error}
              aria-describedby={`prio-help-${a.id}${error ? ` prio-error-${a.id}` : ""}`}
              onBlur={() => setPriorityTouched(true)}
              value={priority}
              onChange={(e) => setPriority(e.target.value)}
            />
          </div>
          <p id={`prio-help-${a.id}`} className="text-muted-foreground text-sm">
            Whole number from −9223372036854775808 to 9223372036854775807.
          </p>
          {error && <p id={`prio-error-${a.id}`} role="alert" className="text-destructive text-sm">{error}</p>}
          {setPrio.error && <p role="alert" className="text-destructive text-sm">{setPrio.error.message} Your entered priority is kept; try saving again.</p>}
          <Button type="submit" className="self-start" variant="outline" disabled={setPrio.isPending || (!priorityError(priority) && normalizePriority(priority) === a.priority_decimal)}>
            {setPrio.isPending ? "Saving…" : "Save priority"}
          </Button>
        </form>
        <p className="text-muted-foreground text-sm">
          Retry clears Xolotl’s auth failure and cooldown. It preserves the account’s enabled state, credential and provider quota.
        </p>
        {a.provider === "opencode-go" ? <ReplaceKey account={a} /> : <AccountLogin provider={a.provider} />}
        {reset.error && (
          <p role="alert" className="text-destructive text-sm wrap-anywhere">Account retry failed. {reset.error.message}</p>
        )}
        <div className="flex flex-wrap gap-2 border-t pt-4">
          <Button variant="outline" disabled={reset.isPending} onClick={() => reset.mutate(undefined)}>
            {reset.isPending ? "Retrying…" : "Retry"}
          </Button>
          <Confirm
            title="Remove this account?"
            description="Its credentials are deleted from OpenBao. Add the account again to restore it."
            action="Remove"
            onConfirm={() => remove.mutate(undefined)}
          >
            <Button variant="destructive" disabled={remove.isPending}>
              Remove
            </Button>
          </Confirm>
        </div>
      </DialogContent>
    </Dialog>
  );
}

function showModels(r: CatalogRefreshResult) {
  if (r.error) toast.error(`${r.provider}: ${r.error}`);
  else toast.success(`${r.provider}: ${r.models} models found`);
}

function RefreshModels({ account: a }: { account: Account }) {
  const refresh = useAction(() => post<CatalogRefreshResult>(`/admin/accounts/${a.id}/models`), {
    invalidate: [["catalog"], ["catalog-routes"], ["catalog-status"], ["policy-view"], ["status"]],
    onSuccess: showModels,
  });
  return (
    <Button size="sm" variant="outline" disabled={refresh.isPending} onClick={() => refresh.mutate(undefined)}>
      Refresh models
    </Button>
  );
}

function ReplaceKey({ account: a }: { account: Account }) {
  const [key, setKey] = useState("");
  const replace = useAction(
    () =>
      post<{ catalog_refresh: CatalogRefreshResult }>(`/admin/accounts/${a.id}/key`, {
        api_key: key.trim(),
      }),
    {
      invalidate: [["accounts"], ["status"], ["catalog"], ["catalog-routes"], ["catalog-status"], ["policy-view"]],
      success: "Key replaced",
      onSuccess: (r) => {
        setKey("");
        showModels(r.catalog_refresh);
      },
    },
  );
  return (
    <form
      className="flex flex-col gap-2"
      onSubmit={(e) => {
        e.preventDefault();
        replace.mutate(undefined);
      }}
    >
      <Label htmlFor={`key-${a.id}`}>Replace key</Label>
      <Input id={`key-${a.id}`} type="password" autoComplete="off" value={key} onChange={(e) => setKey(e.target.value)} />
      <Button type="submit" className="self-start" disabled={!key.trim() || replace.isPending}>
        Replace key
      </Button>
    </form>
  );
}

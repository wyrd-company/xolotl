---
title: Automate client key provisioning
order: 19
product: xolotl
---

A provisioning script or workspace controller does not need the bootstrap admin token to issue or revoke client keys. Give it a dedicated client key whose policy grants the `keys` scope and lists the target policies in `key_policies`.

## 1. Create a provisioner policy and key

Create a policy naming the exact target policies the script may manage (`key_policies` supports no wildcards and a policy cannot list itself):

```toml
name = "provisioner"
description = "Issues keys for new workspaces"
scopes = ["keys"]
key_policies = ["workspaces"]
```

Upload the policy and issue the provisioner key:

```sh
xolotl policies put provisioner.toml
xolotl keys issue --policy provisioner --name robot
```

Target policies listed in `key_policies` must restrict their scopes to `proxy`, `mcp`, and `egress`. Attempting to manage keys for a policy with broader scopes (such as `admin`, `management`, `keys`, or `budget`) or an unloaded policy returns HTTP `403`.

The provisioner reads its key from OpenBao (`secret/xolotl/keys/provisioner/robot`) and sends it as `Authorization: Bearer <provisioner-key>`.

| Allowed with `keys` scope | Refused with `403` |
|---|---|
| `POST /admin/keys` under a listed policy | Creating, reading, or deleting policies |
| `GET /admin/keys` (filtered to listed policies) | Accessing accounts, providers, MCP servers, usage, or status |
| `DELETE /admin/keys/{policy}/{name}` | Enabling or rotating keys |
| `POST /admin/keys/{policy}/{name}/disable` | Calling LLM endpoints (unless policy also grants `proxy`) |

## 2. Issue keys idempotently

Send `POST /admin/keys` with `policy`, `name`, and optional `description` and `ttl_secs` (omitting `ttl_secs` creates a non-expiring key). The endpoint never returns the raw secret; it writes the key to OpenBao and returns its `vault_path`.

```sh
curl -fsS -X POST "$XOLOTL_URL/admin/keys" \
  -H "Authorization: Bearer $PROVISIONER_KEY" \
  -H "Content-Type: application/json" \
  -d '{"policy": "workspaces", "name": "dev-01", "description": "Dev workspace", "ttl_secs": 2592000}'
```

| Status | `status` field | Meaning |
|---|---|---|
| `201` | `created` | New key written to OpenBao at `vault_path` |
| `200` | `exists` | Live key already exists; nothing changed (check returned `disabled` and `expires_at`) |
| `400` | — | Invalid key name, missing policy, or out-of-range `ttl_secs` |
| `403` | — | Provisioner key cannot manage this policy |
| `409` | — | Concurrent key update in progress; retry safely |
| `500` | — | OpenBao write failed; retry safely (an already-written key returns `200` `exists`) |

A revoked key name can be issued again and returns `201` `created`.

## 3. Revoke keys idempotently

Send `DELETE /admin/keys/{policy}/{name}` to stop a key immediately and destroy every stored OpenBao version:

```sh
curl -fsS -X DELETE "$XOLOTL_URL/admin/keys/workspaces/dev-01" \
  -H "Authorization: Bearer $PROVISIONER_KEY"
```

| Status | `status` field | Meaning |
|---|---|---|
| `200` | `revoked` | Key revoked and all prior OpenBao versions destroyed |
| `200` | `already_revoked` | Already revoked; prior OpenBao versions destroyed again |
| `200` | `absent` | No live record; any remaining OpenBao versions destroyed |
| `500` | — | OpenBao failed; retry until `200` confirms destruction |

## 4. Verify audit logging

Every key lifecycle action logs an `INFO` audit record with `actor` set to the provisioner's client ID (never the secret value):

```text
INFO issued client key client=workspaces/dev-01 actor="provisioner/robot"
```

Out-of-scope requests log a `WARN` entry with `actor`, `policy`, and `action`. For full endpoint details, see the [HTTP API reference](api-reference.md#admin-api).

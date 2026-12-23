---
title: Quickstart
order: 1
product: xolotl
---

In this tutorial, we start a disposable local Xolotl instance backed by OpenBao, sign in to the web UI, inspect the synthetic account pool, create a policy, issue a client key into OpenBao, and send our first model request through the proxy. Every credential in this walkthrough belongs to the disposable local fixture.

## Prerequisites

Make sure Docker, `curl`, `openssl`, and Python 3 are installed on a Linux workstation, and clone the repository:

```sh
git clone https://github.com/wyrd-company/xolotl.git
cd xolotl
```

## 1. Start the local demo environment

Now we start Xolotl together with a development OpenBao server and a throwaway OpenID Connect identity provider:

```sh
docs/web-ui-demo.sh
```

Wait until the script prints the loopback address:

```text
Open http://127.0.0.1:<port> and select Sign in as the demo operator.
Leave this shell running while you use the demo. Press Ctrl+C to stop.
```

Leave that terminal running for the rest of this tutorial.

## 2. Sign in to the web UI

Open the printed `http://127.0.0.1:<port>` URL in your browser and select **Sign in**. The throwaway identity provider signs us in as **Demo operator** and lands on **Overview**.

Notice the **Deployment** card showing the loaded accounts, policies, and client keys, and the **Health** section showing the seeded Codex subscription and local OpenAI-compatible provider.

## 3. Inspect accounts

Now select **Accounts** in the sidebar. We see the synthetic `Team subscription` Codex pool account above the `local` OpenAI-compatible provider account.

![Accounts lists a Codex subscription with its state and actions above the provider accounts](assets/accounts-list.png)

In a production deployment, we add real subscriptions or API-key providers from **Add account** (see [Accounts](accounts.md)).

## 4. Create a policy

Now we create a policy that decides which providers and models a client key can reach:

1. Select **Policies** in the sidebar, then select **New policy**.
2. Enter `build-agents` as the **Name** and `Build and test the project` as the **Description**.
3. Keep the **proxy** scope selected.
4. Under **Providers and accounts**, check **local gateway**.
5. Select **Create policy**.

![New policy with the build-agents name, proxy scope and local provider selected](assets/new-policy.png)

Xolotl stores the policy in OpenBao. For a file-based starting point you can upload with `xolotl policies put`, download [devcontainer-policy.toml](examples/devcontainer-policy.toml).

## 5. Issue a client key

Next, we issue a client key under a policy without ever printing or displaying the raw secret in the browser:

1. Select **Client keys** in the sidebar.
2. Under **Issue a key**, choose the `devcontainer` policy, enter `laptop` as the **Client name**, and enter `Laptop devcontainer` as the **Description**.
3. Choose **Custom** under **Expires** and enter `36h`.
4. Select **Issue key**.

![Issued client key shows its expiry, the OpenBao retrieval command and the read policy](assets/client-key-issued.png)

Notice that Xolotl writes the key directly to OpenBao at `secret/xolotl/keys/devcontainer/laptop` and displays both the least-privilege OpenBao policy and the `bao kv get` command the client uses to fetch it.

## 6. Verify a request and inspect usage

Now open **Usage** in the sidebar. We see the requests already sent through the proxy during setup, grouped by client, together with the recorded session and MCP tool call.

![The Usage screen: requests per client, then sessions with their size, cache hits and lock, then the tools each key called](assets/usage-sessions.png)

Press **Ctrl+C** in the terminal running `docs/web-ui-demo.sh` when you finish; the script removes its containers and temporary files automatically.

## What we built and where to go next

We started a working Xolotl deployment with OpenBao, verified the account pool in the web UI, created a policy, and issued a client key into OpenBao.

- Deploy Xolotl with your own OpenBao server in [Installation](install.md) and start from the downloadable [config.example.toml](examples/config.example.toml).
- Connect Claude Code, Codex CLI, Grok CLI, or T3 Code in [Clients](clients.md).
- Build an API or MCP integration in the [Developer quickstart](developer-quickstart.md).
- Understand account selection, failover, and prompt-cache locking in [Routing, sessions, and failover](routing-and-sessions.md).

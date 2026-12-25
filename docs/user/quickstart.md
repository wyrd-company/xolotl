---
title: Quickstart
order: 1
product: xolotl
---

In this tutorial, we start a disposable local Xolotl instance backed by OpenBao, sign in to the web UI, add a synthetic provider account, create a policy, issue a client key into OpenBao, retrieve that new key from OpenBao, send an inference request through Xolotl, and verify the recorded traffic on the Usage screen. Every credential in this walkthrough belongs to the disposable local fixture.

The recording below previews the core web UI workflow (sign-in, accounts, policy creation, key issuance, and usage):

![Web UI walkthrough showing sign-in, accounts, creating a policy, issuing a client key into OpenBao, and viewing usage](assets/demo.gif)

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

Wait until the script prints the randomly assigned loopback URL:

```text
Open http://127.0.0.1:<port> and select Sign in as the demo operator.
Leave this shell running while you use the demo. Press Ctrl+C to stop.
```

Leave that terminal running and open a second terminal for the curl commands in step 6.

## 2. Sign in to the web UI

Open the printed `http://127.0.0.1:<port>` URL in your browser and select **Sign in**. The throwaway identity provider signs us in as **Demo operator** and lands on **Overview**.

Notice the **Deployment** card showing loaded policies, client keys, and accounts, and the **Health** section showing the seeded Codex subscription and `local` provider account.

## 3. Add a synthetic provider account

Now let us add a second synthetic OpenAI-compatible provider account through the web UI:

1. Select **Accounts** in the sidebar to see the existing accounts (`Team subscription` and `local`).
2. Select **Add account**.
3. Scroll to **Providers**, select **OpenAI-compatible** as the **Kind**, enter `demo-extra` as the **Name**, copy the `Base URL` shown for the `local` provider on the **Accounts** screen (it points at the local fixture's `/v1` endpoint), check **The server needs no key**, and select **Add provider**.

![Accounts lists a Codex subscription with its state and actions above the provider accounts](assets/accounts-list.png)

![OpenAI-compatible provider account form with name, base URL, API key and extra headers](assets/add-provider-account.png)

In a production deployment, we add real subscriptions or API-key providers from this same screen (see [Accounts](accounts.md)).

## 4. Create a policy

Now we create a policy that decides which providers and models a client key can reach:

1. Select **Policies** in the sidebar, then select **New policy**.
2. Enter `build-agents` as the **Name** and `Build and test the project` as the **Description**.
3. Keep the **proxy** scope selected.
4. Under **Providers and accounts**, check **local gateway** (or **demo-extra gateway**).
5. Select **Create policy**.

![New policy with the build-agents name, proxy scope and local provider selected](assets/new-policy.png)

Xolotl stores the policy in OpenBao. For a file-based policy you can apply with `xolotl policies put`, download [devcontainer-policy.toml](examples/devcontainer-policy.toml).

## 5. Issue a client key

Next, we issue a new client key under the `devcontainer` policy without ever exposing the raw secret in the browser:

1. Select **Client keys** in the sidebar.
2. Under **Issue a key**, choose `devcontainer` as the **Policy**, enter `laptop` as the **Client name**, and enter `Laptop devcontainer` as the **Description**.
3. Choose **Custom** under **Expires** and enter `36h`.
4. Select **Issue key**.

![Issued client key shows its expiry, the OpenBao retrieval command and the read policy](assets/client-key-issued.png)

Notice that Xolotl writes the key directly to OpenBao at `secret/xolotl/keys/devcontainer/laptop` and displays both the least-privilege OpenBao policy and the `bao kv get` command the client uses to read it.

## 6. Retrieve the key, send a request, and verify usage

Now switch to your second terminal, set `XOLOTL_URL` to the exact URL printed in step 1, retrieve the newly issued `devcontainer/laptop` key from the disposable OpenBao container, and send a chat completion request through Xolotl:

```sh
export XOLOTL_URL="http://127.0.0.1:<port>"
BAO_CONTAINER=$(docker ps --filter "name=xolotl-demo-" --format "{{.Names}}" | grep -- "-bao$" | head -n1)
BAO_PORT=$(docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$BAO_CONTAINER" | sed -n 's/^BAO_DEV_LISTEN_ADDRESS=127\.0\.0\.1://p')
export XOLOTL_API_KEY=$(docker exec -e "BAO_ADDR=http://127.0.0.1:$BAO_PORT" -e BAO_TOKEN=xolotl-demo-root "$BAO_CONTAINER" bao kv get -field=api_key secret/xolotl/keys/devcontainer/laptop)

curl -fsS --noproxy '*' "$XOLOTL_URL/local/v1/chat/completions" \
  -H "Authorization: Bearer $XOLOTL_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model": "qwen3-coder", "messages": [{"role": "user", "content": "Hello from laptop"}]}'
```

Expected output: a JSON chat completion response from `qwen3-coder`.

Now open **Usage** in the web UI sidebar. Notice that `devcontainer/laptop` now appears in the client usage table alongside the seeded `devcontainer/workstation` traffic, along with the recorded sessions and MCP tool calls.

![The Usage screen: requests per client, then sessions with their size, cache hits and lock, then the tools each key called](assets/usage-sessions.png)

Press **Ctrl+C** in the first terminal when you finish; `docs/web-ui-demo.sh` removes its containers and temporary files automatically.

## What we built and where to go next

We started a working Xolotl deployment with OpenBao, added a synthetic provider account, created a policy, issued a client key into OpenBao, retrieved that key, sent a proxied inference request, and verified its usage in the web UI.

- Deploy Xolotl with your own OpenBao server in [Installation](install.md) and start from the downloadable [config.example.toml](examples/config.example.toml).
- Connect Claude Code, Codex CLI, Grok CLI, or T3 Code in [Clients](clients.md).
- Build an API or MCP integration in the [Developer quickstart](developer-quickstart.md).
- Understand account selection, failover, and prompt-cache locking in [Routing, sessions, and failover](routing-and-sessions.md).

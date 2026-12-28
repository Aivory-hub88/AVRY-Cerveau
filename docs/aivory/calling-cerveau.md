# Calling Cerveau

Other Aivory services call the gateway over HTTP. Browsers never do.

## Asking an agent

| Route | Answer |
|---|---|
| `POST /webhook` | One JSON answer when the turn is done |
| `POST /webhook/stream` | The answer as it is written, as Server-Sent Events |

```bash
curl -N "$CERVEAU_URL/webhook/stream?agent=customer_service" \
  -H "X-Webhook-Secret: $CERVEAU_WEBHOOK_SECRET" \
  -H "X-Tenant-Id: customer-123" \
  -H "X-Agent-Type: customer_service" \
  -H "Content-Type: application/json" \
  -d '{"message": "Which tickets are open?"}'
```

`?agent=` chooses an entry from the settings. Without it the default agent answers.

### Headers

| Header | Meaning |
|---|---|
| `X-Webhook-Secret` | Proves that the call comes from an Aivory service. Required for every tenant request |
| `X-Tenant-Id` | The customer, up to 64 characters |
| `X-Agent-Type` | The type of agent, up to 32 characters |
| `X-Session-Id` | The conversation, so that earlier messages are known |
| `X-Idempotency-Key` | The same key again does not start a second turn |
| `X-Document-Pass` | A pass for one document. See [Agents and tools](agents-and-tools.md) |
| `X-Provider-Key` | The customer's own OpenRouter key, for this turn |

`X-Tenant-Id` and `X-Agent-Type` belong together. With only one of them, or with other characters than letters, digits, `.`, `_` and `-`, the request is refused. It never runs without a tenant instead.

### The stream

Each event is one line `data: {…}`:

| `type` | Fields |
|---|---|
| `chunk` | `content`: the next piece of the answer |
| `tool` | `id`, `name`, `status`: `running` or `done` |
| `done` | `model`, `pending_approval`, `files`. The turn is over |
| `error` | `message`. Comes instead of `done` |

A tool from an MCP server is named `<server>__<tool>`. When the caller hangs up, the turn still runs to its end.

`POST /webhook` answers with `response`, `model` and `pending_approval`.

### When it does not answer

| Status | Meaning |
|---|---|
| 400 | A header or the message is not right |
| 401 | The secret is missing or wrong |
| 429 | Too many requests |
| 503 | Too many turns at once, or no model is set up |

Once the stream has started the status is 200, and a problem comes as an `error` event.

## Other routes for tenants

They need the same secret and both tenant headers.

| Route | For |
|---|---|
| `GET /webhook/approvals` | What waits for the customer's approval |
| `POST /webhook/approvals/{id}/resolve` | Allow or refuse it |
| `GET /webhook/memory`, `PUT` and `DELETE /webhook/memory/{key}` | See, correct and remove what an agent remembers |
| `GET /webhook/skills` | The skills an agent has |

`GET /health` says whether the engine runs. The routes under `/api` and `/admin` are for the operator and belong to ZeroClaw's own dashboard.

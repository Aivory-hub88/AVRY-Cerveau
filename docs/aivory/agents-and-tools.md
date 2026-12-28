# Agents and tools

All settings are in one TOML file, `config.toml`. Secrets and addresses belong there and never in this repository. The engine reads it at the start and on a reload (`POST /admin/reload`). A restart ends running turns.

## An agent

```toml
[agents.example]
model_provider = "openrouter.default"
risk_profile = "example"
runtime_profile = "example"
mcp_bundles = ["example-tools"]
system_prompt = "You help with ..."
```

| Part | Decides |
|---|---|
| `[agents.<name>]` | Model, instructions, and which profiles and bundles apply |
| `[risk_profiles.<name>]` | Which tools it may use and which run without asking |
| `[runtime_profiles.<name>]` | How long and how deep a turn may go |
| `[[mcp.servers]]`, `[mcp_bundles.<name>]` | Servers with tools, and groups of them |
| `[agent_type_mcp_bundles.<type>]` | More tools for one type of tenant agent |
| `[skill_bundles.<name>]`, `[agent_type_skill_bundles.<type>]` | Skills |

The instructions of the dashboard agents are in `aivory/agents/`. The [README there](../../aivory/README.md) explains how they reach the server.

## Settings that Aivory added

| Setting | What it does |
|---|---|
| `only_tools` on an agent | The complete list of its tools, by exact name. A tool that is not listed does not exist for this agent, wherever it comes from. Empty means no such limit |
| `keep_content = false` on an agent | Questions, documents and answers of its turns are kept neither in memory nor in the logs. For agents that work on a customer's documents |
| `tenant_entity_query_param` on a server | The tenant's id is added to the address of this server. Without a tenant the server is not used |
| `document_pass_query_param` on a server | The same for the pass of a document. Without a pass the server is not used |

Both values come from the headers of the request, never from what the model writes.

`keep_content = false` does not cover tools that store something themselves, such as `memory_store`, nor calls that wait for approval, nor turns with an `X-Session-Id`. Do not give such an agent those tools.

## Agents inside Aivory Suite

| Agent | For |
|---|---|
| `suite_cervo` | Cervo. Knows only the open document. The pass travels as the tenant id |
| `suite_<type>` | An agent of the dashboard, inside a document. Knows the person; the pass travels in `X-Document-Pass` |

All have `keep_content = false`. The `suite_<type>` agents also have `only_tools`. Their settings are made by a script in the Suite repository, which writes a new file and never changes the one it reads.

A turn with a document pass counts tool calls by itself, so several questions about one document do not add up to a limit.

## Memory

Each tenant has a memory of its own: customer and type of agent together. After a turn the engine notes what is worth keeping, and finds it again in later turns.

| Setting under `[memory]` | For |
|---|---|
| `consolidation_enabled` | Notes after each turn, on or off for all agents |
| `consolidation_sample_rate` | The share of turns that are noted, from 0 to 1 |
| `pinned_max_entries`, `pinned_max_chars` | Facts that are always given to the agent |

## Approvals

A tool call that needs a yes is parked. The answer then has `pending_approval`, the product shows it to the customer, and `POST /webhook/approvals/{id}/resolve` lets it go on or drops it. A caller that cannot show an approval must use an agent whose tools need none.

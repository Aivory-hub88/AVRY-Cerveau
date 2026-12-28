# Aivory Cerveau: project documentation

Cerveau is the agent engine of Aivory. It runs the agents that people use in the Aivory dashboard, in chat apps, and in Aivory Suite. One running engine serves many customers and keeps them apart.

It is a fork of [ZeroClaw](https://github.com/zeroclaw-labs/zeroclaw), an agent runtime in Rust. The [main README](../../README.md) and the [book](../book/src/) describe ZeroClaw itself. The pages here describe what Aivory adds and how Aivory uses it.

| Read this | To learn |
|---|---|
| [Calling Cerveau](calling-cerveau.md) | The requests other Aivory products send, and the answers |
| [Agents and tools](agents-and-tools.md) | Setting up an agent, its tools, memory and approvals |
| [Development and releases](development.md) | Branches, patches, tests, building, updating from ZeroClaw |
| [Patch series](../../CERVEAU_PATCHES.md) | Every change to ZeroClaw, and why |

## How it fits

```text
Aivory dashboard, chat apps ──► bridge ──┐
Aivory Suite (Ask Cervo) ────────────────┼──► Cerveau ──► model provider
                                         │       ├──► PostgreSQL: agent profiles, memory
                                         │       └──► MCP servers: Suite, connected apps, a customer's own
```

| Product | Uses Cerveau for |
|---|---|
| Aivory dashboard | Chat with an agent, team rooms, workflows |
| Aivory Suite | Questions and changes in the open document |
| Aivory Compass | Nothing. Compass is a product of its own |

## Words used here

| Word | Meaning |
|---|---|
| Agent | An entry `[agents.<name>]` in the settings: model, instructions, tools |
| Tenant | One customer together with one type of agent, such as Finn for one company |
| Turn | One message to an agent and all it does until the answer |
| Persona | The name, tone and business facts a customer gave their agent |
| Pass | A short-lived secret that opens one document for one turn |

## What Aivory adds to ZeroClaw

- **Tenants.** Persona and memory follow from the headers of the request, so a new customer needs no new settings and no restart.
- **Memory in PostgreSQL**, separate per tenant, with limits on age and size.
- **Tools per tenant**: connected apps and a customer's own MCP servers.
- **Approvals** that wait for a person and go on after the answer.
- **Documents for one turn**, for agents that work inside Aivory Suite.
- **A customer's own model key**, for one turn at a time.

## Where Aivory's parts are

| Place | Holds |
|---|---|
| `crates/zeroclaw-gateway/src/tenant.rs` | Tenant headers, personas, connected apps |
| `crates/zeroclaw-runtime/src/agent/tenant.rs` | What a turn knows about its tenant |
| `crates/zeroclaw-memory/src/postgres.rs` | Memory in PostgreSQL |
| `crates/zeroclaw-runtime/src/control_plane/pending_approvals.rs` | Tool calls that wait for a person |
| `aivory/` | Instructions of the dashboard agents and the workflow skills |
| `cerveau-skills/` | Skills per type of agent |
| `.github/workflows/cerveau-*.yml` | Tests and the release build |

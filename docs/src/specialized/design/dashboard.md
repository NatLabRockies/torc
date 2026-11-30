# Web Dashboard Design (torc-dash)

`torc-dash` serves the browser UI for Torc and acts as the gateway between that UI and everything
else: torc-server, the `torc` CLI, the Torc MCP server, and an optional LLM provider for the AI
features. This page covers the server (`src/bin/torc-dash.rs`). The browser UI is described in
[Dashboard Frontend Design](./dashboard-frontend.md), and the desktop app that hosts it in
[Torc Desktop Design](./desktop.md).

## Problem and goals

Users need a visual way to create, run, monitor, and debug workflows, often on HPC login nodes they
reach only over SSH. The design goals:

- **One binary, no runtime dependencies.** The UI is rendered by torc-dash itself; there is no
  JavaScript build step.
- **Same behavior as the CLI.** Operations that the CLI already implements (create, run, submit,
  recover, ...) must not be reimplemented with subtly different semantics.
- **Safe on shared machines.** A login node has many users; the dashboard must be reachable only by
  its owner.
- **Works against any torc-server**: a shared, authenticated one or a private one it starts itself.

## Architecture

```mermaid
flowchart LR
    Browser["Browser / Torc Desktop<br/>(Datastar)"] <-->|HTTP + SSE| Dash["torc-dash"]
    Dash <-->|REST| Server["torc-server"]
    Dash -->|subprocess| CLI["torc CLI"]
    Dash <-->|"MCP over stdio"| MCP["torc-mcp-server"]
    Dash <-->|HTTPS| LLM["LLM provider<br/>(Anthropic, gateway, OpenAI, Ollama)"]
    CLI --> Server
    MCP --> Server
```

torc-dash has four jobs:

1. **Serve the UI**: HTML rendered on the server (`src/bin/torc-dash/ui/`, `/ui/*` routes), with
   Datastar and styles embedded with `rust_embed` from `torc-dash/static/`. The views read
   torc-server's REST API from Rust; the browser never talks to torc-server.
2. **Run CLI commands**: `/api/cli/*` endpoints run `torc` as a subprocess for anything that
   involves files, multi-step logic, or long-running execution.
3. **Manage a private torc-server** in standalone mode.
4. **Host the AI chat**: an LLM tool loop over the MCP server's tools, plus spec-editing tools.

## Startup and configuration

Settings merge from, highest priority first: command-line flags, environment variables, and the
`[dash]` section of the torc config file (see
[Configuration](../../core/reference/configuration.md)).

- **Listener.** `--port` (TCP, default host `127.0.0.1`) or `--socket <path>` (UNIX domain socket,
  created with mode `0600` after removing a stale file). A socket restricts access to the owning
  user at the OS level, which is why it is the recommended mode on login nodes and the one Torc
  Desktop uses. With `--socket`, a managed server is forced onto `127.0.0.1`.
- **Standalone mode** (`--standalone`) spawns `torc-server` (on `--server-port`, or port 0 for a
  free one) and reads the `TORC_SERVER_PORT=<port>` line it prints to learn the actual port. The API
  URL then points at that server. Stopping torc-dash stops it. The managed server binds `0.0.0.0` by
  default so compute nodes can reach it; with `--socket` (or `--server-host 127.0.0.1`, as Torc
  Desktop passes) it stays on loopback.
- **Ready signal.** torc-dash logs `Dashboard available at http://host:port` (or `unix:<path>`).
  Torc Desktop parses this line to learn the port in local mode.

## HTTP surface

Routes are grouped by what backs them. The full list is the `Router::new()` block in `main`.

| Group     | Routes                                                     | Backed by                   |
| --------- | ---------------------------------------------------------- | --------------------------- |
| UI        | `/`, `/static/*`, `/ui/*`                                  | server-rendered views       |
| Lifecycle | `/api/cli/*`: create, validate, run, submit, cancel, ...   | `torc` subprocess           |
| Streaming | `GET /api/cli/run-stream`                                  | `torc run` / `watch` as SSE |
| Files     | `/api/cli/*`: read-file, write-file, export, import, plots | filesystem, `torc`          |
| Slurm     | `/api/cli/*`: slurm-parse-logs, slurm-sacct, hpc-profiles  | `torc`                      |
| Spec      | `GET /api/workflow-schema`                                 | JSON Schema from Rust types |
| Server    | `/api/server/{start,stop,status}`                          | managed torc-server         |
| AI chat   | `/api/chat`, `/api/chat/status`, `/api/chat/configure`     | LLM provider + MCP          |
| Info      | `/api/version`, `/api/user`                                | torc-dash itself            |

### Host routes and `--agent-url`

Everything under `/api/cli/`, `/api/download/`, and `/api/chat` is a **host route**: it needs the
machine that has the `torc` CLI, the job files, Slurm, and the MCP server. The UI modules never call
those handlers directly. They go through `ui::kit::host`, which sends a request to the host routes'
router in-process.

That router has one middleware, `forward_to_agent`. Without `--agent-url` it runs the handler. With
it, it sends the request to the same path on another torc-dash (the agent, normally on a login node
behind an SSH forward) and streams the reply back, so `run-stream` and chat keep working as event
streams. Requests the browser makes to these routes directly (downloads) take the same path. An
unreachable agent answers `502` with an error the UI shows.

This splits torc-dash along the line that matters for latency: rendering and torc-server reads,
which are most interactions, run next to the user, while only the operations tied to the login node
cross the SSH tunnel. Because local and forwarded calls use the same routes, single-process mode
exercises the same code paths that split mode depends on.

Details:

- **Same server.** The agent runs `torc` against its own `--api-url`. `/api/version` compares both
  URLs and both versions and reports a difference, which the UI shows as a warning.
- **User name.** The torc commands run as the agent's user, so at startup torc-dash asks the agent's
  `/api/user` and uses that name for workflow filters and the server login, unless `TORC_USERNAME`
  is set.
- **Not forwarded.** `/api/version`, `/api/user`, `/api/workflow-schema`, and the managed-server
  routes describe this process. The spec editor's live validation also runs here, so checks that
  read files next to the spec (such as `parameters_file`) see this computer's files; `torc create`
  on the agent is authoritative.
- **Same-origin checks** for chat happen in the UI route, before the request loses the browser's
  headers.

### torc-server authentication

If torc-server requires a login, torc-dash reads `TORC_PASSWORD` (and `TORC_USERNAME`, defaulting to
`USER`) at startup, exactly as the CLI does, and adds HTTP basic auth to its requests to
torc-server. The credentials are added only on requests to torc-server, never to other hosts that
share the same HTTP client (such as the LLM provider). CLI subprocesses inherit the same environment
variables, so they authenticate the same way.

### CLI delegation

`run_torc_command` runs `torc` with `TORC_API_URL` set to the dashboard's server and returns
`{success, stdout, stderr, exit_code}`. Endpoints pass `-f json` where they parse the output. Inline
specs (create, validate) are written to a temp file with the right extension first; `dry_run_spec`
does this for `torc create --dry-run` and is shared by `/api/cli/validate` and the chat's
`validate_spec` tool.

Delegating keeps one implementation of each operation, gives the dashboard local file access with
the user's permissions, and guarantees CLI and dashboard behave the same. The cost is a process per
request and parsing CLI output, which is acceptable at dashboard request rates.

### Streaming execution

`/api/cli/run-stream` runs `torc run <id>` (mode `run`) or `torc watch <id> --show-job-counts`
(modes `watch`, `watch-recover` with `--recover`) and streams Server-Sent Events:

| Event                | Data                                                        |
| -------------------- | ----------------------------------------------------------- |
| `start`              | what is running                                             |
| `stdout` / `stderr`  | one line of CLI output                                      |
| `status`             | job counts by status, polled from the API every few seconds |
| `end`                | `success` or the failure reason                             |
| `exit_code`, `error` | process exit code; errors starting or reading the process   |

Watch modes are spawned with `kill_on_drop`, so closing the stream (the UI's Stop) ends the watcher.
A `run` is deliberately not killed when the stream closes: stopping the output must not abort jobs.
The UI says so and offers **Cancel workflow** instead.

### Spec schema

`GET /api/workflow-schema` returns `workflow_spec_schema()`: a JSON Schema (draft 2020-12) generated
with `schemars` from `WorkflowSpec` and the types it contains, with doc comments as descriptions.
`torc workflows schema` prints the same document, for editors and other tools; the dashboard's own
spec editor checks specs with the spec parser itself. See
[Adding workflow spec fields](../../contributing.md#adding-workflow-spec-fields).

## AI chat

```mermaid
sequenceDiagram
    participant UI as Browser
    participant D as torc-dash
    participant L as LLM provider
    participant M as torc-mcp-server
    UI->>D: POST /api/chat {messages, workflow_id?, spec?}
    loop up to 20 rounds
        D->>L: messages + tools
        L-->>D: text and/or tool calls
        D-->>UI: SSE text, tool_use
        D->>M: call_tool (MCP tools)
        D->>D: edit_spec / replace_spec / validate_spec (spec tools)
        D-->>UI: SSE tool_result (and spec_edit)
    end
    D-->>UI: SSE done
```

- **Providers.** One provider is active per torc-dash process, held in `AppState` (`llm_*` fields)
  and shared by every conversation. It is set at startup from flags/environment or at runtime with
  `/api/chat/configure` (memory only). Anthropic-format providers (direct API, Azure AI Foundry, and
  gateways such as LiteLLM) use `<base>/v1/messages`; OpenAI, Ollama, and GitHub Models use
  `/chat/completions`. `ANTHROPIC_BASE_URL` and `ANTHROPIC_AUTH_TOKEN` have Claude Code's meaning (a
  gateway root, and a bearer token), so a Claude Code gateway setup works unchanged.
- **Tools.** torc-dash starts `torc-mcp-server` lazily as a child process speaking MCP over stdio,
  and offers its tools to the model. The model's tool calls run in torc-dash, not in the browser, so
  API keys and torc credentials never reach the page.
- **Workflow context.** The AI Chat tab sends the selected workflow ID, which goes into the system
  prompt as the default for tool calls.
- **Spec editing.** When the request comes from the spec editor it includes `spec`, the editor's
  buffer. torc-dash then puts the buffer in the system prompt, withholds the MCP `create_workflow`
  tool, and adds three local tools that act on this request's copy of the buffer:
  `edit_spec(old_str, new_str)` (the snippet must occur exactly once), `replace_spec(content)`, and
  `validate_spec()`. Each successful edit is streamed to the browser as a `spec_edit` event, which
  the editor applies. The editor is read-only while the response streams, so the browser's buffer
  and torc-dash's copy cannot diverge; the next message carries the buffer as it then is.
- **History.** The browser sends the conversation as plain text turns. Tool calls are not replayed
  in later requests; the model re-queries tools (or reads the current spec) as needed.

## Security model

- **Who can connect.** Over a socket, only the owning user (mode `0600`). Over TCP, anyone who can
  reach the port, including other users of a shared login node, so the default bind is `127.0.0.1`
  and the API requires a token (below). Remote access goes through an SSH tunnel, never an exposed
  port.
- **What a connection can do.** Everything the owning user can: run `torc`, read and write files
  (`read-file`, `write-file`, export/import), and use their torc-server credentials.
- **Dashboard token.** On TCP, `/ui/*` and `/api/*` require a secret, from `TORC_DASH_TOKEN` or
  generated per run and printed in the startup URL (`/?token=…`). `shell.js` reads it from the URL
  once, keeps it in `localStorage` (per origin, so dashboards on other ports never see it; cookies
  would be sent to every port on `localhost`), and adds it as `X-Torc-Dash-Token` to every request
  Datastar makes. Downloads are navigations, which cannot set headers, so they pass `?token=`, which
  the middleware strips before the handler runs. The shell page (`/`) and static assets are open so
  the page can load and report a missing token; they contain no user data. Torc Desktop's local mode
  passes a fresh token by environment (never on the command line, where `ps` would show it). Sockets
  skip the check; `--no-token` disables it for deployments behind an authenticating proxy.
- **Cross-site requests.** A middleware (`guard_requests`) checks every request before routing:
  - **Host allowlist.** The `Host` header must name `localhost`, `127.0.0.1`, `[::1]`, the `--host`
    bind address when it is a specific name, or an entry in `--allowed-hosts`
    (`[dash]
    allowed_hosts`; `*` disables the check). A DNS-rebinding page reaches the dashboard
    under its own hostname, which the browser treats as same-origin; this check refuses it.
  - **Fetch metadata.** On `/ui/*` and `/api/*`, requests whose `Sec-Fetch-Site` header says they
    come from another site (`cross-site` or `same-site`, such as another port on `localhost`) are
    refused. This covers requests a page can make without a CORS preflight, such as
    `<img src=".../api/cli/run-stream?mode=run">`. The shell page (`/`) is exempt because opening
    the dashboard is a navigation, which Torc Desktop makes from its own `tauri://` page. Clients
    that don't send the header (curl, scripts, Torc Desktop's readiness probe) are unaffected.
  - The JSON endpoints additionally require `Content-Type: application/json`, which forces a CORS
    preflight from other origins that torc-dash never approves, and the chat endpoints compare
    `Origin` with `Host`. These cover older browsers that don't send fetch metadata.

## Alternatives considered

- **Browser talks to torc-server directly.** Would need CORS on torc-server, expose its credentials
  to the page, and still need a local process for file access and CLI operations.
- **Reimplement operations in the dashboard.** Faster per request, but two implementations of
  workflow creation, recovery, and submission would drift.
- **Run the LLM tool loop in the browser.** Would put API keys and torc credentials in the page and
  need a browser MCP client; the server-side loop keeps both on the machine running torc-dash.
- **Merge AI edits with concurrent user typing.** Would need operational transforms or round trips
  from browser to server mid-response; turn-taking (read-only during a response) is simpler and
  matches how users work with the assistant.

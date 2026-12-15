# Changelog

## [Unreleased]

### Added
- Pass-through proxies for frontier APIs, using the client's own credentials: Anthropic (`/v1/messages`, `/v1/messages/count_tokens`), Gemini (`/v1beta/*`) and GitHub Copilot (`/copilot/*`). Requests are scrubbed for secrets (signed thinking blocks untouched), replies stream back unchanged, and the redacted prompt, reply and token usage are logged. Claude Code works with `ANTHROPIC_BASE_URL=http://127.0.0.1:8080`.
- `/api/v1/savings` reports frontier usage per provider under `frontier`; top-level counts are local models only.
- `WORKER_UPSTREAMS` can be set in `.secrets/agenttrace.env`.

### Fixed
- Secrets in tool calls were forwarded unredacted: Anthropic `tool_use` input, OpenAI `tool_calls` / `function_call` arguments, Responses `function_call`, `custom_tool_call` and `local_shell_call` items, and Gemini `functionCall` / `functionResponse` parts. A secret in an agent's shell command was resent with the history on every turn. Text documents in Anthropic requests are now scrubbed too.
- The secret scanner now recognises about 35 token formats (it had 7), including GitHub `gho_`/`ghs_`/`ghu_`/`ghr_`, OpenAI service-account and admin keys, AWS `ASIA` keys, Slack user tokens and webhooks, GitLab, Hugging Face, Stripe, npm, PyPI, Groq, xAI, JWTs, bearer tokens and Azure account keys. Credential assignments are detected by name (`DB_PASSWORD=`, `"api_key": "..."`, `?access_token=`) rather than a fixed list of seven variables, with filters for code and placeholders. Every PEM block is redacted, not only the first of each kind.
- The gateway token was forwarded to the model upstream when a client authenticated with `Authorization: Bearer <AGENTTRACE_TOKEN>`. Credential headers equal to the gateway token are now never forwarded.
- Streamed replies are now logged with their (redacted) text and token usage. Local streams request usage via `stream_options.include_usage` unless the client set `stream_options`.
- Request bodies up to 64 MB are accepted on LLM routes (was 2 MB).

## [2.0.0] - 2026-11-06 — slim core

The project was cut from roughly 34k lines to a focused core: an OpenAI-compatible scrubbing proxy, a signed hash-chained ledger, a 17-tool MCP server, and two UI pages (`/console`, `/dashboard`).

### Security fixes
- Removed unauthenticated endpoints that could read and write arbitrary files on the host.
- Added auth middleware covering every route except the static pages and `/login`; `AGENTTRACE_TOKEN` is accepted via `x-agenttrace-token`, `x-api-key`, `Authorization: Bearer`, or the `agenttrace_token` cookie set by `GET /login?token=`.
- Removed the permissive CORS layer; cross-origin browser access is now denied.
- Added a Host header check (421) while bound to loopback, defending against DNS rebinding.
- `--insecure-lan` / `AGENTTRACE_ALLOW_INSECURE_LAN` now refuses to start without `AGENTTRACE_TOKEN`.
- DLP now actually redacts the forwarded request and every message. Previously secrets were forwarded upstream and stored raw in the ledger.
- Passwords embedded in URLs (`scheme://user:pass@host`) are now redacted.

### Removed
- Command firewall (`ai_guard`), policy engine, safe zones/playgrounds, CAS rollback guard
- Idle worker, skill forge, admin governance, persistence layer, SIEM exporter
- Claude bridge (`/v1/messages`), OTA distribution, prompt hub, problem workgroups, projects, artifacts, tasks
- Studio client and mobile UIs, cluster health watchdog, Copilot and Antigravity watchers, agent identity, OS hardening, benchmarks, contributions
- Worker mode, UDP beacon, install/provision scripts, Python helper scripts and the benchmark CI workflow
- MCP tools: reduced from 36 to 17

### Changed
- `Cargo.lock` is now committed.
- Added `GET /api/v1/savings` and a "tokens served locally" figure in the console and dashboard.
- Dockerfile and docker-compose.yml rewritten; CI now runs `cargo test` and `cargo clippy`.

## [1.1.0] - 2026-10-25

Auto-skill forge, pluggable persistence and benchmarks (all since removed in 2.0.0).

## [1.0.0] - 2026-10-25

First release.

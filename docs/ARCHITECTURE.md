# Architecture & reference

This is the deep-dive companion to the [README](../README.md) — wire-format
translation rules, the full environment-variable list, the admin API, and
the request path end to end. Read this if you're extending 1router,
scripting against its admin API, or just curious how it works. If you just
want to run it, the README is enough.

## Wire formats

Two client-facing routes: `POST /v1/chat/completions` (OpenAI Chat
Completions shape), `POST /v1/responses` (OpenAI Responses shape, for Codex
CLI; translated to a chat request in `proxy/responses.rs` and back, so pools
and failover are unchanged) and `POST /v1/messages` (Anthropic Messages shape, what
Claude Code speaks). Every provider kind can serve either route: a
provider's own `wire_format` describes what its *upstream* speaks, not what
clients are limited to. If a client's request shape doesn't match the
provider's own format, 1router translates it (and translates the response
back) — a plain passthrough Anthropic-compatible endpoint (e.g. an
`api.anthropic.com`-style provider) can serve `/v1/chat/completions`
clients directly, and vice versa, with no per-provider config needed beyond
its own `wire_format`. This holds for streaming responses too. The
Codex/ChatGPT-OAuth and Command Code adapters translate the same way, just
against their own proprietary upstream shapes instead of a second wire
format.

A **pool**'s own `wire_format` is `any` by default (the admin UI no longer
asks): an `any` pool answers both `/v1/chat/completions` and `/v1/messages`,
and its members may mix provider wire formats freely - each request is
translated to the member it lands on, so round-robin across an OpenAI and
an Anthropic provider just works. A pool can still be pinned to `openai` or
`anthropic` (API / config import, and pools created before this change keep
their value); the pin only restricts which providers the UI offers as
members. It no longer gates client routes: every pool answers
`/v1/chat/completions`, `/v1/messages` and `/v1/responses`.
Direct `<provider_id>/<model>` addressing also works from either route for
every provider kind.

## Addressing: pools vs. direct `<provider_id>/<model>`

`<pool-id>` is whatever you name the pool on the Pools page — that's the value
clients put in `model` for round-robin/failover across one or more
providers under a shared name. Pools are created explicitly now: the setup
wizard and the admin UI no longer auto-create a matching pool when a
provider is added, because direct addressing (below) already makes every
provider's models callable by name with no extra step.

For a provider that offers several models, you don't need a 1-member pool
per model just to make each one callable - `model` also accepts
`<provider_id>/<model-name>` (e.g. `"model":"deepseek_api/deepseek-v4-pro"`),
which routes directly to that one provider with that exact model, no pool
involved. This is a pure fallback: it only kicks in when `model` doesn't
match a real pool id, and since pool/provider ids can never contain `/`
(rejected at creation), the two addressing modes can never collide. The
tradeoff versus a real pool: no round-robin/failover, since you named one
specific provider - that's the whole point of using it over a pool.

`GET /v1/models` lists these `<provider_id>/<model>` combinations too,
alongside pool ids, for every passthrough or Command Code provider whose own
models endpoint has been fetched. That fetch happens automatically and in
the background - right after a provider is created, and once for every
existing provider at boot (so upgrading to this feature doesn't require
manually re-adding providers) - and is cached in memory, so `/v1/models`
itself never makes a network call. The cache is lost on restart (re-warmed
at the next boot) and a provider whose fetch fails (dead upstream, no
`/models` support) is simply absent from the list rather than causing an
error.

## Dataset logging

Opt-in, off by default: a provider or a specific pool membership can be
flagged to capture the raw request/response bytes of every successful
exchange it serves, as JSONL files on disk — a corpus usable later for
fine-tuning/distillation curation. Two-layer toggle, same
nullable-falls-back idiom as `model_override`:

- `Provider.dataset_logging` (admin UI: the "Log requests/responses for
  this provider" checkbox on the Providers page) is the base setting —
  also the only one consulted for `<provider_id>/<model>` direct
  addressing, which has no pool membership to override it.
- `PoolMember.dataset_logging_override`, set per-membership on the Pools
  page, overrides the provider's setting for that specific pool only —
  lets one credential shared across several pools log some and not others.
  v1's UI only sets this when a member is added, not afterward (remove and
  re-add to change it).

Records land at `<dataset_log_dir>/{provider_id}/{YYYY-MM-DD}.jsonl`
(`dataset_log_dir` defaults to a `dataset-logs` folder next to the sqlite
file, override with `ROUTER_DATASET_LOG_DIR`), one JSON line per
successful exchange: raw client-facing request/response bytes exactly as
sent (no parsing, no cross-wire normalization — that's left to whatever
offline curation step consumes the corpus), `complete: false` when a
response ended early (client disconnect or an upstream error mid-stream,
still logged with whatever was captured so far), and no record at all for
failed/errored exchanges. Bodies are captured raw and unredacted — this is
deliberate, since enabling the toggle at all is the admin asserting they're
fine capturing what actually flows through that provider/membership;
there's no PII scrubbing pass to get subtly wrong. Full design rationale:
[`docs/superpowers/specs/2026-08-27-dataset-logging-design.md`](superpowers/specs/2026-08-27-dataset-logging-design.md).

### Dataset log pruning

Agent clients resend the whole conversation every turn, so a day's JSONL
repeats the same prompt prefix once per request (one 450-request day was
2.3 GB). `src/telemetry/dataset_prune.rs` is a separate, offline step that
shrinks finished days without touching how logging writes: raw logs stay
available (e.g. to measure cache hits) until the prune reaches them.

- Per file, requests are grouped by `(user_id, provider_id, model)`; a request
  whose `messages` (or `input`) start with the previous request's messages is
  the same conversation. Only the last request of each chain is kept, with a
  `pruned_request_ids` array listing the ones it replaced. Message-level
  prefix match only: edited or compacted history starts a new chain (kept).
  Non-chat and unparseable lines are kept verbatim.
- Only `<day>.jsonl` of days at least `min_age_days` old (UTC; default 1 =
  everything before today) and not modified in the last 10 minutes are
  touched. `.gz` and `.pruned.jsonl` files are ignored. The result is written
  to a temp file and renamed over the original (or to `<day>.pruned.jsonl`
  with `keep_original`); a pruned file is recognised by its
  `pruned_request_ids` field and skipped next time.
- Before any raw line is dropped, one row per record is saved to the
  `dataset_cache_stats` table (migration `0012`), so cache behaviour can be
  analysed after the raw JSONL is gone: request id/time/provider/model/user,
  prompt size and message count, how much of the prompt repeats an earlier
  request of the same (user, provider, model) (`prefix_messages`,
  `prefix_bytes`; counts the shared start even when the history was edited),
  the `chain_id` of the conversation, tokens from the response's own `usage`
  block (`input_tokens` incl. cached, `cached_tokens`, `output_tokens`; NULL
  when there is none) and latency. `request_id` is the primary key with
  `INSERT OR IGNORE`, and the file is only replaced after the rows are
  committed, so a failed or repeated run loses and duplicates nothing.
- On by default, every 24 hours. Settings (`enabled`, `interval_hours`,
  `min_age_days`, `keep_original`) live in `server_secrets`, are edited on the
  admin UI's Settings page (`GET/PATCH /admin/settings/dataset-prune`,
  `POST /admin/settings/dataset-prune/run` for "Prune now") and apply without
  a restart. The scheduler wakes every 10 minutes and checks the persisted
  `last_run`, so restarts neither skip nor repeat a run.

## Users (per-caller credentials)

`/v1/*` can be called by many users, each with their own key, so the
request log shows **who** made each request. Users are named bearer
credentials, not accounts: the admin creates one (UI: the **Users** page;
API: `POST /admin/users {"id": "alice", "name": "..."}`, `GET /admin/users`,
`POST /admin/users/:id/rotate`, `POST /admin/users/:id/revoke`) and hands
the key to that person. Keys only authenticate the client to 1router —
upstream provider calls still use each provider's own stored credential,
and the user's key is never forwarded.

- `id` is an admin-chosen slug (`validate_path_id`, plus `admin` /
  `anonymous` reserved) that appears as-is in logs. Keys look like
  `1r_<64 hex>`; only their SHA-256 is stored, and the raw key is returned
  once, by create/rotate. Rotate replaces the key in place (the old one
  stops working immediately); revoke is a one-way soft delete (a revoked
  user can't be rotated back to life — 409).
- Clients send the key as `Authorization: Bearer <key>` (OpenAI SDKs) or
  `x-api-key: <key>` (Anthropic SDKs). `auth::middleware::require_bearer`
  resolves it to a `users::Caller` in the request extensions: the shared
  admin secret → `admin`; an active user key → the user's id; anything
  else → 401, or anonymous (`NULL`) when open access is on (an active user
  key is still attributed in open-access mode).
- Every `request_log` row records `user_id`, dataset-log JSONL records carry
  it as `user_id`, and `GET /admin/stats/users` aggregates by it. Requests
  rejected before reaching a provider (401, unknown model) are not in
  `request_log`, same as before. `last_used_at` is refreshed at most once a
  minute.
- User keys grant `/v1/*` only — they are not accepted on `/admin/*`.
  `/admin/export` includes users with their `key_hash` (never the raw key)
  so an import restores working keys; the export already carries provider
  `api_key`s, so treat the file as a secret either way.
- Design: [`superpowers/specs/2026-08-28-user-credentials-design.md`](superpowers/specs/2026-08-28-user-credentials-design.md).

## Cloudflare Access credentials

1router can accept [Cloudflare Access](https://developers.cloudflare.com/cloudflare-one/policies/access/)
as an **additional** way to authenticate; every 1router credential (shared
secret, user keys, admin password/session) keeps working unchanged. It is off
unless `ROUTER_CF_ACCESS_TEAM_DOMAIN` **and** `ROUTER_CF_ACCESS_AUD` are set
(setting only one is a startup error).

- Access (at the Cloudflare edge) authenticates the caller and forwards a
  signed JWT in `Cf-Access-Jwt-Assertion`. `auth::cf_access` verifies it
  itself — RS256 signature against the team's JWKS
  (`https://<team>/cdn-cgi/access/certs`, cached, refreshed on an unknown
  `kid` at most every 30 s), plus `iss`, `aud`, `exp`, `nbf`. The gateway
  never trusts the header without verifying it.
- **`/v1/*`** (`require_bearer`): a matched 1router key always wins; only
  when none matched is the CF JWT tried. The caller is recorded as
  `cf:<email>` (people) or `cf:<common_name>` (service tokens) in
  `request_log.user_id` / dataset logs. There is no `users` row, so these ids
  show in `GET /admin/stats/users` but not on the Users page.
- **`/admin/*`** (`require_admin_session`): session cookie, then CF, then
  Bearer secret. CF admits only emails in `ROUTER_CF_ACCESS_ADMIN_EMAILS`;
  service tokens never reach admin. The CSRF header (`x-requested-with:
  1router-ui`) is still required on non-GET requests, because the edge turns
  the browser's `CF_Authorization` cookie into this header.
- With CF on and a loopback peer (cloudflared), rate limiting keys on
  `CF-Connecting-IP` instead of `127.0.0.1`.
- Access only protects traffic that goes through the Cloudflare hostname.
  Direct access to the listen address (LAN, localhost) is governed by the
  normal 1router rules, including open access.
- A request that carries a CF token that fails verification is treated as
  having no CF credential (so 401 unless open access is on); it never
  weakens another check.
- `GET /` serves a static landing page telling visitors to ask the admin for
  a credential (`src/landing.html`, always on, no auth).

Setup: create a self-hosted Access application for the hostname, copy its
**AUD tag**, add an *Allow* policy for people and a *Service Auth* policy for
service tokens, then set the three variables below. Callers use a browser
login (email) or `CF-Access-Client-Id` / `CF-Access-Client-Secret` headers
(service token).

## Image generation

`POST /v1/images/generations` (OpenAI Images shape) is served by **image
pools** (`pools.modality = 'image'`, migration `0009`) whose members are
Codex (ChatGPT OAuth) providers. Code lives in `src/media/`, not in the chat
proxy path (`proxy::flow`), because an image call is one long, fully
buffered request rather than a stream.

- **Off by default**: an image drains Codex subscription quota fast. Enable
  it in the admin UI Settings page or `PATCH /admin/settings/images
  {"images_enabled": true}`. While off the route returns 404.
- **Callers** need a credential (shared secret or user key) even when open
  access is on — anonymous callers get 401. Direct `<provider_id>/<model>`
  addressing is admin-only; users must name an image pool.
- **Request**: `prompt` (≤ 32 KiB), optional `size` (`auto` or `WxH`),
  `quality`, `background`, `output_format`. Only `n = 1`,
  `response_format = b64_json` and non-streaming are supported.
  Size/quality are hints to the upstream tool — the response reports what
  was actually produced. `background` is sent only as a prompt hint: the
  tool parameter is rejected upstream (400), but asking in the prompt does
  yield a transparent RGBA PNG.
- **Reference images**: `POST /v1/images/edits` takes multipart `image` /
  `image[]` files (OpenAI SDK `images.edit`) or JSON `images` (data URLs or
  bare base64, as strings or `{image_url}`), up to 16 PNG/JPEG/WebP of
  ≤ 20 MiB each (route body cap 50 MiB). They are sent as `input_image`
  content parts tagged `<image name=imageN>` ahead of the prompt, with the
  tool's `action: "edit"`. Masks, remote URLs and file ids are rejected
  with 400 before any upstream call.
- **Member model** (`model_override`, required) selects the upstream shape:
  `gpt-image-*` (e.g. `gpt-image-2`) runs the `image_generation` tool with that
  model, hosted by `ROUTER_CODEX_IMAGE_HOST_MODEL`; `<chat-model>-image`
  (e.g. `gpt-5.5-image`) lets that chat model call the tool itself. The
  admin API rejects non-Codex providers and non-image models in image pools
  (re-checked at request time, since config import bypasses it); image
  pools are not callable on the chat routes, nor chat pools here, and
  `/v1/models` lists image pools only while images are enabled.
- **Failover**: 429/usage limit → cooldown (`resets_in_seconds` honoured, ≤ 6 h),
  5xx/timeouts/network → backoff, 401 → token refresh then one retry,
  403/unsupported host model/no image → misconfigured (re-probed after
  5 min); all fail over to the next member. Moderation refusals, invalid
  requests and truncated streams are returned as-is (no failover — another
  account would give the same answer or spend quota again).
- **Limits**: `ROUTER_MEDIA_MAX_CONCURRENCY` in-flight images (extra → 429),
  each buffered up to `ROUTER_MEDIA_MAX_RESPONSE_BYTES`, with a whole-request
  deadline of `ROUTER_MEDIA_REQUEST_TIMEOUT` (→ 504). Set
  `ROUTER_DRAIN_TIMEOUT` ≥ the request timeout if in-flight images should
  survive a graceful restart, and raise any reverse proxy's read timeout
  (nginx defaults to 60 s) above it.
- `request_log` rows carry `modality = 'image'` and `units = 1`.
- Plan: [`superpowers/plans/2026-09-25-image-generation-codex-plan.md`](superpowers/plans/2026-09-25-image-generation-codex-plan.md).

## Configuration (environment variables)

| Variable | Default | Purpose |
| --- | --- | --- |
| `ROUTER_LISTEN_ADDR` | `0.0.0.0:8080` | HTTP listen address |
| `ROUTER_SQLITE_PATH` | `1router.db` | SQLite database file |
| `ROUTER_SHARED_SECRET` | (none) | Admin secret, used as `Authorization: Bearer <secret>` on `/v1/*` and `/admin/*` |
| `ROUTER_CF_ACCESS_TEAM_DOMAIN` | (none) | Cloudflare Access team domain, e.g. `myteam.cloudflareaccess.com` (or just `myteam`). Enables [CF Access auth](#cloudflare-access-credentials) together with `_AUD` |
| `ROUTER_CF_ACCESS_AUD` | (none) | The Access application's AUD tag; JWTs for other applications are rejected |
| `ROUTER_CF_ACCESS_ADMIN_EMAILS` | (none) | Comma-separated emails allowed into `/admin/*` via CF. Empty = CF never grants admin |
| `ROUTER_SEED_PATH` | (none) | Path to a JSON config file applied on first boot (providers/pools/members) |
| `ROUTER_MAX_BODY_BYTES` | `10485760` (10 MiB) | Max request body size |
| `ROUTER_CONNECT_TIMEOUT` | `10` (seconds) | Upstream connect timeout |
| `ROUTER_TTFB_TIMEOUT` | `60` (seconds) | Upstream time-to-first-byte timeout |
| `ROUTER_IDLE_TIMEOUT` | `120` (seconds) | Upstream idle timeout |
| `ROUTER_DRAIN_TIMEOUT` | `30` (seconds) | Graceful shutdown drain window |
| `ROUTER_DATASET_LOG_DIR` | `<sqlite file's directory>/dataset-logs` | Where opt-in dataset-logging JSONL files are written — see [Dataset logging](#dataset-logging) |
| `ROUTER_MEDIA_REQUEST_TIMEOUT` | `300` (seconds) | Whole-request deadline for one image call — see [Image generation](#image-generation) |
| `ROUTER_MEDIA_IDLE_TIMEOUT` | `300` (seconds) | Read idle timeout of the image HTTP client |
| `ROUTER_MEDIA_MAX_RESPONSE_BYTES` | `67108864` (64 MiB) | Max buffered upstream response per image call |
| `ROUTER_MEDIA_MAX_CONCURRENCY` | `4` | Concurrent image calls (extra requests get 429) |
| `ROUTER_CODEX_IMAGE_HOST_MODEL` | `gpt-6-luna,gpt-5.6-luna` | Comma-separated preference list of Responses models that host the image tool for `gpt-image-*` members; the next is tried when upstream rejects one with "model is not supported when using Codex" |

## Request path end to end

```
client → /v1/chat/completions or /v1/messages
           │
           ▼
       auth: shared secret / user key → Caller (user_id logged per request)
           │
           ▼
       pool lookup (by `model`),         SQLite: providers, pools,
       else <provider_id>/<model>         pool_members, provider_oauth_state
           │
           ▼
   priority-ordered providers  ──fail over on retryable errors──▶ next provider
           │
           ▼
     ProviderAdapter (per provider `kind`)
       ├─ passthrough:  forwards to `base_url` in the provider's own wire
       │                format, translating from the client's if it
       │                differs; `Authorization`/`x-api-key` set from the
       │                stored `api_key`.
       ├─ oauth_codex:  rewrites Chat-Completions `messages` into the
       │                Responses API's `input`, and targets Codex using
       │                a refreshable OAuth access token.
       └─ oauth_command_code: wraps requests for Command Code's proprietary
                              envelope and converts NDJSON into OpenAI or
                              Anthropic streaming responses using its stored key.
           │
           ▼
   upstream provider → response streamed/aggregated back to the client
```

Everything is one SQLite file, one binary, no external services. Admin
state (providers/pools/members, OAuth tokens) lives in that same DB; the
shared admin secret is the only thing that can live outside it (env var or
the `.router_secret` sidecar).

Codex OAuth tokens get into that DB one of two ways, both from the provider's
admin panel. **Browser login** (`/admin/providers/:id/oauth/start` +
`/oauth/complete`) is PKCE with the Codex CLI's fixed
`http://localhost:1455/auth/callback` redirect: the admin pastes the address
the browser lands on and the UI extracts `code`/`state`. **Headless login**
(`/oauth/device/start` + `/oauth/device/status`) is the Codex CLI's device-code
flow: 1router asks `auth.openai.com/api/accounts/deviceauth/usercode` for a
user code, a background task polls `deviceauth/token` (403/404 = still
pending) for up to 15 minutes, then exchanges the returned
`authorization_code` + server-issued `code_verifier` at `/oauth/token` with
redirect `https://auth.openai.com/deviceauth/callback`, stores the tokens and
reloads the snapshot. Login state is in-memory (a restart abandons a pending
login); a newer start supersedes an older one for the same provider. Tests
point both endpoints at a mock via `CODEX_DEVICE_AUTH_URL` / `CODEX_TOKEN_URL`.

For the full design rationale — DB schema, the `ProviderAdapter` trait,
failover/backoff rules, the Codex OAuth token-refresh/locking scheme, and
what's explicitly out of scope for v1 — see:

- [`superpowers/specs/2026-07-25-1router-design.md`](superpowers/specs/2026-07-25-1router-design.md) — core system design
- [`superpowers/specs/2026-07-26-onboarding-wizard-design.md`](superpowers/specs/2026-07-26-onboarding-wizard-design.md) — the `setup` wizard's design
- [`superpowers/specs/2026-08-04-commandcode-provider-design.md`](superpowers/specs/2026-08-04-commandcode-provider-design.md) — Command Code adapter design
- [`superpowers/specs/2026-08-04-universal-passthrough-translation-design.md`](superpowers/specs/2026-08-04-universal-passthrough-translation-design.md) — universal passthrough wire-format translation design
- [`superpowers/specs/2026-08-05-opencode-preset-provider-design.md`](superpowers/specs/2026-08-05-opencode-preset-provider-design.md) — OpenCode preset provider design
- [`superpowers/plans/`](superpowers/plans/) — task-by-task implementation plans, useful for "why is this code shaped this way" archaeology

## Admin API

Everything the web UI does is also available as a plain HTTP API
(`POST /admin/providers`, `POST /admin/pools`, `PUT /admin/pools/:id/members`,
`POST /admin/providers/:id/validate-model`,
`GET /admin/providers/:id/list-models`, etc.), behind the same
`Authorization: Bearer <admin-secret>` header — useful for scripting or CI.
The setup wizard only adds; use the UI or this API for edits/deletes.

If you script the session-cookie flow instead (calling `POST
/admin/auth/login` yourself rather than passing `Authorization: Bearer
<admin-secret>` on every request), every non-GET `/admin/*` request —
including the login call itself — must also carry `X-Requested-With:
1router-ui`, or it's rejected with `403 {"error": {"message": "missing
X-Requested-With header"}}`. This is the admin UI's CSRF guard; it only
applies to cookie-authenticated requests, so it's a non-issue for the
Bearer-header scripting path above. See the README's
[Admin dashboard](../README.md#admin-dashboard) section for a worked
example.

## Building and testing

```
cargo build --offline
cargo test --offline
```

The `ui` feature (default-on) builds the embedded admin dashboard via `npm`
as part of `cargo build`, so it needs Node.js on the build machine (not at
runtime — the built assets are embedded in the binary). Build with
`--no-default-features` to skip the dashboard entirely and drop that
dependency.

See `CLAUDE.md` for full build/test conventions.

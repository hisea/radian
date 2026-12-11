---
description: Store keys, choose a provider and model, and control request options.
---

# Providers and login

Run `radian login` to store a key.
Pick a built in provider from the numbered list.
Pass `custom` to name a new endpoint.
The key is never echoed.
Radian verifies the key with a read only request to `<base>/models` first.
Keys live in `~/.radian/credentials/auth.json`.
Run `radian logout <provider>` to remove one key.
Removal asks first.
With several keys it asks which one, or `all`; `radian logout <provider> <name>` removes that one without asking.
Every other entry stays untouched.

An entry may hold several keys.
Keep the first as `key` and list the rest in `keys`:

```json
"opencode-go": {"type": "api_key", "key": "sk-first",
                "keys": [{"name": "team", "key": "sk-second"}]}
```

Each `keys` item has `key` and an optional `name`.
`key` and every `keys[].key` resolve `$NAME` or `${NAME}` the same way.
A value starting with `!` is refused and never run; the other keys stay usable.
The first key is named `first` when it has no name; an unnamed `keys` item shows as its masked form `sk-…cond`.
pi reads `key` alone, so the file stays pi-readable.
A `keys` list on an `oauth` entry is ignored, with one notice.
A request uses the first key that is not resting.
The session keeps that key until it rests: no rotation, so the provider's prompt cache stays on one key for this session.
An HTTP 429 rests the key the request used: for the `Retry-After` duration when the provider sent one (at most one hour), else five minutes.
No other error rests a key: a 5xx is the vendor's, and a 400, 401 or 403 is the request's or a dead key.
When every key rests, the request uses the key whose rest ends soonest.
One notice names a switch: `opencode-go: key "first" rests until 14:32; using "team"`.
The notice goes to stderr, under `radian exec --output jsonl` too, so the machine-readable stdout stream stays JSON lines.
With `[model] retries = 0` no failover happens inside a turn; the next turn uses the next key.
The pool is process state only: a resumed session starts at the first key again.
Every key is redacted from the journal, the export and the panic log.
The usage row's title names the key in use (`Usage · team`) when the entry has several keys.

Choose the provider with `--provider`: a built-in id (`opencode-go`, `chatgpt`, `anthropic`, `openai`, `openai-compatible`) or a `[providers.<name>]` name.
`--provider` and `model.provider` take a provider **name**, never a wire protocol.
The name decides the wire protocol:

| Name | Wire protocol |
|---|---|
| `openai-compatible` | OpenAI chat completions at `--base-url`. The only provider that takes `--base-url` and `--header`. |
| `openai` | The Responses API for its listed models, chat completions for any other model. |
| `anthropic` | The Anthropic Messages API. |
| `chatgpt` | The Responses API, with the ChatGPT subscription login. |
| `opencode-go` | Per model: chat completions, the Messages API or the Responses API. |
| a `[providers.<name>]` table or `auth.json` entry | Its `kind`, resolved per model (below). |

A built-in provider takes each model's protocol from the models.dev catalog, and a model the catalog does not carry uses the built-in list.
A protocol name that is not also a provider (`openai-responses`, and the aliases `openai-completions` and `anthropic-messages`) is refused with a line naming the way to use it: declare `[providers.<name>]` with that `kind` and a `base_url`.
Any other unknown provider is refused.
Omit it to use `openai-compatible`.
Choose the endpoint with `--base-url`.
Omit `--base-url` to use the provider public endpoint.
A custom `--base-url` or `--header` is refused for every non-generic provider.
Choose the model with `--model <name>`.
Use a bare model name.
Never use `<provider>/<model>` on the command line.
Use `/model <provider>/<model>` inside the full screen interface.
`/model` lists a provider's models from `GET <its base URL>/models` with its key.
A named provider uses its own `base_url`.
The answer is cached under `~/.radian/cache/providers/<name>.json` for 1 hour.
Radian refreshes the list in the background after a session starts, and when `/model` opens with a missing or stale list.
A failed fetch stays silent and retries after 5 minutes.
The model-list fetch never sends the key to a plain `http` address that is not this machine; such a list is not fetched.
Set `model.provider`, `model.base_url`, and `model.model` in the config file for defaults.

Pass `--max-tokens <n>` for Anthropic requests.
The default is 16384.
This flag is refused for `openai-compatible` requests.

An OpenAI-compatible chat request sets its own output cap `max_tokens`, where `C` is the context window (from the models catalog, `--context-window` or `model.context_window`) and `O` is the models catalog's output limit:
`min(O, max(⌊0.15·C⌋, min(16384, ⌊C/4⌋)))` when both are known, `min(16384, ⌊C/4⌋)` when only `C` is known, and no `max_tokens` when `C` is unknown.
An explicit `max_tokens` in an extra request body wins, and the output reservation counts it; on an OpenAI-compatible chat route `max_completion_tokens` counts the same way, and an integral float such as `32000.0` counts as its integer. A value above 4294967295 cannot be reserved for, so it stops startup; see `environment`. A `null` output key is not sent, so the reservation counts the computed cap when there is one. A per-request setting also wins for that request.
Set `RADIAN_EXTRA_BODY` to merge top-level fields into every request body; see `environment` for the per-route reserved keys, the startup line, and the refused `/model` switch.
A route to `api.openai.com` sends none, because its newer chat models reject `max_tokens`.
The context budget reserves the larger of `min(16384, ⌊C/4⌋)` and the `max_tokens` the request sends, and subtracts that from `C`.

`opencode-go` asks the server to include usage in the stream by default.
This is a property of that provider descriptor, not of its host name.
Pass `--include-usage false` to turn it off.
A route to `api.openai.com` also asks by default; every other route does not.
Pass `--include-usage` to turn it on.

Pass `--thinking <level>` to set the thinking level.
Use one of `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`.
Omit it to use `medium`.
Radian clamps the level to what the route supports.
The older `adaptive` and `enabled:<budget>` spellings still work with a warning.
On `openai-compatible` routes the level becomes the `reasoning_effort` request value.
Use `/thinking <level>` inside the full screen interface to set the level.

Pass `--header NAME=VALUE` to add one request header.
Repeat the flag to add more headers.
Radian refuses `Authorization` here.
The key comes only from the credential store.
A value may hold `{session_id}`.
Radian expands it to the current session id.

Radian looks up the context window from the models catalog.
The catalog URL is read only.
The cache lasts 24 hours.
The fetch times out after 3 seconds.
Pass `--context-window <TOKENS>` to set an explicit value.
An explicit value always wins.
Pass `--offline-catalog` to use only the local cache.
Pass `--catalog-provider <id>` to look the model up under another catalog name.
Omit it to derive the name from the base URL host.

Define named endpoints under `[providers.<name>]`.
A full declaration sets `kind` and `base_url`; set `model.provider` to the name to use it.
`kind` is `openai-compatible`, `anthropic` or `openai-responses`; pi's `openai-completions` and `anthropic-messages` are accepted as aliases.

A gateway can serve several wire APIs behind one name.
Radian resolves the protocol and the endpoint **per model**: ordered `models` rules first, then the model list `GET <base_url>/models` advertises for that model, then `kind`.
`prefer` orders the protocols a model list entry offers (default `["anthropic", "openai-responses", "openai-compatible"]`, native API first and chat last), and `base_urls` overrides one protocol's endpoint.
The startup and `/model` lines name the protocol, the endpoint when it differs, and the source:

```toml
[model]
provider = "magpie"
model = "codex/gpt-5.6-sol"

[providers.magpie]
kind = "openai-compatible"       # the fallback when no rule and no list entry decides
base_url = "http://127.0.0.1:3425/v1"
base_urls.openai-responses = "http://127.0.0.1:3425/v1"

[[providers.magpie.models]]
match = "claude/*"              # whole model id; `*` matches any run of characters
kind = "anthropic"
```

`magpie/codex/gpt-5.6-sol (openai-responses, model list)` sends the Responses request to `<base>/responses` with the provider key as a Bearer token and none of the ChatGPT headers.
A model the list puts under chat and the native API picks the native API, because a gateway may refuse chat for it; a table with neither `kind` nor `base_url` adds only `models`, `prefer`, `base_urls` or `reasoning_replay` to the provider of that name already in `auth.json`.
Every such table is checked at startup, not only the selected provider: one with no `auth.json` entry of that name is refused then, even when the run uses another provider.

Radian recognises the protocol in three steps. First the model list and `kind` decide it, as above. Second, if that route is refused with HTTP 400, 404, 405, 415 or 422 before streaming, Radian tries the other protocols in `prefer` order (at most two extra attempts), skipping the failed one; a candidate is skipped only on those same refusal statuses, and any other candidate error ends the probe there. A protocol the list names an endpoint for is tried on that endpoint, the rest on `base_urls[<kind>]` or `base_url`. The working protocol is used for the rest of the turn, one notice line says so, and the exact rule is appended to the configuration file (`not saved: <reason>` when the file is read-only or cannot be written). Third, if every protocol is refused, the turn ends with the first error and one line `tried <protocol> (HTTP <status>), …` plus the rule to set; if a candidate fails any other way, the turn ends with that candidate's error and the same line, and no rule is written. A 401, 403, 429, 5xx, a transport error or a stream that already started never probes, from the first request or from a candidate. A rule never probes either: when a rule's protocol is refused, the error names the rule and the file so you can fix or delete it. See `configuration` for the saved rule and `troubleshooting` for the failure line.

See `configuration` for every field.

Read `cli` for every flag and exit code.
Read `configuration` for every file key.
Read `environment` for the key variables and lookup order.

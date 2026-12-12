---
title: Models and providers
description: Model selectors, the built-in provider catalog, API keys, prices, retries and fallback.
---

# Models and providers

Every agent needs a model, and every vendor speaks to its models a little differently: its own URL, its own auth header, its own prices, sometimes its own wire protocol. Troupekit hides that behind one short string. You name a model with a selector, `vendor/model`, such as `openai/gpt-6-luna`. At `build`, the selector is looked up in the provider catalog, which supplies the wire protocol, the base URL, the auth header and the price.

## The built-in catalog

| Vendor id | Protocol | Auth |
|---|---|---|
| `anthropic` | `anthropic` | `x-api-key` |
| `openai` | `openai` | `bearer` |
| `google` | `gemini` | `x-goog-api-key` |
| `openrouter` | `openai_compatible` | `bearer` |
| `groq` | `openai_compatible` | `bearer` |
| `deepseek` | `openai_compatible` | `bearer` |
| `mistral` | `openai_compatible` | `bearer` |
| `ollama` | `openai_compatible` | `none` |
| `lmstudio` | `openai_compatible` | `none` |

Each vendor lists its models with a context window and a price, in millionths of a dollar per million tokens. Troupekit uses the price to meter spend, which is what your spend limits are checked against.

`ollama` and `lmstudio` are servers you run on your own machine. They are marked `open_models`, so they accept model ids the catalog does not list, at a price of zero. You can use any model you have pulled into them.

A model row looks like this:

```toml
[[vendor.model]]
id = "gpt-6-luna"
tools_reasoning_effort = "none"
context_window = 1050000
input_usd_micros_per_mtok = 100000
output_usd_micros_per_mtok = 500000
price_verified = true
cache_read_usd_micros_per_mtok = 10000
cache_write_usd_micros_per_mtok = 125000
long_context = { above_input_tokens = 272000, input_usd_micros_per_mtok = 200000, output_usd_micros_per_mtok = 750000 , cache_read_usd_micros_per_mtok = 20000, cache_write_usd_micros_per_mtok = 250000 }
```

`tools_reasoning_effort` is the `reasoning_effort` a request that carries tools sends to this model; GPT-6 Luna accepts tools on Chat Completions only with `none`. Rows without it send no `reasoning_effort`.

The `cache_read_usd_micros_per_mtok` and `cache_write_usd_micros_per_mtok` fields price the input tokens a call reads from and writes to the vendor's prompt cache. Inside `long_context` these two fields replace the model's cache prices above its threshold.

The write price is for a standard, short-lived cache write. A long-lived write, such as Anthropic's 1-hour cache or OpenAI's 12-hour Responses cache, is billed at a multiple of the input price instead. `cache_write_long_input_permille` sets that multiple in thousandths: 2000, twice the input price, when it is unset, and 2500 on the built-in OpenAI Responses models. A value below 1000 is refused, since it would bill a write below plain input. Set it on the model row next to `cache_write_usd_micros_per_mtok`, which it needs; `long_context` does not take it.

The multiple applies to the input price in force for the call, so above a `long_context` threshold it uses that threshold's input price, and a long write never bills below the short write price. A write counts as short-lived only when the vendor labels it as one: 5-minute for Anthropic, 30-minute for OpenAI. Every other write, including one the vendor does not label, bills at the long multiple, so size spend limits for that case.

The catalog also has `[[embedding]]` rows for the embedding models used by [Knowledge](knowledge.md): `openai/text-embedding-3-small`, `openai/text-embedding-3-large` and `google/gemini-embedding-001`.

## API keys

At `build`, the key is read from `<VENDOR>_API_KEY`, with the vendor id upper-cased and `-` read as `_`. For OpenAI that is `OPENAI_API_KEY`, for Anthropic `ANTHROPIC_API_KEY`. Vendors with `auth = "none"`, such as the local servers, need no key.

If your key lives somewhere else, `.api_key(secret)` sets it directly and wins over any environment variable, and `.api_key_env(name)` reads a different variable. Either way, the key never appears in `Debug` output or in an error message.

## Your own catalog

To reach a server the built-in catalog does not know, such as a company gateway that speaks the OpenAI protocol, write your own catalog. `Catalog::load(text)` parses catalog TOML in the same shape as `crates/troupekit-providers/catalog/providers.toml`, and `.catalog(catalog)` replaces the built-in one. Selectors and prices then resolve against yours. [Configuration](../reference/configuration.md#provider-catalog) lists the keys.

## Transports and test models

`.transport(t)` sets the HTTP transport for catalog models. The default is a reqwest transport, behind the `reqwest` feature; an app that already has an HTTP stack can pass its own.

`.model_client(m)` skips the catalog and serves the selector from any `Arc<dyn Model>`. It needs no key, and a scripted or local model needs no network; a model of your own can still make network calls. That is how the tests in these docs run with a scripted model, and how the local model examples plug in llama.cpp. `.price(p)` overrides the price that replies are charged at.

## Retries and fallback

Hosted models fail now and then: a rate limit, a timeout, an overloaded server. `troupekit-providers` ships three middleware models that wrap another model to deal with that.

`RetryModel` retries transient failures and honours the retry delay a server asks for. By default it makes 3 tries, starting from a 500 ms wait, and never waits more than 30 s. A stream is retried only while no delta has reached the caller. `FallbackModel` tries an ordered list of models and returns the first success. `MeteredModel` fills in the cost of every reply from the catalog prices; `Catalog::connect` wraps each model in one, which is how every agent gets metered.

On an agent, `.retries(n)` sets how many transient failures are retried per run, 3 by default.

To switch between a local and a cloud model by policy, see [Local models and routing](local.md).

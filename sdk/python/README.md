# Lemex Python SDK

Build Python applications that start Lemex threads, run turns, stream progress,
and control workspace access.

## Install

This source SDK uses the separately installed Lemex CLI. Install the CLI with
`npm install -g @lemmy00/lemex` and this SDK from `sdk/python`.
The `openai_codex` module and `Lemex` class names remain compatibility imports;
`Lemex` and `AsyncLemex` aliases are available. No CLI is downloaded by the SDK.

## Quickstart

The SDK reuses your existing Lemex authentication when one is already
available:

```python
from openai_codex import Codex

with Codex() as codex:
    thread = codex.thread_start()
    result = thread.run("Explain this repository in three bullets.")
    print(result.final_response)
```

`thread.run(...)` returns a `TurnResult` containing the final response,
collected items, and token usage.

## Structured output

Pass a Pydantic model class to `thread.run()` to request a JSON response and
validate it locally. The original reply stays available as `final_response`.

```python
from pydantic import BaseModel

from openai_codex import Codex, Sandbox


class Review(BaseModel):
    summary: str
    issues: list[str]


with Codex() as codex:
    thread = codex.thread_start(sandbox=Sandbox.read_only)
    result = thread.run("Review the current diff.", output_type=Review)
    print(result.parsed.issues)
```

See [structured output](https://github.com/Lemmy00/lemex/blob/main/sdk/python/docs/api-reference.md#structured-output)
for supported models and error handling.

## Authentication

Existing Lemex authentication is reused automatically. To start ChatGPT
browser login explicitly:

```python
from openai_codex import Codex

with Codex() as codex:
    login = codex.login_chatgpt()
    print(login.auth_url)
    print(login.wait().success)
```

For device-code login:

```python
with Codex() as codex:
    login = codex.login_chatgpt_device_code()
    print(login.verification_url, login.user_code)
    login.wait()
```

For API-key login:

```python
with Codex() as codex:
    codex.login_api_key("sk-...")
```

## Built-In Help

Use Python's standard `help(openai_codex)`, `help(Lemex)`, or
`python -m pydoc openai_codex` documentation tools.

## Documentation

- [Getting started](https://github.com/Lemmy00/lemex/blob/main/sdk/python/docs/getting-started.md)
- [API reference](https://github.com/Lemmy00/lemex/blob/main/sdk/python/docs/api-reference.md)
- [Untrusted external messages](https://github.com/Lemmy00/lemex/blob/main/sdk/python/docs/api-reference.md#externalmessage)
- [FAQ](https://github.com/Lemmy00/lemex/blob/main/sdk/python/docs/faq.md)
- [Examples](https://github.com/Lemmy00/lemex/blob/main/sdk/python/examples/README.md)

The package is licensed under the
[repository Apache License 2.0](https://github.com/Lemmy00/lemex/blob/main/LICENSE).

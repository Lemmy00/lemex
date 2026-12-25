# Lemex upstream refresh, December 25, 2026

This refresh integrates 1,405 upstream commits after
`afe555b9d3e95b4f58b247212565070f1555bc5d`, through
`f8cc658d4616a071489aa0d2d67a04b57cb20412`. The integration starts from Lemex
`7af68f070047d1ce7f366ab1c435eff5afaada50` and retains upstream ancestry in a
merge commit. The previous completed upstream release was 0.1.7 on November 27;
the public registry was checked before selecting the unused patch version 0.1.8.

## Coding changes and Lemex adaptations

- Retain upstream fixes for persisted history indexes, imported-session resume,
  remote environments, model catalog refresh, MCP/plugin filesystem isolation,
  code-mode tools and realtime transport. The TypeScript SDK now uses the local
  app server for turns, host functions and goal continuations.
- Preserve global `lemex history` and `/history` for saved top-level chats across
  projects and providers, including exec sessions. Keep `resume` project scoped,
  retain account ownership checks and exclude background agents.
- Keep RCP saved-key setup and provider-specific authentication isolated from
  custom providers. Preserve the five bundled RCP profiles, exact Kimi model
  fallback and supported reasoning choices; use the December 22 DeepSeek 1214
  default. Model search now refreshes correctly when its previous result was empty.
- Preserve reasoning starts, deltas and completions with stable IDs, including
  when text and tools reuse a native ID. The SDK reads effective server settings
  before exposing reasoning, keeps raw traces opt-in and honors hidden reasoning.
  Remote exec preserves an existing output file when completed-turn history cannot
  be recovered and warns against resubmitting a possibly admitted request.
- Keep configured-provider voice credentials and current realtime transport.
  Preserve native voice packaging, code-mode host, Exa/generic MCP, local plugins
  and skills, terminal images, local diagnostics and coding token counters.
- Remove desktop room messaging and seasonal product recaps along with unused
  cloud, account-reporting, owner-notice and promotion integrations. Removed
  product commands remain absent from public help. Shared protocol types and
  necessary compatibility readers remain; new thread links use `lemex://`.
- Restore the complete terminal foreground loop and asynchronous dispatcher
  after checking cleanup edits against their original branches. Product removal
  must not discard a surrounding event loop, match or generic editing operation.
- Keep Lemex command, configuration, state, help, onboarding and package branding.
  The Python SDK selects an existing Lemex executable and no longer installs an
  upstream CLI automatically. The source package builder uses the Lemex binary
  and retains the legacy package layout identifier for compatibility.

The primary checkout's existing edits were preserved. Builds, credentials and
history fixtures use isolated temporary paths; real user chats were not modified.

## Local validation

- Debug CLI and code-mode host build; release-configuration compile check.
- 182 model-provider tests and 402 network-proxy tests, including saved RCP key,
  explicit provider/catalog boundaries and credential isolation.
- 85 exec tests, including reasoning visibility/deltas, overlapping IDs,
  incomplete streams and completed-turn output recovery.
- Focused terminal tests for history scope, token/status choices, model picker,
  configured API voice, images, links, local diagnostics, rejected external
  feedback and removed commands. A PTY test reaches the composer and exercises
  startup without discovering a pre-existing daemon.
- History smoke test seeded with installed 0.1.7: replay after restart, continued
  conversation with prior context, second restart, cross-project/provider exec
  history and persisted totals of 22 input, 6 cached-input, 14 output,
  4 reasoning and 36 total tokens.
- SDK typecheck/build and 95 targeted tests across nine suites, including real
  local CLI turns, saved API credentials, host functions and streaming. The MCP
  official conformance and production reviewer regression gates also pass.
- 21 source package builder tests, 16 npm release tests, two relocated voice
  smoke fixtures, 18 native voice assembly tests and 107 GitHub helper tests
  with one expected skip for the system Bash version.
- Rust formatting, tracked-source spelling, active workflow validation and
  workspace/architecture/toolchain checks. The Node dependency audit reports
  zero vulnerabilities. Rust dependency auditing passes with the documented
  stable-toolchain mitigation and existing owner-approved exception.

CI now builds the executable, tests chat restart and interactive startup, and
checks the SDK's local transport adapters. These checks are required on main
before publication.

The first native installation checks caught a stale voice smoke handshake:
upstream now requires exclusive voice ownership before transport startup. The
application already claims that lock; the smoke check now does too, using the
protocol's native path encoding and a private temporary lock. The corrected
check passed against the relocated compiled Apple Silicon payload. Recovery
validates all eight successful CLI/voice build artifacts and unchanged native
inputs before rerunning all four package checks, preserving the original native
bytes and build commit. No local Cargo invocation is needed after cache cleanup.
GitHub subsequently cancelled a queued macOS 15 ARM installer check because a
hosted runner could not be acquired. Installer and Apple Silicon package
validation now use the supported standard macOS 26 ARM image; native build
images, deployment targets and retained binaries remain unchanged.

## Release requirements and limitations

Publication is a separate required gate, not established by the local checks
above. Follow [npm-release.md](npm-release.md) and require all four native
platforms, relocated installed voice startup, package integrity and public
registry installation before declaring 0.1.8 published. The release workflow
summary and retained receipt record the source commit, run URL, package version
and actual publication verification.

Voice tests initialize packaged libraries and exercise transport without opening
physical audio devices; a live microphone/backend conversation is not claimed.
RCP tests use fixtures rather than paid production inference. Local checks do
not substitute for the four platform builds.

The existing `crypto-bigint` advisory exception remains visible and requires
review by January 8, 2027. Dalek's advisory mitigation is the enforced stable
Rust 1.99.1 toolchain, not a change to cryptographic code. See the dependency
audit notes in [npm-release.md](npm-release.md).

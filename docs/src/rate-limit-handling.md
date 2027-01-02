# Rate-Limit Handling

When the Recipe Runner executes an agent step, it spawns the `amplihack` launcher
to run an AI agent (`copilot`, `claude`, or `codex`). Hosted agents enforce
**transient rate limits**: under load, the underlying provider can reject a request
with a short cooldown window — for example, a Copilot enterprise limit exits with
status `1` and the message:

> You've hit your rate limit. Please wait for your limit to reset in under a minute
> or switch to auto model to continue.

This is **not** a logic failure. It is temporary back-pressure that clears on its own.
Rather than aborting the whole workflow run — and discarding every step that already
succeeded — the runner **detects** rate-limit signals, **waits**, and **retries** the
same step with bounded exponential backoff before giving up with a clear error.

> **Scope.** Rate-limit handling applies only to **agent steps**
> (`amplihack <agent>` subprocesses). Bash steps (`execute_bash_step`) are
> unaffected. Claude/Copilot retain their existing output-capture/truncation behavior.
> Codex requires a validated final-message file and preserves successful output
> verbatim within `MAX_STEP_OUTPUT_BYTES`; oversize output fails.

## How it works

1. **Run the step.** The agent subprocess is spawned, monitored against the
   per-attempt timeout. Claude/Copilot retain their existing stdout/stderr
   capture. Codex captures bounded diagnostics separately and validates its
   private final-message file; progress output never becomes the result.
2. **Inspect failures.** On a **non-zero exit**, the runner looks for a
   rate-limit signal, in any letter case. Where it looks depends on the program;
   see [What counts as a rate limit](#what-counts-as-a-rate-limit).
3. **Decide.**
   - **No rate-limit signal** → **fail fast** with the existing
     `amplihack <cli> failed (exit N)` error. Authentication errors, bad arguments,
     and genuine agent failures are **never** retried or swallowed.
   - **Rate-limit signal** and retries remain → log a loud banner, **sleep** the
     backoff delay, then **retry the same step**.
4. **Bound the work.** After the configured number of retries is exhausted, the
   runner stops and **fails explicitly** — it never loops forever. A step with
   [`stand_ins`](yaml-format.md#stand-ins-for-a-step-stand_ins) makes these
   retries only for its last entry. Any entry before it is launched once, with its
   own model, and its first rate limit gives the step to the next entry. The
   [launcher's report](yaml-format.md#the-launchers-report) of a launch that it
   turned away also does, and it never changes the retries of the last entry.

Rate-limit handling bounds executions to `1 + max_retries` per adapter call;
recipe JSON repair can invoke the adapter again. The timeout applies separately
to each attempt, not to the entire retry loop. Backoff and repeated attempts
increase total step duration. Retries can repeat tool calls and other side
effects; use idempotent operations where possible.

## What counts as a rate limit

### Codex

Only the error that closes the run counts. `codex exec` writes its transcript to
stderr, with the output of the commands it ran, and prints the error that ends a
failed turn last, on a line that begins `ERROR: `. Only a token count
(`tokens used` and a number) may follow it. The runner reads the text after the
last such line start and ignores everything before it.

The step is started again when that error contains one of these texts:

- `hit your rate limit`
- `reset in`
- `rate limit`
- `429`
- `too many requests`

These failures are not rate limits:

- A run with no `ERROR: ` line, or one that a signal ended.
- A spent allowance: a closing error that contains `usage limit`,
  `usage_limit_exceeded` or `out of credits`, even if it also contains a text from
  the list above. The step starts once and fails. When the error opens with the
  [usage limit sentence of Codex](yaml-format.md#stand-ins-for-a-step-stand_ins),
  the failure says that the usage limit is reached, and a stand-in can take the
  step.
- A rejected working directory (`Not inside a trusted directory ...`).

### Claude, Copilot and other programs

The runner searches stdout and the end of stderr. These phrases count anywhere:

- `hit your rate limit`
- `rate limit`
- `too many requests`

Two short texts also occur in paths, ids and ordinary output, so they count only
with context on the same line:

- `429` counts as a number of its own, straight after a word that ends in `error`,
  `status`, `code`, `http` or `rejected`, after `request failed`, or after an HTTP
  version. Punctuation may stand between them. It also counts at the start of a
  line that goes on with `status code`, as in `429 status code (no body)`, or
  with a JSON body holding `rate_limit_error`, as in
  `429 {"type":"error","error":{"type":"rate_limit_error"}}`. `API Error: 429`,
  `status code 429`, `"code": 429` and `HTTP/1.1 429` count; `src/foo.rs:429:5`,
  `line 429` and an id that contains `429` do not.
- `reset in` counts as whole words after `limit` or `quota`, as in
  `wait for your limit to reset in under a minute`.

## Backoff policy

The wait before retry number `n` is:

```
delay = min(base_delay * 2^(n-1), max_delay)
```

> **`n` is a retry counter, not the overall execution count.** It starts at `1`
> for the **first retry** (the second total execution of the step) and increments
> by one per retry. The initial attempt is execution `0` and has no preceding wait.
> Implementations must call the backoff function with this retry index — passing
> the overall execution count would shift every wait by one doubling (the first
> wait would become 120s) and contradict the table below.

- The first retry (`n = 1`) waits one `base_delay` window (default ~60s, matching
  the provider's "under a minute" hint).
- Each subsequent retry doubles the wait, capped at `max_delay` (default 600s).
- The delay arithmetic is saturating: extreme attempt counts can never overflow,
  and the result is always `≤ max_delay`.
- Setting `base_delay = 0` makes every wait instant — useful for fast tests.

Example with defaults (`base=60`, `cap=600`, `max_retries=5`):

| Retry | Formula            | Wait (s) |
|-------|--------------------|----------|
| 1     | `min(60·2⁰, 600)`  | 60       |
| 2     | `min(60·2¹, 600)`  | 120      |
| 3     | `min(60·2², 600)`  | 240      |
| 4     | `min(60·2³, 600)`  | 480      |
| 5     | `min(60·2⁴, 600)`  | 600 (capped) |

## Loud, never silent

Every detected rate-limit and every backoff is reported to **stderr** — the runner
never waits silently. Each retry emits a banner naming the matched signal, the wait
duration, and the attempt counter:

```text
================================================================================
⏳ RATE LIMIT detected (signal: "hit your rate limit")
   Agent step throttled by the provider. This is transient — backing off.
   Waiting 60s before retry 2/5 ...
================================================================================
```

When retries are exhausted, the step fails with an explicit, actionable message
(this exact wording is the canonical target the implementation's `bail!` must emit):

```text
Error: amplihack copilot rate limit persisted after 5 retries (6 attempts total).
The provider kept throttling this step. Increase AMPLIHACK_RATELIMIT_MAX_RETRIES
or AMPLIHACK_RATELIMIT_BASE_DELAY_SECS, or retry later.
```

## Optional `--model auto` fallback

The provider message suggests switching to the auto model to keep working. The
runner can apply this automatically for Claude/Copilot as a last resort. Codex
is excluded: it preserves the explicit model or native model selection on every
attempt, even when this variable is enabled. When
`AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL` is set to a non-empty value, the **final**
retry attempt is run with `--model auto` appended, overriding any explicit `model`
configured for that step. This behavior is **off by default** so that normal runs
never silently change models.

## Configuration

All knobs are environment variables, parsed leniently — an unset or unparseable
value falls back to its default rather than failing the run. The variable names and
defaults below are the **published contract**: `RateLimitConfig::from_env()` must read
exactly these keys and apply exactly these defaults.

| Variable | Default | Description |
|---|---|---|
| `AMPLIHACK_RATELIMIT_MAX_RETRIES` | `5` | Maximum retries **after** the initial attempt. Total executions are `1 + this`. Not used for an entry that a stand-in can follow. Clamped to a hard ceiling of `100` to bound the worst-case budget. |
| `AMPLIHACK_RATELIMIT_BASE_DELAY_SECS` | `60` | Base backoff window in seconds. `0` makes all waits instant (used by tests). |
| `AMPLIHACK_RATELIMIT_MAX_DELAY_SECS` | `600` | Upper cap on any single backoff delay. Enforced to be `≥ base_delay`. |
| `AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL` | _unset_ | When non-empty, force `--model auto` on the final Claude/Copilot retry; Codex is excluded. |
| `AMPLIHACK_LAUNCHER_BINARY` | `amplihack` | Override the launcher executable. Test-only override for injecting a fake agent binary; production behavior is identical when unset. |

### Examples

```bash
# More patient: up to 8 retries with a longer base window
AMPLIHACK_RATELIMIT_MAX_RETRIES=8 \
AMPLIHACK_RATELIMIT_BASE_DELAY_SECS=90 \
recipe-runner-rs build.yaml

# Aggressive cap so no single wait exceeds 2 minutes
AMPLIHACK_RATELIMIT_MAX_DELAY_SECS=120 \
recipe-runner-rs deploy.yaml

# Let Claude/Copilot fall back to --model auto on the last attempt
AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL=1 \
recipe-runner-rs long-task.yaml

# Disable backoff waits entirely (fast feedback in CI / tests)
AMPLIHACK_RATELIMIT_BASE_DELAY_SECS=0 \
recipe-runner-rs smoke.yaml
```

## Behavior summary

| Situation | Outcome |
|---|---|
| Claude/Copilot exits `0` | Existing success and output-capture behavior. |
| Codex exits `0` | Succeeds only after complete stdin delivery, lifecycle cleanup, and final-file validation. Empty final files succeed; missing, unsafe, unreadable, invalid UTF-8, or oversized files fail. |
| Codex fails with rate-limit text only in its transcript | Not a rate-limit signal; the step starts once and fails. |
| Codex closes with a spent allowance (usage limit or credits) | Not a rate-limit signal; the step starts once and fails. A usage limit gives the step to its next stand-in. |
| An entry that a stand-in can follow meets a rate limit | No retry; the next entry takes the step. |
| The launcher reports that it turned away an entry that a stand-in can follow | No retry; the next entry takes the step, whatever the reason. |
| Another program fails with `429` or `reset in` without the context above | Not a rate-limit signal; the step starts once and fails. |
| Non-zero exit, **no** rate-limit signal | Fail fast; Codex reports exit status and a fixed, credential-safe failure classification. Claude/Copilot retain `amplihack <cli> failed (exit N)`. |
| Non-zero exit **with** rate-limit signal, retries remain | Backoff and retry the same step; Codex logs an attempt warning, while Claude/Copilot retain their existing banner. |
| Rate-limit signal, retries exhausted | Codex reports the final exit status and rate-limit classification; Claude/Copilot retain the explicit "rate limit persisted after N retries" error. |
| Per-attempt timeout exceeded | Attempt fails; Codex terminates/reaps its owned process tree and completes I/O cleanup. |
| Bash step | Unaffected; no rate-limit handling applied. |

## FAQ

**Does this retry every failing step?**
No. Only nonzero-exit failures with a rate-limit signal are eligible. For Codex
the signal must be in the closing error; for the other programs it may be anywhere
in the captured output, and `429` and `reset in` need context. Codex stdin,
final-file, decoding, and cleanup failures are not retried merely because
diagnostics contain rate-limit text.
All other non-zero exits fail immediately, exactly as before.

**Is a Codex step at its usage limit started again?**
No. A short wait does not restore a spent allowance, so the step starts once. The
next stand-in takes the step, or the failure reaches the caller at once.

**Can it loop forever?**
No. Executions are bounded to `1 + max_retries`, and `max_retries` is clamped to a
hard ceiling. A persistent rate limit always terminates with a clear error.

**Does it parse the exact reset time from the message?**
No. The message only hints "under a minute," so the runner uses the configured
`base_delay` with exponential backoff instead of fragile text parsing.

**Will it change my model without asking?**
Only for Claude/Copilot if you opt in with
`AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL`, and only on the final retry attempt.
Codex never receives an implicit `auto` model. A step's `stand_ins` can name another
model or program, and the step's record lists each turn.

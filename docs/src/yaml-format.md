# YAML Recipe Format Reference

Complete schema reference for amplihack recipe runner YAML files.

## Top-Level Fields

| Field         | Type             | Required | Default | Description                              |
|---------------|------------------|----------|---------|------------------------------------------|
| `name`        | string           | **yes**  | —       | Recipe name                              |
| `version`     | string           | no       | `"1.0"` | Semantic version                         |
| `description` | string           | no       | `""`    | Human-readable description               |
| `author`      | string           | no       | `""`    | Author name                              |
| `tags`        | list of strings  | no       | `[]`    | Recipe tags for categorisation           |
| `context`     | map              | no       | `{}`    | Default variable values for templates    |
| `extends`     | string           | no       | —       | Parent recipe name (for inheritance). Note: only single-level inheritance is supported; extended recipes cannot themselves use `extends`. |
| `recursion`   | RecursionConfig  | no       | see below | Sub-recipe recursion limits           |
| `hooks`       | RecipeHooks      | no       | —       | Lifecycle hooks — bash commands, run by the resolved [bash interpreter](cli-reference.md#amplihack_bash) |
| `steps`       | list of Step     | **yes**  | —       | Ordered list of steps to execute         |

### RecursionConfig

Controls sub-recipe nesting limits.

| Field             | Type | Default | Description                                    |
|-------------------|------|---------|------------------------------------------------|
| `max_depth`       | int  | `6`     | Maximum sub-recipe recursion depth             |
| `max_total_steps` | int  | `200`   | Maximum total steps across all sub-recipes     |

### RecipeHooks

Shell commands executed at lifecycle boundaries.

| Field       | Type   | Description                            |
|-------------|--------|----------------------------------------|
| `pre_step`  | string | Shell command to run before each step  |
| `post_step` | string | Shell command to run after each step   |
| `on_error`  | string | Shell command to run on step failure   |

Hook commands receive context variables via template substitution. Each runs as
a bash step with a fixed 30-second timeout, under the same
[resolved bash interpreter](cli-reference.md#amplihack_bash) as ordinary
`command:` steps. A failing hook is logged as a warning and does not fail the
step.

---

## Step Fields

| Field               | Type            | Required | Default | Description                                              |
|---------------------|-----------------|----------|---------|----------------------------------------------------------|
| `id`                | string          | **yes**  | —       | Unique step identifier                                   |
| `type`              | string          | no       | inferred | `"bash"`, `"agent"`, or `"recipe"` (see inference rules) |
| `command`           | string          | no       | —       | Shell command (bash steps), run by the resolved [bash interpreter](cli-reference.md#amplihack_bash) |
| `agent`             | string          | no       | —       | Agent reference (agent steps)                            |
| `prompt`            | string          | no       | —       | Prompt template (agent steps)                            |
| `output`            | string          | no       | —       | Variable name to store step output in context            |
| `condition`         | string          | no       | —       | Expression that must be truthy to execute                |
| `parse_json`          | bool            | no       | `false` | Extract JSON from step output                            |
| `parse_json_required` | bool            | no       | `false` | Fail the step if JSON extraction fails (see below)       |
| `mode`              | string          | no       | —       | Execution mode                                           |
| `working_dir`       | string          | no       | —       | Override working directory for this step                 |
| `timeout`           | int             | no       | —       | Step timeout in seconds                                  |
| `auto_stage`        | bool            | no       | `true`  | Git auto-stage after agent steps; `false` opts the step out, and `--no-auto-stage` turns staging off for every step |
| `model`             | string          | no       | —       | Model override for agent steps (e.g. `haiku`, `sonnet`), rendered as a template |
| `context_mode`      | string          | no       | —       | Agent steps only; the one accepted value is `minimal`, which asks the launcher to start the step lightweight (see below) |
| `effort`            | string          | no       | —       | Reasoning-effort hint, rendered as a template and passed to the launcher verbatim (see below) |
| `env`               | map of strings  | no       | `{}`    | Agent steps only; `AMPLIHACK_` launch settings added to the agent's environment as written (see below) |
| `agent_binary`      | string          | no       | —       | Program that runs an agent step, or the child run of a recipe step; rendered as a template (see below) |
| `stand_ins`         | list of maps, or text | no | —       | Agent steps only; who takes the step next when its launch is turned away (see below) |
| `return_to`         | map             | no       | —       | Goes on from an earlier step when a condition holds (see below) |
| `after`             | string          | no       | —       | Shell command that runs after this step and is told how it ended (see below) |
| `recipe`            | string          | no       | —       | Sub-recipe name (recipe steps)                           |
| `recovery_on_failure` | bool            | no       | `false` | Attempt agentic recovery if sub-recipe fails (see below) |
| `context`           | map             | no       | —       | Context overrides passed to sub-recipe                   |
| `continue_on_error` | bool            | no       | `false` | Continue execution if this step fails                    |
| `fatal`             | bool            | no       | `true`  | `fatal: false` is shorthand for `continue_on_error: true` |
| `nonfatal`          | bool            | no       | `false` | Alias for `continue_on_error`                            |
| `when_tags`         | list of strings | no       | `[]`    | Step only runs when these tags match active tag filters  |
| `parallel_group`    | string          | no       | —       | Group name for parallel execution                        |

> **Note:** The `context` field provides step-specific variables that are passed as overrides to sub-recipes. In YAML you write `context:`.

### Unknown and retired step fields

A step key that isn't in the table above is **ignored, with a warning**. The
recipe still parses and runs, so an existing recipe never breaks because of an
unknown key, but a typo or an unsupported field can't silently do nothing.

The runner prints one warning per unknown key when it parses the recipe:

```text
recipe 'deploy': step 'build' has unknown field 'comand' (ignored)
```

A field that used to mean something but is now retired gets a specific
message that says what to do. The only retired field is `max_env_value_bytes`:

```text
recipe 'workflow-tdd': step 'checkpoint-3': field 'max_env_value_bytes' is retired and ignored — the runner now spills oversized env values to private files automatically; remove it from the recipe
```

`max_env_value_bytes` was a per-step setting to avoid `Argument list too long`
errors. The runner now handles oversized values automatically without
truncating them (see
[Per-value env spill](env-budget.md#per-value-env-spill-bash-steps)), so you
can remove the field.

Details:

- A step without an `id` is shown as `<index N>` (zero-based). A recipe
  without a `name` is shown as `<unnamed>`. A non-string key is shown as
  `<non-string key>`.
- Recipe names, step ids and keys are escaped (`\n`, `\u{1b}`, ...) and cut
  to 128 characters, so a warning is always a single line.
- A recipe gives at most 100 field warnings, followed by
  `… and N more unknown step fields`.
- Warnings go through the logger at `warn` level when it's enabled (for
  example `RUST_LOG=warn`). Otherwise they go to stderr prefixed with
  `warning: `.
- Each distinct warning is printed once per process, so a sub-recipe that
  runs several times in one recipe run is reported once.
- `--validate-only` lists the same messages in its own report and doesn't
  print them twice. Unknown fields are warnings, so it still exits `0`. See
  [`--validate-only`](cli-reference.md#--validate-only).

Library users who parse recipes themselves can turn the parse-time warnings
off:

```rust
use std::path::Path;
use recipe_runner_rs::parser::RecipeParser;

let parser = RecipeParser::new().without_field_warnings();
let recipe = parser.parse_file(Path::new("recipes/deploy.yaml"))?;
```

`RecipeParser::new()` (and `RecipeParser::default()`) print the warnings.
`RecipeParser` is a struct with a private field, so build it with `new()` or
`default()`; the unit-struct expression `RecipeParser` doesn't compile.

---

## Type Inference Rules

When `type` is omitted, the effective step type is inferred in this order:

1. **`recipe` field present** → `recipe` type
2. **`agent` field present** → `agent` type
3. **`prompt` present without `command`** → `agent` type
4. **Otherwise** → `bash` type (default)

An explicit `type` value always takes precedence.

```yaml
# Inferred as bash (has command, no agent/recipe/prompt)
- id: build
  command: cargo build --release

# Inferred as agent (agent field present)
- id: review
  agent: code-reviewer
  prompt: "Review {{file}}"

# Inferred as agent (prompt without command)
- id: summarise
  prompt: "Summarise the changes in {{diff}}"

# Inferred as recipe (recipe field present)
- id: deploy
  recipe: deploy-production
  context:
    env: staging

# Explicit type overrides inference
- id: special
  type: bash
  prompt: "This prompt is ignored because type is bash"
  command: echo "explicit wins"
```

---

## Template Syntax

Variables are substituted using `{{variable_name}}` syntax. Variable names may
contain letters, digits, underscores, hyphens, and dots.

```yaml
context:
  project: my-app
  branch: main

steps:
  - id: greet
    command: echo "Building {{project}} on {{branch}}"
```

### Dot Notation

Nested context values are accessed with dot notation:

```yaml
context:
  deploy:
    target: production
    region: us-east-1

steps:
  - id: deploy
    command: ./deploy.sh --target {{deploy.target}} --region {{deploy.region}}
```

### Shell Escaping

When templates are rendered for shell commands, values are shell-escaped
automatically via `shell_escape` to prevent injection. Undefined variables
resolve to an empty string.

---

## Condition Syntax

The `condition` field accepts an expression that is evaluated against the
current context. Steps with a falsy condition are skipped.

See [conditions.md](conditions.md) for the full reference. Supported operators
and built-in functions include:

- **Comparisons:** `==`, `!=`, `<`, `<=`, `>`, `>=`
- **Logical:** `and`, `or`, `not`
- **Membership:** `in`, `not in`
- **Functions:** `int()`, `str()`, `len()`, `bool()`, `float()`, `min()`, `max()`
- **Methods:** `strip()`, `lower()`, `upper()`, `startswith()`, `endswith()`, `replace()`, `split()`, `join()`, `count()`, `find()`

```yaml
- id: deploy
  condition: "branch == 'main' and tests_passed == 'true'"
  command: ./deploy.sh
```

---

## JSON Extraction (`parse_json`)

When `parse_json: true`, the runner attempts to extract structured JSON from step
output using three strategies in order:

1. **Direct parse** — the entire trimmed output is valid JSON.
2. **Markdown fence extraction** — JSON inside `` ```json ... ``` `` fences.
3. **Balanced bracket detection** — locates the first `{`…`}` or `[`…`]` block with proper depth tracking, string awareness, and escape handling.

If all strategies fail a warning is logged and the raw output is stored.

```yaml
- id: get-config
  command: curl -s https://api.example.com/config
  output: api_config
  parse_json: true

- id: use-config
  command: echo "Region is {{api_config.region}}"
```

### Strict Mode (`parse_json_required`)

By default, JSON extraction failure degrades the step (status becomes `degraded`)
but the recipe continues. Set `parse_json_required: true` to make extraction
failure a hard error that stops the recipe.

```yaml
- id: must-be-json
  command: curl -s https://api.example.com/data
  parse_json: true
  parse_json_required: true  # fails the recipe if output isn't valid JSON
  output: api_data
```

| `parse_json_required` | On extraction failure        |
|-----------------------|------------------------------|
| `false` (default)     | Step marked `degraded`, raw output stored, recipe continues |
| `true`                | Step marked `failed`, recipe stops immediately |

---

## Sub-Recipe Recovery (`recovery_on_failure`)

When a sub-recipe step fails, set `recovery_on_failure: true` to trigger an
agentic recovery attempt. The runner sends the failure details to an agent,
which attempts to complete the remaining work.

```yaml
- id: deploy
  recipe: deploy-to-staging
  recovery_on_failure: true  # agent attempts recovery if deploy fails
```

If the agent's recovery output contains "STATUS: COMPLETE" or "recovered",
the step is marked as recovered and the recipe continues. Otherwise, the
original failure propagates.

---

## Model Override (`model`)

Agent steps can override the default model using the `model` field. The value
is passed to the selected provider adapter. For Codex, it is forwarded explicitly
as `--model`; omission leaves selection to native Codex configuration. Codex
never uses an implicit `auto` fallback. Choose a provider-supported identifier;
the Claude examples below are not portable Codex model names. See
[Codex agent steps](codex-exec.md).

```yaml
- id: quick-check
  agent: reviewer
  prompt: "Quick lint check on {{file_path}}"
  model: haiku  # fast, cheap model for simple tasks

- id: deep-review
  agent: reviewer
  prompt: "Thorough security review of {{file_path}}"
  model: sonnet  # more capable model for complex analysis
```

`model` is rendered with the step's context before it is passed on, so a recipe
can choose a model from earlier output, from a `context:` block or from `--set`:

```yaml
context:
  review_model: sonnet

steps:
  - id: review
    agent: reviewer
    prompt: "Review {{file_path}}"
    model: "{{review_model}}"
```

The rendered value is trimmed, and a value that renders to nothing is treated as
absent: no `--model` argument is passed and the launcher's own default stands.
A template referring to a variable that does not exist renders to nothing, so a
misspelled variable name falls back to the default rather than failing. Watch
the render warning in the log if a model override appears not to take effect.

The runner does not check that the model exists, and holds no list of model
names. It checks four things about the trimmed string: no leading `-`, no
whitespace, no control or format character, at most 256 bytes. The leading
hyphen would be read as an option by the launcher's own argument parser. The
whitespace rule is a conservative one rather than a necessity: the value is
passed as a single element of an argument vector and never through a shell, so a
space survives inside it just as `$`, `;` and `[` do, but no published model
identifier contains one, and anything downstream that re-parses the value would
split it where the argument vector does not. Shell metacharacters are inert here
and are **not** rejected. Every identifier in use passes unchanged, including
Vertex AI's `claude-sonnet-4-5@20250929`, a Bedrock
`us.anthropic.claude-sonnet-4-5-v1:0` or inference-profile ARN, a tier word, and
a context-window suffix such as `opus[1m]` or `claude-opus-5[1m]`.

Where the recipe writes the model out in full, that check runs on the trimmed
value as the recipe is read, so
[`--validate-only`](cli-reference.md#--validate-only) reports a value that could
never have launched anything and the run does not start. Where the value holds a
`{{…}}` [placeholder](cli-reference.md#template-references), its final form is
not known until the step has its context, and the check runs there instead.
Either way a failing value fails loudly rather than quietly falling back to the
launcher's default, and the message names the step and the field without echoing
the value. Because `model` becomes an argv token, and argv is readable by other
local processes, do not render a secret into it.

Where amplihack's launcher accepts tier words such as `fast`, `standard` and
`strong`, they travel in this same `model` field. The runner passes them through
byte for byte; the launcher resolves them. There is one field for choosing a
step's model, whether the value names a model or names a tier.

---

## Lightweight Agent Steps (`context_mode`)

An agent step that only needs its own rendered prompt can ask to start without
the rest of the session's context:

```yaml
- id: classify
  agent: analyzer
  prompt: "Classify this diff as feature, fix or chore. Answer with one word.\n\n{{diff}}"
  context_mode: minimal
  model: fast
  output: category
```

`context_mode` accepts exactly one value, `minimal`. Omitting the field is how a
step asks for the normal start, and that is what every step does today. There is
no value that spells "full".

`minimal` sets `AMPLIHACK_STEP_CONTEXT=minimal` on the agent child, and the
launcher decides what a minimal start means for its harness. The runner itself
trims no prompt, drops no agent system prompt and changes no argument on account
of the field, so a launcher that ignores the variable runs the step exactly as
before. The field is a cost hint: it asks for less context, never for more
access.

An unrecognised value, and the field on a step that is not an agent step, are
both parse errors rather than warnings: a typo should not silently cost the
saving, and a misplaced field should not look as if it worked.

```text
Error: Failed to parse recipe: Invalid recipe: Step 'classify': context_mode 'mininal' is not recognised; the only accepted value is 'minimal'
```

```text
Error: Failed to parse recipe: Invalid recipe: Step 'build': context_mode is only valid on an agent step
```

Both exit `2`, from a normal run and from
[`--validate-only`](cli-reference.md#--validate-only) alike, and no step runs.
Each message names the step that owns the mistake, and the step id and the
rejected value are escaped for display exactly as every other parse diagnostic
escapes them. A misspelled *key* — `context_mdoe` — is still an unknown field
and still a warning, as
[unknown step fields](#unknown-and-retired-step-fields) have always been.

`context_mode` has no bearing on a bash step or a recipe step, which is why
declaring it on one is rejected outright. It is also the only field of the three
restricted this way: `effort` and `model` are accepted wherever either makes
sense.

Changing `context_mode` on a step changes the step definition that recovery
fingerprints, so a step whose `context_mode` was added, altered or removed
re-executes on the next resume rather than reusing its stored record.

---

## Per-Step Effort (`effort`)

`effort` is a free-form hint passed to the launcher alongside the model:

```yaml
- id: classify
  agent: analyzer
  prompt: "Classify this diff. Answer with one word.\n\n{{diff}}"
  context_mode: minimal
  effort: low

- id: design
  agent: architect
  prompt: "Design the migration described in {{spec_path}}"
  effort: "{{design_effort}}"
```

Like `model`, it is rendered with the step's context, trimmed, and treated as
absent when it renders to nothing. It reaches the agent as
`AMPLIHACK_STEP_EFFORT`.

The runner holds no vocabulary for the field, because accepted values differ per
harness. It checks only that the trimmed value is at most 256 bytes and free of
control and format characters — NUL and ESC, and the bidi overrides that would
reverse the display of a record written from it — then passes it through. As
with `model`, a value written out in full is checked as the recipe is read and a
value holding a `{{…}}` [placeholder](cli-reference.md#template-references) when
the step resolves. A value failing that check fails, as an unusable `model`
does, rather than being dropped. A value the launcher does not recognise is the
launcher's concern, not a recipe error.

Where a step's `model:` names a tier, that tier already implies an effort, and
amplihack's launcher uses `effort:` as the override for the one it implies. The
[precedence in full](step-context-contract.md#amplihack_step_effort) is the
launcher's, not the runner's: the runner reads no tier word out of `model:` and
derives nothing.

`effort` is accepted on any step, exactly as `model` is, and ignored where no
agent is launched. A recipe step with `recovery_on_failure: true` does launch an
agent when its sub-recipe fails, and that launch carries the step's `effort`,
just as it already carries the step's `model`.

There is **no step-type check on `effort`** and no warning when a bash step or a
recipe step declares one: it is silently unused, the way `model` on a bash step
has always been. `effort` and `model` are the same kind of field — a hint for
whatever agent a step launches — and they behave the same way on a step that
launches none. The restriction belongs to `context_mode` alone, which names a
start that only an agent launch can have.

Silently unused means *entirely* unused. On a **bash step** — the one type that
can never launch an agent — neither field is rendered, checked or recorded, so
a `model:` or `effort:` that would fail an agent step cannot fail a bash step
and does not appear in its [record](step-context-contract.md#step-records). The
parse-time check keeps that exemption, so a bash step carrying such a value
validates as it always has. On
a recipe step the fields are resolved, because its recovery launch needs them,
and the length and character checks above apply.

As with `context_mode`, `effort` is part of the step definition that recovery
fingerprints, so editing it invalidates that step's stored progress and the step
re-executes on the next resume.

For the launch contract in full — the step identifier the runner also passes,
which launches carry what, and what step records show — see the
[Step context contract](step-context-contract.md).

## Launch Settings for an Agent Step (`env`)

`env` passes named settings to the program that runs one agent step. Each
name and value is added to that program's environment exactly as written:

```yaml
- id: long-review
  type: agent
  prompt: "Review the design in {{design_doc}}"
  env:
    AMPLIHACK_EXAMPLE_SETTING: "1h"
```

Every name must begin with `AMPLIHACK_`. The runner does not load a recipe
that sets any other name, and the error gives the step and the variable:

```
Error: Failed to parse recipe: Invalid recipe: Step 'long-review': env variable 'PATH' is not accepted; every name must begin with 'AMPLIHACK_' and continue after it
```

The variables the runner sets on an agent itself are also not accepted:
`AMPLIHACK_AGENT_BINARY`, `AMPLIHACK_SESSION_DEPTH`, `AMPLIHACK_MAX_DEPTH`,
`AMPLIHACK_MAX_SESSIONS`, `AMPLIHACK_TREE_ID`, the three step contract
variables and any name beginning with `AMPLIHACK_RECOVERY_`. A value must be a
string; quote a number or a word such as `true`.

Values are not rendered. `"{{chosen}}"` reaches the program as the eleven
characters `{{chosen}}`.

The pairs are added after the `--env-allow` filter, so a step's own settings
reach its agent whether or not the allowlist includes them. They are added to
that step's agent alone: the next agent step starts without them, and the JSON
repair retry of the same step starts with them.

`env` has no effect on a bash step or a recipe step. The name rule applies to
every step, so a bash step that sets `PATH` here is rejected at load in the
same way.

A step without `env` runs exactly as before, and its recovery fingerprint is
unchanged. Adding, changing or removing `env` changes the step definition that
recovery fingerprints, so the step runs again on the next resume.

## Program of a Step (`agent_binary`)

`agent_binary` names the program that runs one agent step. The other steps keep
the program of the run, which [`--agent-binary`](cli-reference.md#--agent-binary-provider)
chooses:

```yaml
context:
  reviewer: codex

steps:
  - id: implement
    agent: builder
    prompt: "Implement {{task_description}}"

  - id: review
    agent: reviewer
    prompt: "Review the change"
    agent_binary: "{{reviewer}}"
```

The value is rendered and trimmed as `model` is. An absent or empty value means
the program of the run. The accepted names are the agents that amplihack
launches: `agy`, `amplifier`, `claude`, `codex`, `copilot` and `gemini`. Any
other name fails the step before anything is launched. The error names the step
and does not repeat the value. `continue_on_error` applies as for any failure.

The program decides how the prompt is delivered and which arguments are passed,
exactly as when the whole run uses it. The step's agent has the program in
`AMPLIHACK_AGENT_BINARY`, so that a hook or a nested run resolves the same one.

`model` is passed on as written. A model name that one program knows may mean
nothing to another, so a step that names its program usually names its model too.

On a **recipe step**, `agent_binary` is the program of the child run:

- the child's agent steps that name no program use it;
- a recipe step in the child passes it on, unless it names another;
- the child's bash steps and hooks have it in `AMPLIHACK_AGENT_BINARY`;
- the recovery agent of `recovery_on_failure` uses it.

The parent's later steps use the program of the parent again. On a bash step the
field is not read.

A step's program is part of what recovery compares. When a run is resumed, a step
whose program is unchanged keeps its recorded answer. A step whose program
changed runs again, also when the change was made on the recipe step above it.

## Stand-ins for a Step (`stand_ins`)

`stand_ins` is an ordered list of who takes an agent step next when the launch of
the step's own configuration is turned away, for example by a usage limit, a rate
limit, a rejected sign-in or a missing program:

```yaml
- id: review
  agent: reviewer
  prompt: "Review the change"
  model: opus
  effort: high
  output: verdict
  stand_ins:
    - model: sonnet
    - agent_binary: copilot
      model: gpt-5
```

Each entry has the optional keys `agent_binary`, `model` and `effort`. A key that
is empty counts as left out.

- An entry that names no program, or the program of the step, takes the step's
  `model` and `effort` for a key that is left out.
- An entry that names another program takes neither. A key that is left out means
  that program's default.

The program of the step is its own `agent_binary`, or the program of the run when
the step names none. In the example the first stand-in is the step's program with
`sonnet` and the effort `high`. The second is `copilot` with `gpt-5` and no effort.

The step's own configuration takes the first turn. A stand-in is taken only when
the turn before it **failed** and the runner reads that failure as a launch that
was turned away. It has two readings and tries them in this order.

### The launcher's report

The launcher reports a launch that it turned away with the exit status `83`
together with a line on standard error:

```
amplihack.launch.turned_away reason=<reason>[ kind=<kind>][ reset=<instant>]
```

The launcher writes the reasons `usage_limit`, `rate_limit`, `sign_in_rejected`
and `program_unavailable`. The next entry takes the step for each of them, and for
any other word too. The last such line counts. The runner does not look for it on
standard output.

Neither part is enough alone. A client can end with `83` by itself, so that status
without the line is an ordinary failure, and so is the line with another status. A
limit sentence beside either is still read as below.

### Limit sentences

When the launcher reports nothing, the runner reads the text of the failure for
one of these:

- a usage limit, when the client reports that an allowance is spent;
- a [rate limit](rate-limit-handling.md#what-counts-as-a-rate-limit).

When both readings apply, the reason of the launcher is the one recorded.

These reports count as a usage limit, in any letter case:

- of Claude Code, `You've hit your` followed by `limit`, `session limit`,
  `5-hour limit`, `weekly limit`, `usage limit`, `Opus limit`, `Sonnet limit` or
  `Fable limit`, or by a text with `spend limit` on the same line;
- of Claude Code, a line that begins with `You've hit your` and holds `limit` and
  a middle dot (`·`), whatever limit it names, and a line that begins with
  `Claude AI usage limit reached|` and a number;
- `You've reached your usage limit`;
- of Codex, a closing error that opens with `You've hit your usage limit` or
  `Usage limit reached. You've reached your usage limit`.

Not every spent allowance is read as a usage limit. A Codex workspace that is out
of credits, for example, is a general failure and does not give the step to a
stand-in, unless the launcher reports the launch as turned away.

### What follows a launch

Any other failure ends the step, and so does an interruption. A successful answer
that mentions a limit is an answer. When every entry is turned away, the failure of
the last one ends the step.

An entry that another can follow is launched once: when it is turned away, the next
entry takes the step. The last entry makes the
[short retries](rate-limit-handling.md) of a rate limit, as a step without
`stand_ins` does. The launcher's report neither starts nor stops those retries.

Each entry is a fresh session with the same prompt. It starts on the work tree as
the failed turn left it, which that turn may have changed. Each entry has the
step's whole `timeout`, so a step can take that long once for each entry.

### The usage wait

The launcher can wait for a spent allowance to return. On every turn that another
entry can follow, the runner starts the agent with
`AMPLIHACK_USAGE_LIMIT_WAIT=0`, also when the step's `env` sets that variable.
The limit then comes back as a failure and the next entry can take the step. The
last entry keeps the usual wait, and so does a step without `stand_ins`.

Everything that the agent starts inherits the switched-off wait, a nested recipe
run included.

### The launcher's overflow

The launcher can run a step again on another program when the step's own cannot
run it. Its setting is `AMPLIHACK_OVERFLOW_HARNESSES`. The runner sets it to `off`
on every launch of a step that names `agent_binary` or has stand-ins, the last
entry included and also when the step's `env` sets that variable. So only the
recipe moves such a step, and its record names the program that ran. Everything
that the agent starts inherits the setting.

A step that names neither field has the value of the runner's environment. This
includes a step of a child run that only inherits its program from the recipe step
above it.

### Passing the whole list in

`stand_ins` can be text. The text is rendered, and the result is read as a JSON
list. Empty text or an empty list means no stand-ins:

```yaml
context:
  review_stand_ins: ""

steps:
  - id: review
    agent: reviewer
    prompt: "Review the change"
    stand_ins: "{{review_stand_ins}}"
```

```bash
recipe-runner-rs review.yaml \
  --set 'review_stand_ins=[{"model": "sonnet"}, {"agent_binary": "copilot"}]'
```

In a list written in the recipe, each value is rendered. Values in a list that
came from the context are used as they are and not rendered again.

The whole list is checked before the first launch. A result that is not a list of
maps, another key, a value that is not text, an unknown program, or a `model` or
`effort` that would be refused on the step fails the step, and nothing is
launched. `stand_ins` on a bash step or a recipe step is an error when the recipe
is loaded.

### Who answered

A step with stand-ins and an `output` name also sets `<output>_answered_by` for
later steps. It is a map with the keys `entry`, `agent_binary`, `model` and
`effort`. `entry` is `0` for the step itself and `1` for its first stand-in. A
value that was not set is `null`:

```yaml
- id: note
  condition: "verdict_answered_by['entry'] > 0"
  command: echo "A stand-in reviewed this:" {{verdict_answered_by}}
```

The variable is set only when the step has at least one stand-in, whether or not
one was needed. When a later step without stand-ins stores its answer under the
same `output` name, the variable becomes `null`.

A recipe that uses `recovery` lists the variable under `persist.context` beside
the output, or the step is not reused.

The [record of the step](step-context-contract.md#step-records) lists every turn
and the reason for each stand-in. The log that `--progress` writes has one
`agent_turn` event for each agent launch. When a stand-in takes the step, a line on
standard error gives the reason and says whether it was read from the launcher's
report or from a limit sentence.

With `parse_json`, the repair of an answer goes to the entry that gave it. If that
entry is then turned away, the entries after it can take the repair.

## A Command After a Step (`after`)

`after` is a shell command that runs once its step has ended, whether the step
succeeded, failed or timed out. Use it to release what the step held, or to
report the end of the step:

```yaml
steps:
  - id: review
    prompt: Review the change.
    output: review
    timeout: 1800
    after: ./release-place.sh
```

It is allowed on agent, bash and recipe steps. The command is rendered as a
bash step's `command` is, and the same interpreter runs it with the same
environment. It runs in the working directory of the run, as a hook does, and
not in the step's `working_dir`.

It runs inside the step: after the output is stored in the context, and before
the recipe's `post_step` or `on_error`. A step with stand-ins, retries or a
repair of its JSON runs it once, after the last of them. With `return_to` it runs
once in each pass, before the return.

### What the command is told

| Variable | Value | Not set when |
|----------|-------|--------------|
| `AMPLIHACK_STEP_ID` | The step's `id` | The id [cannot be placed in an environment](step-context-contract.md#amplihack_step_id) |
| `AMPLIHACK_STEP_OUTCOME` | `succeeded`, `failed` or `timed_out` | Always set |
| `AMPLIHACK_STEP_EXIT_STATUS` | The exit status of the step's process | The step timed out, a signal ended it, no process was started, or the step is a recipe step |
| `AMPLIHACK_STEP_AGENT_BINARY` | The program that answered an agent step | No agent was launched, or the step is not an agent step |
| `AMPLIHACK_STEP_MODEL` | The model that answered an agent step | As above, or no model was chosen |
| `AMPLIHACK_STEP_OUTPUT_FILE` | The path of a file with the step's output | Always set |

A name that is not set has no value from outside the run or from a context
variable either.

For a step with stand-ins, the program and the model are those of the entry that
answered. For a failed agent step, the outcome, the status, the program and the
model are those of its last launch. A process can end with status `0` and the step
still fail, for example when `parse_json_required` refuses its answer: the outcome
is then `failed` and the status `0`. A degraded step has `succeeded`.

The step id is text from the recipe. Quote it in a command, and do not use it as a
path without a check.

The output file holds the output that the step's record holds. It is empty for a
failed step. Only the user of the run can read it (mode 0600), it lies in the
temporary folder of the run, and it is removed after the command, also when the
command fails. A runner that is killed while the command runs leaves the file.

### Time limit

The command runs under the step's `timeout`, counted anew. Without `timeout`, or
with `timeout: 0`, it has no limit.
[`--timeout-action report`](cli-reference.md#--timeout-action-killreport) applies to
it as to a bash step.

On a bash step with a limit, a command that itself exits with status 124 cannot be
told from one that the limit ended. The outcome is then `timed_out`. The same holds
for an `after` command under a limit: the warning about it then gives the status 124
and names both causes.

### When the command fails

A failing `after` does not change the result of the step: its status, output, error
and duration stay, and the run goes on. The log has a warning that names the step
and gives the exit status, and also the limit when that may have ended the command.
It holds nothing that the command printed. When the command could not be started, for
example because the output file could not be created, the warning gives the cause
instead.

What a failed command wrote to standard output and to standard error is kept in two
private files (mode 0600), in the folder of `--log-dir` or in the temporary folder. A
stream to which it wrote nothing has no file. The run reports the path of each file
under the id of the step, in `diagnostic_artifacts` or in the text output, and the
record of the standard error has `"stream": "stderr"`: see
[Failed Bash Stdout](cli-reference.md#failed-bash-stdout). The runner does not remove
these files. The output of a command that succeeds is not kept.

In a run with recovery, a step whose `after` failed is not kept for reuse. A resumed
run runs the step and its `after` again.

### When it does not run

- The step was skipped, by its `condition` or by tags.
- The step was restored by recovery, or skipped by a resume from a checkpoint.
- The step was not started: its `condition` could not be read, a value such as
  `agent_binary` or `model` was refused, or the total step limit was reached.
- The run is a dry run. The log says that the command would run.
- The run was told to stop, or was killed.

## Going Back to an Earlier Step (`return_to`)

`return_to` sends the run back to an earlier step of the same recipe when a
condition holds. The steps between run again in order:

```yaml
recursion:
  max_total_steps: 40

steps:
  - id: prepare
    type: bash
    command: ./prepare.sh
  - id: work
    prompt: Do the work.
  - id: check
    type: recipe
    recipe: check
    return_to:
      step: prepare
      when: "check_next == 'again' and recipe_pass < 4"
```

Both keys are required, and another key is an error when the recipe loads.

- `step` is the id of an earlier step of the same recipe, outside any parallel
  group. It can be a step inherited through `extends`. An unknown step, a later
  step, the step itself or a step in a parallel group is an error when the recipe
  loads. So is `return_to` on a step in a parallel group.
- `when` is an expression as in [`condition`](conditions.md).

`when` is read last, after the step and after the recipe's `post_step` or
`on_error` hook. It is read when the step completed, and when it failed and
`continue_on_error` is set. It is not read for a step that was skipped, that ended
the run, or that recovery restored. A `when` that cannot be read fails the step, and
`continue_on_error` applies to that failure.

On a recipe step, `when` reads what the child exported. In the example, the child
`check` stores `again` in `check_next` and ends normally. A return never leaves a
child recipe: it names a step of the recipe that holds the field.

### The number of the pass (`recipe_pass`)

In a recipe that has a step with `return_to`, the context name `recipe_pass` holds
the number of the pass. It is `1` before any return, and each return adds one. The
runner owns the name there. A value from the recipe's `context`, from the caller,
from the `output` of a step or from a child recipe is not used.

Each recipe counts its own passes. A child recipe without the field sees the number
of its parent, as it sees every other name. The number of a child that has the field
is not exported. In a recipe without the field, whose parents have none either, the
name is an ordinary one.

### Set `recursion.max_total_steps`

The runner sets no bound of its own on the number of returns. Write one in `when`, as
the example does. Every step of every pass counts towards
`recursion.max_total_steps`, and this limit ends a loop that does not stop, with the
message `Total step limit (40) exceeded`.

A recipe with returns sets this value: high enough for the passes it means to make,
and low enough to end a loop early. The value of the top recipe counts for the whole
run. The value in a child recipe is not used when a parent starts it.

### Outputs at a return

At a return the outputs of every step from the target up to the returning step become
`null`, with the names that a child recipe added or changed. A step that its condition
skips in the new pass therefore has no output of the earlier one.

Two rules follow for a name that more than one place sets:

- A name whose value was last written by a step before the target keeps that value,
  also when a step that runs again declares it as its `output`. The earlier step does
  not run again. A step that sets a name to the value it already has is the last one
  to write it. A value that the step's `context` hands to a child unchanged does not
  count as set.
- A value from the recipe's `context` or from the caller becomes `null` when a step
  from the target to the one before the returning step declares the name as its
  `output`, even if that step was skipped. To keep such a value, give it a name that
  no step in the loop declares.

The returning step keeps its output and what its child exported, so the earlier steps
can read why the run came back. These become `null` when the step is skipped or fails
in a later pass.

When a child recipe fails in a later pass and an agent recovers its step
(`recovery_on_failure`), nothing is exported from the failed child. The names that this
child can set then become `null`, so `when` does not read the earlier decision again.
These are the names in its `context`, the outputs of its steps, the names that the step
hands to it with a new value, and the same of the recipes that it starts. Other names
that the returning step kept stay as they are. When the child starts a recipe whose name
is a template, or one that cannot be read, the runner does not know the names, and all
that the returning step kept become `null`. The same holds for a recovery beneath the
returning step's child.

When a child recipe starts in a later pass, two kinds of name give way to the default
in the child's own `context`: a name that a return set to `null`, and a name that the
same recipe step wrote in an earlier pass. A child, the returning one included, so does
not take its earlier decision for a new one. The other names of the parent override the
child's defaults as in the first pass. The same holds for a recipe that the child
starts in turn, until a step sets the name again.

A name that the returning step kept and for which the child has no default carries over
into the child. If the child does not write it in the new pass, `when` reads the old
value again. Give the name of the decision a default in the child's `context`, or let
the child write it in every pass:

```yaml
name: check
context: {check_next: ""}
```

To hand a returning child what it decided before, although it has a default, name it in
the step's `context`: `context: {check_next: "{{check_next}}"}`.

### Records, log and recovery

The step results and the audit log hold the steps of every pass. The log that
`--progress` writes has one `return` event for each return, with the keys `from`, `to`
and `pass`, the number of the pass that begins. Standard error has a line for it:

```text
↩ check → prepare (pass 2)
```

A return makes the steps from the target on run again, whatever their
`recovery.replay` says. A run that stopped in a later pass is resumed in that pass.
List the outputs that the recipe needs after a return under `persist.context`. See
[Durable recovery](https://github.com/rysweet/amplihack-recipe-runner/blob/main/RECOVERY.md#returns-to-an-earlier-step).

A dry run shows the target and the condition, and returns nowhere.

---

## Complete Examples

### 1. Simple Bash-Only Recipe

```yaml
name: build-and-test
version: "1.0"
description: Build the project and run tests
author: dev-team
tags: [ci, build]

context:
  build_mode: release

steps:
  - id: clean
    command: cargo clean

  - id: build
    command: cargo build --{{build_mode}}

  - id: test
    command: cargo test --{{build_mode}}
    output: test_results

  - id: report
    command: echo "Tests complete. Results {{test_results}}"
```

### 2. Agent-Based Workflow

```yaml
name: code-review-workflow
version: "1.0"
description: Automated code review with AI agents

context:
  target_branch: main

steps:
  - id: get-diff
    command: git diff {{target_branch}} --stat
    output: diff_summary

  - id: review
    agent: code-reviewer
    prompt: |
      Review the following changes against {{target_branch}}:
      {{diff_summary}}
      Focus on correctness, security, and performance.
    output: review_result
    parse_json: true

  - id: check-approved
    condition: "review_result.approved == true"
    command: echo "Review passed"

  - id: request-changes
    condition: "review_result.approved != true"
    command: echo "Changes requested — see review_result.comments"
```

### 3. Sub-Recipe Composition

```yaml
name: full-pipeline
version: "2.0"
description: End-to-end pipeline composing smaller recipes

context:
  environment: staging

steps:
  - id: lint
    recipe: lint-check

  - id: build
    recipe: build-project
    context:
      build_mode: release
      target: "{{environment}}"

  - id: deploy
    recipe: deploy-service
    context:
      env: "{{environment}}"
      version: "{{build.version}}"
    condition: "environment != 'local'"
```

### 4. Recipe with Hooks, Tags, and Recursion Limits

```yaml
name: guarded-pipeline
version: "1.0"
description: Pipeline with lifecycle hooks and safety limits
author: platform-team
tags: [production, safe]

recursion:
  max_depth: 3
  max_total_steps: 50

hooks:
  pre_step: echo "[$(date -Iseconds)] Starting step"
  post_step: echo "[$(date -Iseconds)] Finished step"
  on_error: |
    echo "FAILED — sending alert"
    curl -s -X POST https://alerts.example.com/hook \
      -d '{"step": "failed", "recipe": "guarded-pipeline"}'

context:
  notify: true

steps:
  - id: preflight
    command: ./scripts/preflight-check.sh

  - id: migrate
    command: ./scripts/migrate.sh
    when_tags: [database]

  - id: deploy
    command: ./scripts/deploy.sh
    when_tags: [deploy]

  - id: smoke-test
    command: ./scripts/smoke-test.sh
    timeout: 120
    when_tags: [deploy]

  - id: notify
    condition: "notify == 'true'"
    command: echo "Pipeline complete"
```

### 5. Recipe with `continue_on_error` and Conditions

```yaml
name: resilient-checks
version: "1.0"
description: Run multiple checks, collecting results even on failures

context:
  strict: false

steps:
  - id: lint
    command: cargo clippy -- -D warnings
    output: lint_result
    continue_on_error: true

  - id: test
    command: cargo test 2>&1
    output: test_result
    continue_on_error: true

  - id: audit
    command: cargo audit
    output: audit_result
    continue_on_error: true

  - id: gate
    condition: "strict == 'true'"
    command: |
      echo "Lint: {{lint_result}}"
      echo "Test: {{test_result}}"
      echo "Audit: {{audit_result}}"
      # Fail the pipeline in strict mode if any check failed
      exit 1

  - id: summary
    condition: "strict != 'true'"
    command: |
      echo "=== Check Summary ==="
      echo "Lint:  {{lint_result}}"
      echo "Test:  {{test_result}}"
      echo "Audit: {{audit_result}}"
      echo "Non-strict mode — pipeline continues"
```

---
title: CLI Reference
description: Command-line options, output and failure diagnostics for recipe-runner-rs.
doc_type: reference
last_updated: 2026-11-17
---

# CLI Reference

Complete reference for the `recipe-runner-rs` command-line interface.

## Contents

- [Synopsis](#synopsis)
- [Subcommands](#subcommands)
- [Global options](#global-options)
- [Context file](#--context-file-path)
- [JSON recipe input](#json-recipe-input)
- [Sub-recipe references](#sub-recipe-references)
- [Agent prompt transport](#agent-prompt-transport)
- [Failed bash stdout](#failed-bash-stdout)
- [Exit codes](#exit-codes)
- [Smart context value parsing](#smart-context-value-parsing---set)
- [Environment variables](#environment-variables)
- [Usage examples](#usage-examples)

## Synopsis

```
recipe-runner-rs [OPTIONS] [RECIPE] [COMMAND]
recipe-runner-rs list [OPTIONS]
recipe-runner-rs --capabilities
```

## Subcommands

### `list`

Discover and display all available recipes found in the configured search directories.

```bash
recipe-runner-rs list
recipe-runner-rs list --recipe-dir ./custom-recipes
recipe-runner-rs list --recipe-dir ./team-recipes --recipe-dir ./personal-recipes
```

## Global Options

### `--capabilities`

Standalone compatibility probe. Emits one JSON object with `schema_version: 1`,
the compiled package `version`, and
`capabilities: ["codex_exec", "durable_recovery_v1", "context_file_v1", "agent_prompt_file_v1"]` on Unix
(an empty capability list on non-Unix), then exits zero.
It performs no update, cache-write, network, or agent-startup work. Do not combine
it with other arguments. See the [capability API](codex-exec.md#compatibility-probe-api).

### `--no-update-check`

Make no update check at startup for this run: no request to GitHub and no update cache file under
`$HOME/.config/recipe-runner-rs/`. The option is read before argument parsing and is accepted in any position,
including after a subcommand.
Setting `RECIPE_RUNNER_NO_UPDATE_CHECK=1` in the environment has the same effect. Without either, the
startup check is unchanged.

```bash
recipe-runner-rs deploy.yaml --no-update-check
```

### `--agent-binary <PROVIDER>`

Select the agent provider, for example `claude`, `copilot`, or `codex`. Takes
precedence over `AMPLIHACK_AGENT_BINARY`; the default is `claude`. A step can name
another program with [`agent_binary`](yaml-format.md#program-of-a-step-agent_binary).

```bash
recipe-runner-rs review.yaml --agent-binary codex
```

Codex uses noninteractive exec with complete stdin instructions and private
final-message capture. See [Codex agent steps](codex-exec.md) for configuration,
model, timeout, and result behavior. Codex exit zero alone is insufficient:
stdin delivery, lifecycle cleanup, and final-file validation must succeed.
Successful final text is verbatim within `MAX_STEP_OUTPUT_BYTES`; oversized
files fail instead of being truncated.

### `--timeout-action <kill|report>`

Choose what happens when an agent step's `timeout`, a shell step's `timeout` or the 30 second deadline of a
`pre_step`, `post_step` or `on_error` hook is reached. A step's `after` runs under the step's `timeout` and counts
as a shell step here.

- `kill` (default): the child is killed and the step fails, as before.
- `report`: the overrun is reported once on stderr, naming the kind of step, the limit and the process id, and the
  runner keeps waiting. Nothing is killed and the step does not fail because of the timeout; its result is whatever
  the child produces when it ends. The `timeout` utility is not used for shell steps in this mode.

A hook's overrun is reported with the same line as a shell step ("Shell step exceeded its 30s timeout"), because a
hook runs as a shell step.

The Codex adapter has its own deadline handling and does not take part: with `report`, a Codex step runs without a
deadline, and the runner prints a notice on stderr once per step saying so (it does not depend on `RUST_LOG`).

```bash
recipe-runner-rs deploy.yaml --timeout-action report --log-dir ./agent-logs
```

### `--log-dir <DIR>`

Keep agent output and stderr logs in `DIR`. A directory the runner creates (with its parents) is readable only by
its owner (mode 0700); the mode of a directory that already exists is left as it is. The log files are created
readable only by their owner (mode 0600) in either case. Each agent attempt writes `agent-step-<attempt>-<time>.log` (the agent's standard output) and
`agent-stderr-<attempt>-<time>.log` (its standard error), and neither is removed when the step ends. Without the
option the output log is removed with the step's temporary directory and the stderr log is kept under
`/tmp/amplihack-agent-stderr` only when the step fails or times out. The Codex adapter's private output is not copied.

The directory also holds [retained stdout from failed bash steps](#failed-bash-stdout), and the stdout and stderr
of failed `after` commands. Relative paths resolve
against the CLI's current working directory, independently of `-C` and the step's working directory. Without
`--log-dir`, these files are still retained in the ordinary temporary directory.

### `--launcher <PATH>`

Run agent steps through the launcher at `PATH` instead of `amplihack`. The path must be absolute: a relative path
exits with code 4, and the program is never chosen by a search of `PATH`. The option takes precedence over
`AMPLIHACK_LAUNCHER_BINARY`. Without the option, `AMPLIHACK_LAUNCHER_BINARY` applies, then `amplihack`, as before.

```bash
recipe-runner-rs review.yaml --launcher /opt/tools/amplihack
```

### `--no-allow-all-tools`

Do not pass `--allow-all-tools` to the Copilot CLI. This is the per-run equivalent of setting
`AMPLIHACK_NO_ALLOW_ALL_TOOLS` to a non-empty value; either one suppresses the flag. Without them the runner passes
`--allow-all-tools` to `copilot` so that non-interactive steps do not wait for tool approval; with the flag
suppressed, a step that needs a tool the CLI would ask about fails instead.

### `--no-add-dir`

Do not grant the step's working directory to the agent CLI with `--add-dir`. Without the option every Claude-family
and Copilot agent step is given `--add-dir .` from its effective working directory, keeping rendered paths off argv.
With it, that grant is not made. A Copilot step is still granted the directory that holds its private prompt file,
because Copilot cannot read its prompt without it (see [Agent prompt transport](#agent-prompt-transport)). The
Codex adapter passes no `--add-dir` and is unaffected.

### `-C, --working-dir <DIR>`

Set the working directory for recipe execution.

**Default:** `.` (current directory)

```bash
# Run a recipe from a different directory
recipe-runner-rs deploy.yaml --working-dir /home/user/my-project

# Short form
recipe-runner-rs deploy.yaml -C /home/user/my-project

# Combine with other options
recipe-runner-rs build.yaml -C ../other-repo --dry-run
```

### `-R, --recipe-dir <DIR>`

Add a directory to the recipe search path. Can be specified multiple times to search across several directories.
Use this option to locate children referenced by [sub-recipe names](#sub-recipe-references).

```bash
# Single directory
recipe-runner-rs my-recipe --recipe-dir ./recipes

# Multiple directories (searched in order)
recipe-runner-rs my-recipe \
  --recipe-dir ./project-recipes \
  --recipe-dir ~/.config/recipes \
  --recipe-dir /opt/shared-recipes

# Short form
recipe-runner-rs my-recipe -R ./recipes -R ../shared

# Combine with list to discover recipes across directories
recipe-runner-rs list -R ./recipes -R /opt/shared-recipes
```

### `--no-default-search`

Find recipes, sub-recipes and agent definitions only in the directories given with `--recipe-dir` and
`--agent-dir`. Without the option the runner also looks in its default locations: the directories named by
`AMPLIHACK_PACKAGE_RECIPE_DIR`, `RECIPE_RUNNER_RECIPE_DIRS` and `AMPLIHACK_HOME`, the `amplifier-bundle/recipes`
and `.claude/recipes` directories under `$HOME/.amplihack`, the project-relative `amplifier-bundle`,
`src/amplihack` and `.claude` directories and, for sub-recipes, the directory of the top-level recipe and the
working directory and its ancestors up to the Git root.

With the option, a recipe named on the command line that is not in a `--recipe-dir` directory exits with code 3,
and a sub-recipe that is not in one fails its step. An agent step whose agent definition is not in an
`--agent-dir` directory fails before any agent starts, where without the option it runs without the definition
and logs a warning. `list --no-default-search` lists only the `--recipe-dir` directories. The option is accepted
before or after a subcommand.

```bash
recipe-runner-rs deploy --no-default-search -R ./recipes --agent-dir ./agents
```

### `--agent-dir <DIR>`

Add a directory to search for agent definitions before the default locations (`$HOME/.amplihack/.claude/agents`
and the project-relative `.claude/agents`, `amplifier-bundle/agents` and `src/amplihack` agent directories). Can be
specified multiple times. A relative path is taken from the current directory.

### `--env-allow <NAME>`

Pass only the named parent environment variables to agent and shell children. Can be specified multiple times.
Without the option every parent variable is passed on, as before. With it, a parent variable that is not named is
not passed on, whatever its value.

These are still present, because the runner or the recipe sets them rather than inheriting them:

- `HOME` and `PATH`, which fall back to `/root` and `/usr/local/bin:/usr/bin:/bin` when they are not named;
- `AMPLIHACK_SESSION_DEPTH`, `AMPLIHACK_MAX_DEPTH`, `AMPLIHACK_MAX_SESSIONS`, `AMPLIHACK_TREE_ID` and
  `AMPLIHACK_AGENT_BINARY`;
- on agent children, the [step context contract](step-context-contract.md) variables `AMPLIHACK_STEP_ID`, and,
  where the step declares them, `AMPLIHACK_STEP_CONTEXT` and `AMPLIHACK_STEP_EFFORT`. The runner inserts these
  after this filter runs, so the option is not exhaustive over an agent child's environment. The same three names
  are removed from the inherited environment on every child, agent and bash alike and whatever the option says,
  so a value from an outer run never reaches an inner one;
- on the command of a step's `after`, the [variables that tell it how the step ended](yaml-format.md#what-the-command-is-told);
- a step's own `env:` block and the `RECIPE_VAR_*` variables for shell steps.

`CLAUDECODE` is never passed, even if it is named. The runner's own settings read from its environment, such as
`AMPLIHACK_BASH`, `AMPLIHACK_AGENT_BINARY` and the rate-limit knobs, are read from the parent as usual; the option
restricts only what children receive.

```bash
recipe-runner-rs deploy.yaml --env-allow PATH --env-allow HOME --env-allow ANTHROPIC_API_KEY
```

### `--context-file <PATH>`

Load context from one UTF-8 JSON object at startup. The runner's command line
contains the path instead of the file's context values. This option is supported
on Unix builds advertising the exact `context_file_v1` capability. For a complete
example, see [Pass context through a file](howto/context-file.md).

Context sources merge by key in this order, with later sources winning:

1. Recipe defaults.
2. Context file.
3. `--set` pairs, regardless of where `--context-file` appears in the command.

Merging replaces the entire value for a key; it does not recursively merge objects.
Without `--context-file`, existing defaults and `--set` behavior are unchanged.

#### JSON values

The root must be exactly one object. An empty object (`{}`) and trailing whitespace
are valid. Additional JSON values after the object are invalid. Duplicate object
keys follow the existing JSON parser behavior: the last value wins.

Top-level string values use the same [smart parsing](#smart-context-value-parsing---set)
as `--set`. Native JSON values retain their types, and strings inside arrays or
objects remain strings.

| File member | Loaded value |
|-------------|--------------|
| `"task_description": "Fix the widget"` | String `Fix the widget` |
| `"is_critical_code": "true"` | Boolean `true` |
| `"count": "42"` | Number `42` |
| `"ratio": "0.75"` | Number `0.75` |
| `"optional": "null"` | Null |
| `"settings": "{\"enabled\":true}"` | Object `{"enabled":true}` |
| `"tags": "[\"web\",\"api\"]"` | Array `["web","api"]` |
| `"enabled": false` | Boolean `false` |
| `"replicas": 3` | Number `3` |
| `"threshold": 0.5` | Number `0.5` |
| `"missing": null` | Null |
| `"items": ["true", "42"]` | Array containing two strings |
| `"nested": {"count": "42"}` | Object whose `count` remains a string |

#### Opening and lifetime

On Unix, the runner opens the file read-only with `O_NOFOLLOW | O_NONBLOCK`,
checks metadata through the opened descriptor, and accepts only a regular file.
A final-component symbolic link is invalid; parent-directory symbolic links are
permitted. Directories, FIFOs and other special files are invalid. A FIFO cannot
block startup while waiting for a writer.

The file is read and parsed once during initialization, then closed before step
execution. Later changes have no effect on the running recipe. The runner never
deletes, writes, renames, changes permissions on, locks or watches the file. The
caller owns its creation and cleanup. There are no additional ownership,
permission-mode or size restrictions. Memory use grows with the file size;
concurrent writes during ingestion have no snapshot guarantee.

#### Errors and value exposure

All context-file failures exit with `BAD_ARGS` (code `4`). The diagnostic names
the supplied path and one controlled category:

```text
invalid context file '/run/example/context/context.json': invalid JSON
```

| Category | Meaning |
|----------|---------|
| `cannot open file` | Opening failed, including a missing or unreadable path or a final-component symbolic link |
| `cannot inspect file` | Descriptor metadata could not be read |
| `not a regular file` | The opened descriptor identifies a directory or other nonregular file |
| `cannot read file` | Reading the opened file failed |
| `invalid JSON` | Malformed JSON, invalid UTF-8 or additional JSON after the object |
| `expected JSON object` | The JSON root is an array, scalar or null |
| `unsupported platform` | The build does not implement secure context-file opening |

Diagnostics never include file contents, context values, parser excerpts or raw
operating-system errors. Loading, parsing and condition evaluation do not log
file-loaded values, including at trace level.

File context reaches bash and agent steps through the existing `RECIPE_VAR_*`
environment mirror and `{{placeholder}}` substitution. The loader adds no child
arguments carrying those values. Intentional recipe output and JSON results can
still contain context, and recipes can explicitly pass values to commands.
Rendered agent prompts stay off launcher and agent command lines under a
separate contract, [agent prompt transport](#agent-prompt-transport), which
builds advertise as `agent_prompt_file_v1`.

### `--set <KEY=VALUE>`

Override a context variable. Can be specified multiple times to set several variables. Values are automatically typed using smart parsing (see [Smart Context Value Parsing](#smart-context-value-parsing---set)).
`--set` overrides [file context](#--context-file-path) regardless of argument order.
For repeated `--set` keys, the last pair wins. Values supplied with `--set` remain
visible in the runner's command line.

```bash
# String value
recipe-runner-rs deploy.yaml --set environment=production

# Integer value (auto-detected)
recipe-runner-rs scale.yaml --set replicas=5

# Float value (auto-detected)
recipe-runner-rs tune.yaml --set ratio=0.75

# Boolean value (auto-detected)
recipe-runner-rs build.yaml --set verbose=true

# JSON value (auto-detected)
recipe-runner-rs config.yaml --set data='{"host": "localhost", "port": 8080}'

# Multiple overrides
recipe-runner-rs deploy.yaml \
  --set environment=production \
  --set replicas=3 \
  --set debug=false \
  --set version=2.1.0
```

### `--dry-run`

Parse and validate the recipe without executing any steps, `after` commands or `pre_step`, `post_step` and `on_error` hooks. Useful for checking recipe correctness before committing to a run.

```bash
recipe-runner-rs deploy.yaml --dry-run

# Combine with --set to validate context overrides
recipe-runner-rs deploy.yaml --dry-run --set environment=staging

# Combine with --progress to see what steps would run
recipe-runner-rs deploy.yaml --dry-run --progress
```

Each step appears once. A step with
[`return_to`](yaml-format.md#going-back-to-an-earlier-step-return_to) shows its
target and its condition, and the dry run does not return.

### `--no-auto-stage`

Disable automatic git staging of file changes made during recipe execution. This applies to every step, including a step that sets `auto_stage: true`.

```bash
recipe-runner-rs codegen.yaml --no-auto-stage

# Useful when you want to review changes before staging
recipe-runner-rs refactor.yaml --no-auto-stage -C /path/to/repo
```

### `--validate-only`

Parse and validate the recipe, print any warnings, then exit. Does not execute any steps. More thorough than `--dry-run` as it focuses on surfacing validation warnings.

JSON recipe files support UTF-8 text and escaped Unicode surrogate pairs. See
[JSON recipe input](#json-recipe-input) for decoding rules, limits and an example.

Validation covers a step's launch declarations as well as its structure: a
`context_mode` that is not `minimal` or sits on a step that is not an agent
step, and a `model:` or `effort:` written out in full whose trimmed shape could
never reach a launcher — a leading `-`, whitespace, a control or format
character, or more than 256 bytes. Each is a parse error naming the step, and
the command exits `2`.

For a recipe with `extends`, the targets of `return_to` are checked with the steps of
the base recipe, which is looked for in the directories given with `-R`. A recipe that
holds a `return_to` and whose base is not found there is an error too, as it is in a
run.

Two kinds of value are outside what this reports. A `model:` or `effort:`
holding a `{{…}}` [placeholder](#template-references) is **not** checked here:
its value exists only once the step has its context at run time. Neither is a
literal in a sub-recipe, because validation covers the recipe it was given and
does not walk the child graph (see
[Literal validation and failure timing](#literal-validation-and-failure-timing)).
A recipe can therefore validate and still fail a step on its launch values. See
[Model Override](yaml-format.md#model-override-model) and the
[Step context contract](step-context-contract.md#what-the-runner-validates).

Unknown step fields are listed once, in the same wording a normal run uses, and the command still exits `0` because they are warnings. A normal run reports the same unknown fields as parse-time warnings and keeps going (see [Unknown and retired step fields](yaml-format.md#unknown-and-retired-step-fields)). `--validate-only` doesn't repeat them as parse-time warnings.

```bash
recipe-runner-rs deploy.yaml --validate-only

# Validate a recipe in a specific directory
recipe-runner-rs my-recipe --validate-only -R ./recipes

# Validate with context overrides to check for missing variables
recipe-runner-rs deploy.yaml --validate-only --set environment=production
```

### `--explain`

Show the structure of a recipe without executing it. Displays the recipe name, version, and each step with its conditions, agents, and commands.

```bash
recipe-runner-rs deploy.yaml --explain

# Explain a recipe found via search path
recipe-runner-rs my-recipe --explain -R ./recipes
```

Example output:

```
Recipe: deploy
Version: 1.2.0

Steps:
  1. build
     Agent: builder
     Command: cargo build --release
  2. test
     Condition: when context.run_tests == true
     Agent: tester
     Command: cargo test
  3. deploy
     Agent: deployer
     Command: ./scripts/deploy.sh
```

### `--progress`

Print step progress events to stderr. Emits events when each step starts and completes, useful for monitoring long-running recipes.

```bash
recipe-runner-rs deploy.yaml --progress

# Capture progress separately from output
recipe-runner-rs deploy.yaml --progress 2>progress.log

# Combine with JSON output for machine-readable progress + results
recipe-runner-rs deploy.yaml --progress --output-format json
```

Example stderr output:

```
[step:start] build (1/3)
[step:complete] build (1/3) — ok
[step:start] test (2/3)
[step:complete] test (2/3) — ok
[step:start] deploy (3/3)
[step:complete] deploy (3/3) — ok
```

### `--include-tags <TAGS>`

Comma-separated list of tags. Only steps whose `when_tags` match at least one of the specified tags will run. All other steps are skipped.

```bash
# Run only steps tagged "frontend"
recipe-runner-rs build.yaml --include-tags frontend

# Run steps tagged "test" or "lint"
recipe-runner-rs ci.yaml --include-tags test,lint

# Combine with --explain to preview filtered steps
recipe-runner-rs ci.yaml --include-tags test --explain
```

### `--exclude-tags <TAGS>`

Comma-separated list of tags. Steps whose `when_tags` match any of the specified tags will be skipped.

```bash
# Skip slow integration tests
recipe-runner-rs ci.yaml --exclude-tags slow

# Skip multiple categories
recipe-runner-rs full-pipeline.yaml --exclude-tags slow,experimental,deprecated

# Include some, exclude others
recipe-runner-rs ci.yaml --include-tags test --exclude-tags slow
```

### `--audit-dir <DIR>`

Directory where JSONL audit log files are written. Each recipe run produces one audit log file.

By default a failure to create the log or write an entry is logged as a warning and the run continues. With `--require-audit` (which needs `--audit-dir`), a log that cannot be opened fails the run before any step runs, and an entry that cannot be written fails its step and stops the run.

Each line is a step record. Agent steps carry `agent_binary` and may carry `context_mode`, `model`, `effort` and `turns`; see [Step records](step-context-contract.md#step-records) for when each is written and when it is omitted.

```bash
# Write audit logs to a directory
recipe-runner-rs deploy.yaml --audit-dir ./audit-logs

# Combine with other options for a fully audited production run
recipe-runner-rs deploy.yaml \
  --audit-dir /var/log/recipe-runner \
  --set environment=production \
  --progress
```

### `--output-format <FORMAT>`

Control the output format. Available formats:

| Format | Description |
|--------|-------------|
| `text` | Human-readable output (default) |
| `json` | Machine-readable JSON output |

```bash
# Default text output
recipe-runner-rs deploy.yaml

# JSON output for scripting / CI pipelines
recipe-runner-rs deploy.yaml --output-format json

# Pipe JSON output to jq
recipe-runner-rs deploy.yaml --output-format json | jq '.step_results[] | select(.status == "failed")'

# JSON output with progress on stderr
recipe-runner-rs deploy.yaml --output-format json --progress 2>/dev/null
```

The `step_results` array holds the same step records that [`--audit-dir`](#--audit-dir-dir) writes as JSONL,
so an agent step carries `agent_binary` and may carry the optional `context_mode`, `model`, `effort` and `turns` keys described under
[Step records](step-context-contract.md#step-records). They are absent on steps they do not apply to, which
keeps every other step's object unchanged.

## JSON recipe input

Recipes accept JSON documents with the same fields, defaults and step-type
inference as the [YAML recipe format](yaml-format.md). No format option or
Unicode setting is required. Pass a JSON file by its explicit path.

The parser first attempts YAML decoding. Successful YAML decoding remains
authoritative, even when the input is also valid JSON. After YAML decoding fails,
the fallback validates the complete JSON document, converts surrogate-pair
escapes to UTF-8 and retries YAML decoding. Other escapes, scalar spellings and
duplicate entries remain unchanged. YAML's existing scalar conversion still
applies: for example, numeric `"version": 1` becomes the string `"1"` with either
Unicode spelling. The same recipe validation checks follow either decoding path.
Ignored fields also retain YAML's acceptance of numbers outside the range of a
64-bit floating-point value, such as `1e400`. JSON syntax, Unicode strings and
nesting limits remain checked throughout the document, including ignored fields.

### Unicode strings

JSON strings accept both UTF-8 characters and valid escaped surrogate pairs.
A surrogate pair consists of two `\uXXXX` escapes representing one character
above U+FFFF. Both spellings decode to exactly the same recipe text in
descriptions, prompts, top-level context and step context.

| JSON string | Decoded text |
|-------------|--------------|
| `"\uD834\uDD1E"` | The musical symbol U+1D11E. |
| `"𝄞"` | The same musical symbol U+1D11E. |
| `"\\uD834\\uDD1E"` | The literal text `\uD834\uDD1E`. |
| `"line one\nline two"` | Two lines separated by a newline. |
| `"say \"ready\""` | The text `say "ready"`. |

Strings are decoded once. Literal backslashes remain literal, adjacent
characters keep their order, and prompt text is preserved without Unicode
normalisation, stripping or replacement.

### Recipe example

Save the following document as `unicode-review.json`:

```json
{
  "name": "unicode-review",
  "description": "Preserve \uD834\uDD1E\uD800\uDF48 exactly.",
  "context": {
    "sample": "\uD834\uDD1E\uD800\uDF48"
  },
  "steps": [
    {
      "id": "review",
      "agent": "reviewer",
      "prompt": "Compare \uD834\uDD1E\uD800\uDF48 exactly.",
      "context": {
        "sample": "\uD834\uDD1E\uD800\uDF48"
      }
    }
  ]
}
```

The decoded description is `Preserve 𝄞𐍈 exactly.`, the prompt is
`Compare 𝄞𐍈 exactly.`, and both context values are `𝄞𐍈`. Writing those
characters directly in UTF-8 produces identical values.

```bash
recipe-runner-rs ./unicode-review.json --validate-only
```

The command reports that `unicode-review` is valid with one step and exits
with status `0`. Validation does not execute the agent step.

### Validation and limits

Lone, reversed, truncated or malformed surrogate escapes are rejected,
including those in ignored fields and nested values. The JSON fallback accepts
one complete document, rejects trailing content and retains deserialiser
nesting limits. Failed fallback decoding preserves the original YAML parse
diagnostic.

Input is limited to 1,000,000 source bytes, including whitespace and escape
sequences. Input exactly at the limit is eligible for parsing. Longer input is
rejected even if its decoded strings would be shorter. File parsing also checks
the file size before reading it.

Required fields, field types, duplicate-key rejections, unique step IDs and
sub-recipe reference checks apply to JSON input. YAML comments, aliases,
quoting and block text retain their existing behaviour.

### Library parsing and warnings

`recipe_runner_rs::parser::RecipeParser::parse` accepts a document string;
`parse_file` accepts a file path. Both return the same `Recipe` values for
equivalent escaped-pair and UTF-8 documents.

Unknown top-level fields produce validation warnings. Unknown step fields
and the retired `max_env_value_bytes` step field produce both parse-time and
validation warnings. The retired field retains its removal warning.

Diagnostic escaping and text length limits also apply to JSON documents.
Step-field warnings are capped at 100 per recipe, followed by a summary of
any remaining fields. Each distinct parse-time step-field warning is printed
once per process. The cap and per-process suppression apply to step fields;
unknown top-level fields are reported during validation. See
[field warnings](yaml-format.md#unknown-and-retired-step-fields).

[`--validate-only`](cli-reference.md#--validate-only) reports warnings once on
standard output without duplicating them on standard error. `--dry-run` retains
parse-time step-field warnings on standard error, subject to the existing logger
routing. Library callers can suppress parse-time step-field warnings with
`without_field_warnings()` and obtain validation warnings through
`validate_with_yaml(&recipe, Some(document))`, including for JSON documents.

## Sub-recipe references

The top-level `RECIPE` argument accepts a recipe file path, such as `./parent.yaml` or an absolute path.
A recipe step's `recipe:` field requires a canonical name: a non-empty string containing only ASCII
letters, digits, underscores and hyphens (`[A-Za-z0-9_-]+`). Use `recipe: child` to find `child.yaml`
in the recipe search directories. Omit the file extension.

| Reference | Result |
| --- | --- |
| `child`, `build-project`, `workflow_prep`, `Build2` | These are valid literal names. |
| `/opt/recipes/child.yaml`, `./child`, `team/child`, `team\child`, `../child` | Paths, separators and traversal are rejected. |
| `child.yaml`, `child.v2`, `.child` | Dots and file extensions are rejected. |
| `""`, `" child"`, `"child "`, `"child name"`, `"déploy"`, `"child@prod"` | Empty strings, whitespace, non-ASCII letters and other unsupported characters are rejected. |

Names are checked exactly as supplied, without trimming whitespace, removing extensions or normalising paths.
Configure the containing directory with `--recipe-dir`.

### Search-directory example

Save these files as `parent.yaml` and `recipes/child.yaml` beneath the current directory:

```yaml
# parent.yaml
name: parent
steps:
  - id: prepare
    type: bash
    command: "printf 'Parent started\n'"
  - id: run-child
    type: recipe
    recipe: child
```

```yaml
# recipes/child.yaml
name: child
steps:
  - id: report
    type: bash
    command: "printf 'Child executed\n'"
```

```bash
recipe-runner-rs ./parent.yaml --recipe-dir ./recipes --no-default-search --validate-only
# Exit status: 0. No steps execute.
recipe-runner-rs ./parent.yaml --recipe-dir ./recipes --no-default-search --no-auto-stage
# Exit status: 0. The parent runs prepare, then the child's report step.
```

Explicit search directories retain their configured order and take precedence over anchored and default
locations. `--no-default-search` restricts child lookup to the explicit directories. Anchored searches
remain tied to the top-level recipe location and working directory, with their existing symlink
containment checks. See [`--no-default-search`](#--no-default-search) for the default locations.

### Literal validation and failure timing

Parsing and execution preflight check every step whose explicit or inferred type is `recipe`.
A missing `recipe:` field, an empty name or an invalid literal fails before any step or step hook in
that recipe runs. Conditions, tag filters, parallel grouping, `continue_on_error` and `fatal` settings
do not bypass this check. Execution preflight also applies to recipes constructed programmatically.

Both `--validate-only` and normal execution return a non-zero status for an invalid literal. The diagnostic
identifies the offending step and reference, explains the canonical-name requirement and directs users
to `--recipe-dir`. For example, changing `run-child` above to `recipe: ./recipes/child.yaml` rejects the
parent before `prepare` executes. Restore `recipe: child` and supply `--recipe-dir ./recipes`.

Validation checks the recipe being loaded or executed. It does not eagerly find and parse the entire
sub-recipe graph or prove that a valid name exists on disk. A child's invalid literal fails before any
child steps run; earlier parent steps may already have completed when the child is loaded.

Text results, nested failure summaries and progress messages show control characters in recipe and step
identifiers as visible escapes, such as `\n`, `\r` and `\u{1b}`. JSON results and progress log events retain
the original identifiers after JSON decoding. Progress logs use one serialised JSON object per line.

### Template references

Supported expressions such as `{{child_name}}` and `{{deployment.recipe}}` defer the name check until
execution. Expressions use double braces around one or more ASCII letters, digits, underscores, dots
or hyphens, without spaces inside the braces. For example, replace the parent's `recipe: child` with
`recipe: "{{child_name}}"`, then run:

```bash
recipe-runner-rs ./parent.yaml --recipe-dir ./recipes --no-default-search --no-auto-stage \
  --set child_name=child
# Exit status: 0. The resolved name is child, and the child's report step runs.
```

The runner renders the reference once using the current parent context, including earlier step outputs,
before applying that step's child context overrides. It checks the complete rendered name against
`[A-Za-z0-9_-]+` before filesystem lookup. Missing variables and null values render as empty strings;
other non-string values retain the usual context rendering. Substituted text is not rendered again.
Empty results, remaining braces, paths and other invalid resolved names fail with a diagnostic identifying
the step and the resolved-name failure. Earlier parent steps may have executed before this value is known.
Because a rendered name can carry context values, diagnostics for a reference that contains an expression omit
the resolved name and the nested parse and `extends` errors. Diagnostics for a fixed reference name the
sub-recipe and include those errors.

Static validation accepts any reference containing a supported expression, including
`"recipes/{{child_name}}.yaml"`; that example fails after rendering because the result contains a separator
and a dot. Malformed template-like text without a supported expression, such as `"{{ child_name }}"`,
receives ordinary literal validation and fails before execution. Successful static validation of a template
does not establish that its resolved name is valid or that a matching child exists.

## Agent prompt transport

Agent steps keep the rendered task and the system prompt off the launcher's and
the agent's command line, whatever their size. Unix builds advertise this as the
capability `agent_prompt_file_v1`.

| Provider | Command line | System prompt | Task |
|----------|--------------|---------------|------|
| `claude`, `launch`, `RustyClawd` | `--system-prompt-file <file> -p` | In `<file>` | On stdin, then EOF |
| `copilot` | `--add-dir <file directory> -p "Read and follow the complete instructions in the file <file>. Its contents are the task prompt."` | In `<file>` | In `<file>`, after `# Task instructions` |
| `codex` | `exec --output-last-message <file> -` | On stdin | On stdin |

The system prompt is the agent definition named by the step's `agent:` field,
followed by the runner's instruction not to start another workflow. The task is
the rendered `prompt:` followed by the instruction to proceed without asking
questions.

### Claude-family CLIs

`--system-prompt-file` replaces the CLI's default system prompt, as
`--system-prompt <text>` did in earlier releases. Recipe agent definitions
therefore replace Claude Code's default prompt rather than add to it. The task
remains the user turn: `-p` takes no argument, so the CLI reads the prompt from
stdin, and hooks that read the user prompt see the task. Whatever follows `-p`
is another flag (`--add-dir`, `--model`) or nothing, so a wrapper such as
`amplihack claude` passes the bare `-p` through and the CLI inherits the
wrapper's stdin.

Earlier releases sent prompts of 32 KiB or more (task plus system prompt) with
`--append-system-prompt-file`, which appends to the default system prompt, and
put the first 8 KiB of the task on the command line. Those prompts now also
replace the default system prompt.

The agent's exit status decides the step. The runner writes the task to stdin
and closes it, but it cannot confirm that the agent read the task: a pipe
accepts up to its capacity (64 KiB by default on Linux) whether or not anyone
reads from it, and a shorter write fails only if the agent has already closed
stdin when the write runs, which depends on scheduling. If an agent exits with
status zero before the whole task was written, the runner logs a warning naming
the I/O error kind (usually `BrokenPipe`) and keeps the agent's result. A failed
agent is reported by its exit status and stderr as before.

### Copilot

Copilot receives no system-prompt file and no prompt on stdin in this mode. Its
only prompt argument is the fixed request above; the file holds the system
prompt and the task. The task arrives only if the model calls its file-reading
tool on that path, which the `--add-dir` grant permits. The runner cannot
confirm that the file was read: a Copilot step that ignores the request can
still exit zero, and its output is then not an answer to the task. Earlier
releases put Copilot prompts under 32 KiB directly on the command line, where
delivery did not depend on the model.

The request is amplihack's own pointer sentence (`FILE_REFERENCE_TEMPLATE` in
amplihack-rs `crates/amplihack-utils/src/prompt_delivery.rs`). `amplihack
copilot` passes a `-p` value that starts with its `FILE_REFERENCE_PREFIX`
through unchanged; any other value it writes into a second private file and
points Copilot at that, which would leave the task two file reads away. Because
the value passes through unchanged, amplihack 1.2.158 and later do not append a
run's operator guidance to it; when a run has guidance they print "operator
guidance not added". They do the same for Claude-family steps, whose task
arrives on stdin rather than on the wrapper's command line.

The automated tests use a stub that reads the file itself, so they show what
the runner sends, not what a model does with it.
`tests/qa/real-agent-prompt-transport.sh` runs a step against the real
`amplihack claude` and `amplihack copilot` wrappers and checks that a random
token present only in the task, and another present only in the agent
definition, come back in the reply. For Copilot it also checks that no command
line named a second pointer file of amplihack's own. It needs authenticated CLIs
and uses model tokens, so it is opt-in and CI does not run it.

### Files and cleanup

The file is `agent-system-prompt.md`, mode `0600`, in a mode `0700` directory
under `TMPDIR`. Each attempt writes it before the agent starts. The runner
removes it when the step returns, whether the agent succeeds, fails, times out
or is cancelled. While a Claude-family, Copilot or Codex step runs, the runner
handles SIGINT and SIGTERM: it stops the agent wrapper, removes the file and
stops the recipe with a cancellation error. A runner killed with SIGKILL cannot
remove the directory.

## Failed Bash Stdout

When a bash command finishes with a nonzero status and nonempty stdout, the CLI retains every captured stdout
byte in a separate file. Whitespace, trailing newlines, NUL bytes and invalid UTF-8 are preserved without
trimming or truncation. Empty failed stdout and successful commands create no failed-stdout artifact.
Successful stdout keeps its existing decoding and trimming behaviour.

The stderr of a failed bash step is in the step's error. The warning for a failed
[`after`](yaml-format.md#a-command-after-a-step-after) command withholds what the command printed, so its nonempty
stderr is retained too, in a file of its own. Storage, privacy and path representation are the same for both streams.

### Storage and lifetime

| Configuration | Artifact location |
| --- | --- |
| `--log-dir /absolute/directory` | The specified directory |
| `--log-dir ./failure-logs` | `failure-logs` beneath the CLI's current working directory |
| No `--log-dir` | The operating system's ordinary temporary directory, honouring `TMPDIR` on Unix |

Each failure creates a unique `amplihack-failed-bash-stdout-*.log` file exclusively. The stderr of a failed
`after` command is in `amplihack-failed-bash-stderr-*.log`. Existing files, symlinks
and their targets are not overwritten. On Unix, the file is private from creation and has mode 0600
(owner read/write). Newly created configured directories have mode 0700; existing directory permissions
are preserved. Choose a directory whose parent directories you trust.

Artifacts remain readable after the adapter returns and the CLI terminates normally. They are plaintext
and can contain sensitive command output. The runner does not delete them automatically: remove individual
artifacts after inspection. Temporary-directory cleanup by the operating system can remove them, and
survival of power loss is not guaranteed. Use `--log-dir` when temporary-directory cleanup is unsuitable.

### Diagnostics and failure semantics

After execution, `--output-format json` adds an optional top-level `diagnostic_artifacts` array. Each record
identifies the `step_id` and either an absolute artifact path or a retention problem. Serial, parallel
and nested failures accumulate in this array, including failures allowed to continue. A failing
[`after`](yaml-format.md#a-command-after-a-step-after) adds a record for each stream it wrote to, stdout first,
under the id of its step, which can be of any type; when the bash command of that step failed too, its record
comes first. A record about stderr has `"stream": "stderr"`; a record without `stream` is about stdout. A file
left by a failing hook is not listed. Runs without such diagnostics omit the field. The retained bodies never
enter the JSON result.

A retained artifact has one of two lossless path representations:

```json
{"step_id": "diagnostic", "path": "/absolute/failure-logs/amplihack-failed-bash-stdout-example.log"}
```

UTF-8 paths use `path`, a normal JSON string. Unix paths containing invalid UTF-8 use `path_bytes`,
an array of integers representing **every original path byte**, and omit `path`. For example,
`{"step_id": "diagnostic", "path_bytes": [47, 116, 109, 112, 47, 255]}` names `/tmp/` followed by byte FF.

Default text mode prints `Failed bash stdout retained at ` and a quoted absolute path to **stdout** after
the ordinary recipe result. For the stderr of an `after` command, `stderr` replaces `stdout` in this text and in
the text about a retention problem below. UTF-8 paths are JSON strings with escaped controls. Non-UTF-8 paths use `b"`
followed by one `\xHH` escape for every original byte and a closing `"`. Decode these references before
opening the file; quotes and escape sequences are not filename characters. Never evaluate a reference
as a shell command.

The command remains failed. Its original `Command failed (exit N)` context, stderr decoding and trimming,
error chain, failed step error/output and classification remain unchanged. A command exiting 7 still
produces a failed step and CLI exit 1. The diagnostic adds no runner stderr line, so it cannot displace
prior stderr evidence. Diagnostics stay outside recipe context, shell exports and nested-step output.

If creation, writing, flushing or persistence fails, the record instead has a `retention_error` string
identifying the attempted directory and no artifact path. The directory uses the same lossless quoting
as text references. Text mode prints `Failed to retain bash stdout: ` with quoted details to stdout. The original
command failure remains unchanged. The CLI neither reports an incomplete artifact as complete nor falls
back from an unusable configured directory to temporary storage. Closed or unwritable stderr does not
prevent retention metadata from reaching JSON/stdout.

### Example: both output streams and a nonzero exit

This recipe requires only bash and writes distinct diagnostic markers:

```yaml
# failed-output.yaml
name: failed-output
steps:
  - id: diagnostic
    type: bash
    command: |
      printf 'build details on stdout\n'
      printf 'build failed on stderr\n' >&2
      exit 7
```

Run it from the directory containing `failed-output.yaml`:

```bash
recipe-runner-rs ./failed-output.yaml --no-default-search --no-update-check \
  --no-auto-stage --log-dir ./failure-logs --output-format json \
  >failure-result.json 2>failure-diagnostics.log
status=$?
printf 'CLI exit: %s\n' "$status"
# Output: CLI exit: 1
```

`failure-result.json` reports `success: false`, step status `failed`, an empty step `output`, and an error
containing `Command failed (exit 7): build failed on stderr`. Its `diagnostic_artifacts` record points to a
private file beneath `failure-logs`. That file contains exactly `build details on stdout` followed by one
newline. `failure-diagnostics.log` keeps the original failure diagnostic. Omitting `--log-dir` retains the
same bytes in the ordinary temporary directory and reports that absolute path instead.

This Python 3 example reads either JSON path representation and copies the artifact bytes to stdout on Unix:

```bash
python3 - <<'PY'
import json
import sys

with open("failure-result.json", encoding="utf-8") as result_file:
    result = json.load(result_file)
record = result["diagnostic_artifacts"][0]
if "retention_error" in record:
    raise SystemExit(record["retention_error"])
path = record["path"] if "path" in record else bytes(record["path_bytes"])
with open(path, "rb") as artifact:
    sys.stdout.buffer.write(artifact.read())
PY
# Output: build details on stdout
```

The decoder preserves invalid UTF-8 in paths, and binary reads preserve NUL bytes, invalid UTF-8 and
trailing whitespace in retained output.

## Exit Codes

| Code | Meaning | Description |
|------|---------|-------------|
| `0` | Success | Recipe completed successfully; all steps passed |
| `1` | Failure | Recipe failed; at least one step failed during execution |
| `2` | Parse/validation error | Invalid YAML syntax, missing required fields, or other parse errors. Unknown step fields are warnings, not errors. |
| `4` | Invalid arguments (`BAD_ARGS`) | Invalid context file, unsupported context-file platform, or invalid CLI configuration |

```bash
# Check exit code in scripts
recipe-runner-rs deploy.yaml
if [ $? -eq 0 ]; then
  echo "Deploy succeeded"
elif [ $? -eq 1 ]; then
  echo "Deploy failed — check step output"
elif [ $? -eq 2 ]; then
  echo "Recipe is invalid — check YAML syntax"
fi

# Use && / || for simple chaining
recipe-runner-rs build.yaml && recipe-runner-rs deploy.yaml

# Validate before running
recipe-runner-rs deploy.yaml --validate-only && recipe-runner-rs deploy.yaml
```

## Smart Context Value Parsing (`--set`)

When using `--set KEY=VALUE`, or loading a top-level string from
[`--context-file`](#--context-file-path), the runner determines the value type
by attempting each parse strategy in order:

| Priority | Type | Detection | Example |
|----------|------|-----------|---------|
| 1 | JSON | Any valid JSON value except a JSON string, including objects, arrays, booleans, numbers and `null` | `--set data='{"key": "val"}'` |
| 2 | Boolean | Literal `True` or `False` (lowercase forms parse as JSON) | `--set verbose=True` |
| 3 | Integer | Digits only (with optional sign) | `--set count=5` |
| 4 | Float | Numeric with decimal point | `--set ratio=0.5` |
| 5 | String | Everything else (fallback) | `--set name=hello` |

```bash
# JSON — parsed as a structured object
recipe-runner-rs setup.yaml --set config='{"host": "localhost", "port": 8080}'
recipe-runner-rs setup.yaml --set tags='["web", "api"]'

# Boolean — parsed as bool
recipe-runner-rs build.yaml --set release=true
recipe-runner-rs build.yaml --set skip_tests=false

# Integer — parsed as i64
recipe-runner-rs scale.yaml --set workers=8
recipe-runner-rs scale.yaml --set retries=0

# Float — parsed as f64
recipe-runner-rs tune.yaml --set threshold=0.95
recipe-runner-rs tune.yaml --set learning_rate=0.001

# String — fallback for everything else
recipe-runner-rs deploy.yaml --set branch=main
recipe-runner-rs deploy.yaml --set message="deploy to production"
```

## Environment Variables

### `RECIPE_RUNNER_RECIPE_DIRS`

Additional recipe search directories, separated by colons. These directories are searched in addition to any specified via `--recipe-dir`, except with `--no-default-search`, which leaves them out.

```bash
# Set via environment
export RECIPE_RUNNER_RECIPE_DIRS="/opt/recipes:/home/user/.config/recipes"
recipe-runner-rs my-recipe

# Inline for a single invocation
RECIPE_RUNNER_RECIPE_DIRS=./recipes recipe-runner-rs list

# Combine with --recipe-dir (both are searched)
export RECIPE_RUNNER_RECIPE_DIRS="/opt/shared-recipes"
recipe-runner-rs my-recipe --recipe-dir ./local-recipes
```

### `AMPLIHACK_BASH`

Overrides the interpreter used to run **bash steps**. Must be an **absolute
path** to an executable file.

Bash steps do not hardcode `/bin/bash`. The runner resolves one interpreter in
the parent process and uses that same absolute path for every bash step, with or
without a `timeout` wrapper. Every bash step runs from a private temporary script
file (`<bash> <script-file>`); no step passes its source with `-c`.

#### What it covers

| Runs under the resolved interpreter | Does not |
|---|---|
| Every step with a `command:` field (`type: bash`) | Agent steps — they spawn the agent binary directly (`AMPLIHACK_AGENT_BINARY` selects that one) |
| Every [lifecycle hook](yaml-format.md#recipehooks) — `hooks.pre_step`, `hooks.post_step`, `hooks.on_error` — which the runner executes as bash steps with a fixed 30-second timeout, and every step's [`after`](yaml-format.md#a-command-after-a-step-after) | Sub-recipe (`type: recipe`) steps, which run in-process |

#### Resolution order

| # | Rule | Condition | Result |
|---|---|---|---|
| 1 | `AMPLIHACK_BASH` | Set and non-empty | That path, after validation. **Invalid values abort the step — they never fall through to rule 2.** A value that is set but not valid UTF-8 is rejected the same way; only an *unset* variable reaches rule 2. |
| 2 | `PATH` | Any absolute `PATH` entry contains an executable `bash` | The **first** match, in `PATH` order. |
| 3 | Last resort | Nothing above matched | `/bin/bash` |

An empty `AMPLIHACK_BASH` (`AMPLIHACK_BASH=`) is treated as unset and falls
through to rule 2. There is no trimming: a whitespace-only value is a path, and
it fails loudly like any other bad one. A value containing bytes that are not
valid UTF-8 is *not* treated as unset — you named an interpreter, so running a
different one silently is the one outcome rule 1 exists to prevent.

Non-absolute and empty `PATH` entries are skipped during the rule-2 scan. An
empty entry means "current directory" to POSIX, and the current directory of a
bash step is the recipe's `working_dir` — recipe-controlled data has no business
selecting an interpreter.

Rule 2 honours `PATH` order exactly. There is no version detection: if an older
`bash` comes first on your `PATH`, it wins, because `PATH` order is your stated
preference. Use `AMPLIHACK_BASH` when you want a specific build regardless of
`PATH`.

Resolution reads the **parent** process environment only. A step's `env:` block
or a `RECIPE_VAR_*` value named `AMPLIHACK_BASH` is merged into the *child*
environment and cannot change which interpreter the runner picks.

#### Invalid values fail loudly

A set-but-unusable `AMPLIHACK_BASH` is a hard error. The runner does **not**
silently fall back to `PATH` or `/bin/bash`, because a step that quietly runs
under a different interpreter than the operator asked for is worse than a step
that refuses to run.

One message covers all three rejections:

```text
AMPLIHACK_BASH is set to "<path>" but <reason>. Unset AMPLIHACK_BASH to resolve
bash from PATH, or point it at an absolute path to an executable bash.
```

`<reason>` is one of a fixed set of strings:

| Reason | Triggered by | Example value |
|---|---|---|
| is not valid UTF-8 | bytes that are not decodable as UTF-8 | a path pasted from a mis-encoded locale |
| not an absolute path | anything without a leading `/` | `bash`, `./bash`, `~/bin/bash` |
| not a regular file | missing paths, dangling symlinks, directories | `/nonexistent/bash`, `/opt/bash/` |
| not accessible (permission denied) | present, but some directory on the path cannot be traversed | `/root/bin/bash` as a non-root user |
| not executable | present and a regular file, but no execute bit set | `/opt/bin/bash` at mode `0644` |

The permission-denied case is called out separately on purpose: an executable
bash under an unreadable parent directory *exists*, and reporting it as missing
would send you looking for a file that is already there.

Two properties of that message are worth knowing before you paste it into a bug
report:

- It echoes **your `AMPLIHACK_BASH` value and nothing else**. It never contains
  `PATH`, the directories searched, or the candidates tried — `PATH` routinely
  leaks project, customer, and username identifiers through directory names.
- Symlinks are followed when validating, so `/bin/bash` pointing at
  `/usr/bin/bash` is accepted. The path you supplied is the path that gets
  executed; it is never rewritten to its symlink target.

The absolute-path requirement is not style. In a `timeout`-wrapped step the
interpreter is passed as an *argument* to `timeout`, so a value beginning with
`-` would be swallowed by `timeout`'s option parser instead of being treated as
the command. Requiring a leading `/` makes that unrepresentable.

Conversely, shell metacharacters in the value are inert and are **not** rejected.
There is no shell between the resolved path and `exec`, so `;`, spaces, `$(…)`
and newlines are ordinary filename bytes. `AMPLIHACK_BASH=/tmp/x;evil` names a
file literally called `x;evil`.

#### Resolution is logged

Each bash step logs the interpreter it resolved and which rule chose it, at
`info`. Resolution is per step and uncached, so a recipe with N bash steps emits
N lines.

The binary initialises `env_logger` with no default filter, so **nothing below
`error` is shown until you set `RUST_LOG`**:

```console
$ RUST_LOG=info recipe-runner-rs build
[2026-09-22T17:04:11Z INFO  recipe_runner_rs::adapters::cli_subprocess] bash interpreter: /opt/homebrew/bin/bash (source: PATH)
```

The message body — the part after `env_logger`'s timestamp/level/target prefix —
takes one of three shapes:

```text
bash interpreter: /usr/local/bin/bash (source: AMPLIHACK_BASH)
bash interpreter: /opt/homebrew/bin/bash (source: PATH)
bash interpreter: /bin/bash (source: default)
```

Like the error text, the log line carries the resolved path and the rule tag
only. It never prints `PATH` or the candidates that were tried.

#### It propagates to child processes

`AMPLIHACK_BASH` matches the protected `AMPLIHACK_` prefix, so it is never
dropped by [env-budget trimming](env-budget.md) and is inherited by every
subprocess the runner spawns — bash steps and agent steps alike. A bash step or
an agent that goes on to invoke `recipe-runner-rs` itself therefore sees the
same pin. Exporting it once covers a whole tree of runs, not just one process.

#### Examples

```bash
# Pin the exact interpreter, ignoring PATH entirely.
AMPLIHACK_BASH=/opt/homebrew/bin/bash recipe-runner-rs build

# Restore the pre-resolution behaviour (always /bin/bash) for one run.
AMPLIHACK_BASH=/bin/bash recipe-runner-rs build

# Pin it for a whole session, including nested sub-recipes.
export AMPLIHACK_BASH=/usr/local/bin/bash
recipe-runner-rs deploy.yaml --set environment=production

# Confirm which bash a recipe will use, without running it.
command -v bash          # what rule 2 would pick
bash --version | head -1
```

On macOS, `/bin/bash` is bash 3.2 and lacks `mapfile`, `declare -A`, and `${x@Q}`.
A recipe that uses bash 4+ syntax works as long as a newer `bash` is on `PATH`
ahead of `/bin/bash` (Homebrew installs one), or `AMPLIHACK_BASH` names it.

> **Behaviour note.** Earlier versions always ran `/bin/bash`. Bash steps now
> prefer the first `bash` on `PATH`. Set `AMPLIHACK_BASH=/bin/bash` to get the
> old behaviour back exactly.

See [Bash interpreter resolution](architecture.md#bash-interpreter-resolution)
for why the parent process resolves the path instead of letting `execvp` search
for it.

### Rate-Limit Retry Knobs

Agent steps automatically retry on transient provider rate limits with bounded
exponential backoff. Tune the behavior with these variables (see
[Rate-Limit Handling](rate-limit-handling.md) for full details). An entry that a
[stand-in](yaml-format.md#stand-ins-for-a-step-stand_ins) can follow is not retried:

| Variable | Default | Description |
|---|---|---|
| `AMPLIHACK_RATELIMIT_MAX_RETRIES` | `5` | Max retries after the initial attempt. |
| `AMPLIHACK_RATELIMIT_BASE_DELAY_SECS` | `60` | Base backoff window; `0` = instant. |
| `AMPLIHACK_RATELIMIT_MAX_DELAY_SECS` | `600` | Cap on any single backoff delay. |
| `AMPLIHACK_RATELIMIT_FALLBACK_AUTO_MODEL` | _unset_ | Force `--model auto` on the final Claude/Copilot retry; excludes Codex. |
| `AMPLIHACK_LAUNCHER_BINARY` | `amplihack` | Launcher override. `--launcher <PATH>` takes precedence. |

Each attempt receives its own step timeout. Backoff and repeated attempts
increase total duration, and retries may repeat side effects. Codex retains
its explicit model or native selection on every attempt.

## Usage Examples

### Basic Usage

```bash
# Run a recipe by file path
recipe-runner-rs ./recipes/build.yaml

# Run a recipe by name (searched in recipe directories)
recipe-runner-rs build

# List all discoverable recipes
recipe-runner-rs list
```

### CI/CD Pipeline

```bash
# Validate, then run with JSON output and auditing
recipe-runner-rs deploy.yaml --validate-only \
  && recipe-runner-rs deploy.yaml \
    --set environment=production \
    --set version="$(git describe --tags)" \
    --output-format json \
    --audit-dir /var/log/deploys \
    --progress
```

### Development Workflow

```bash
# Preview what a recipe will do
recipe-runner-rs refactor.yaml --explain

# Dry-run with overrides to test logic
recipe-runner-rs refactor.yaml --dry-run \
  --set target_module=auth \
  --set aggressive=true

# Run without auto-staging to review changes manually
recipe-runner-rs refactor.yaml \
  --set target_module=auth \
  --no-auto-stage
```

### Selective Step Execution

```bash
# Run only unit tests
recipe-runner-rs ci.yaml --include-tags unit

# Run everything except slow tests
recipe-runner-rs ci.yaml --exclude-tags slow,integration

# Explain which steps match the filter
recipe-runner-rs ci.yaml --include-tags unit --explain
```

### Multi-Directory Recipe Management

```bash
# Search across project, team, and global recipes
recipe-runner-rs list \
  -R ./recipes \
  -R ~/team-recipes \
  -R /opt/global-recipes

# Or use the environment variable
export RECIPE_RUNNER_RECIPE_DIRS="./recipes:~/team-recipes:/opt/global-recipes"
recipe-runner-rs list
```

### Scripting and Automation

```bash
# Capture JSON output for downstream processing
output=$(recipe-runner-rs analyze.yaml --output-format json)
echo "$output" | jq '.summary'

# Run with full observability
recipe-runner-rs deploy.yaml \
  --output-format json \
  --progress \
  --audit-dir ./audit \
  --set environment=production \
  2>progress.log \
  1>result.json
```

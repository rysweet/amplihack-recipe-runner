# Step fields of the recipe runner: the design after its review

This page is the reviewed design of the step fields.

## Purpose

A caller of the runner sometimes keeps programs of its own around a recipe: a second runner for one step, a service that starts a paused run again from its first step, a script after a step. The fields below move that work into the recipe, so that the step stays an ordinary step with its record, its model, its handling of limits and its recovery.

Every field is optional. A recipe that uses none loads and runs as before, with the same arguments and environment for its agents and the same order of its hooks. Each change has a test for that.

## The fields

| Field (on a step) | Meaning | State |
| --- | --- | --- |
| `agent_binary` | The program that runs an agent step. Absent or empty: the program of the run. On a `type: recipe` step: the program of the child run. | released |
| `stand_ins` | Ordered list of maps with optional `agent_binary`, `model`, `effort`. An entry takes the step only after a launch that was turned away. | released, corrections below |
| `return_to` | `{step, when}`: after this step, if `when` holds, the run goes on from the named earlier step of the same recipe. | built |
| `after` | A shell command that runs after the step, and is told how it ended. | built |
| `env`, rendered | The values of `env` are rendered against the context. Names keep the `AMPLIHACK_` prefix. | only on a named need |

Not built, and why:

- **A launcher for one step.** The launcher of the run receives the program as its first argument and the step in `AMPLIHACK_STEP_ID`, so one launcher can already choose by step.
- **Folders in front of `PATH`.** The runner starts the launcher by name on the child's `PATH`, and the launcher arranges the `PATH` of the session, so the runner cannot promise which program a folder supplies. A caller passes the folder in an `AMPLIHACK_` variable and its launcher applies it.
- **Other names in `env`.** A list of the names that hold a sign-in cannot be complete. A launcher can set any variable without writing it in a recipe.
- **A command before a step.** It equals a bash step placed before the step.
- **A resume at the step that waited.** The runner has no notion of a pause: a caller's pause is a bash step that fails with a status of its own, and most steps have no record from which they could be restored. `return_to` removes the restarts that follow an answer, and `recovery.replay: reuse` restores completed steps after a usage limit, with their inputs compared.

## The order of a step

The order that exists today stays. The new parts are inside the step.

1. Recovery. A step that is restored from its record runs nothing below.
2. The recipe's `pre_step`.
3. Inside the step:
   1. the condition; a skipped step runs nothing more inside;
   2. `agent_binary`, `model`, `effort`, `stand_ins` and `env` are rendered and checked; a bad value fails the step before anything starts, and the message names the field and never the value;
   3. the launch: entry 0 is the step itself and entry n its nth stand-in;
   4. the output is stored in the context; for a step with stand-ins `<output>_answered_by` names the entry that answered;
   5. `after`.
4. The recipe's `post_step` or `on_error`.
5. `return_to` is read.

## `stand_ins`: corrections to the released form

- **Every limit message counts.** The weekly, five-hour, model and spend limit sentences of Claude and the usage limit sentence of Codex are read as limits. A step with stand-ins switches the launcher's wait off for each entry that another can follow, so a sentence that is not recognised fails the step where the same step without stand-ins would have waited.
- **One status from the launcher.** The launcher has one documented exit status, `83`, that together with a line on standard error means "this launch was turned away": by a limit, or because the turn never began (the program is missing, the sign-in was rejected). The runner reads that report first. The phrases serve only a launcher that does not report, since two lists in two repositories drift apart.
- **No inheritance across programs.** An entry that names another program than the step's inherits neither `model` nor `effort`: no value means that program's default. An entry for the same program inherits both, as now.
- **No short retries before a stand-in.** An entry that another can follow goes on at the first rate limit. The last entry retries as a step without stand-ins does.
- **A reported limit is cleared** before the next entry starts, so that a stand-in's ordinary failure is not recorded as a run stopped by a limit.
- **A rate limit is read narrowly for every program**: a `429` in ordinary output is no rate limit. For the programs other than Codex the phrases `rate limit` and `too many requests` are still searched for in the whole output of a failed step, when the launcher does not report a turned-away launch.
- **Documented:** each entry has the step's whole `timeout`; a stand-in starts with the same prompt on a work tree that the failed turn may have changed; everything the agent starts inherits the switched-off wait.

## `return_to`

- The target is an earlier step of the same recipe, outside any parallel group. A later or unknown step is refused when the recipe loads.
- The field may stand on a `type: recipe` step. `when` then reads what the child exported, so a child that decides on a restart ends normally and says so in its output. This is how a decision taken inside a child reaches a return in the parent.
- **Outputs.** At a return the outputs of every step from the target up to the returning step become null, with what a child recipe exported. The returning step keeps its output, so the earlier steps can read why the run came back. When the returning step is a recipe step and starts again, what it kept gives way to the defaults of its child, as the names that became null do. A child that writes its decision only when it wants a return would otherwise return for ever.
- **The pass.** The context holds the number of the pass. A recipe that wants a bound writes it in `when`. The runner adds no bound of its own: every step of every pass counts towards `recursion.max_total_steps`, which ends a loop that does not stop, and a recipe with returns sets that value.
- **Recovery.** A return drops the stored records and checkpoint entries from the target on. The store holds the latest pass and its number, and a resume in a later pass keeps what that pass had finished. The log and the step results keep the earlier passes.
- A return starts no new attempt: recipes and tools are those of the running attempt.

## `after`

- Runs after the step succeeded, failed or timed out. It gets the step id, the outcome, the exit status, for an agent step the program and model that answered, and the path of a file with the output.
- It runs under the step's `timeout`. No new number is added.
- A failing `after` is reported as a failing hook is today, and does not change the result of the step.
- It does not run when the run is stopped or killed, and not for a step that recovery restored.

## `env`, rendered

- Built only when a caller names its need. The values are rendered; the names keep the prefix.
- This changes one documented sentence ("Values are not rendered"), so a value that holds `{{` today would change. It needs the maintainer's word and a line in the release note.
- A value that differs at each attempt makes the step run again at a replay, since a changed input is a reason to run a step again.

## Order of building

1. The corrections to `stand_ins` and the narrow reading of a rate limit, in one release. A caller moves its pin to that release.
2. The launcher's exit status for a turned-away launch.
3. `return_to`.
4. `after`.
5. Rendered `env` values, on a named need.

Each is one pull request with its failing tests first.

#!/usr/bin/env bash
# Run a recipe whose first reviewer meets a limit, with a small stand-in launcher
# in place of amplihack. It writes down the program, model, effort, usage wait and
# overflow setting of each launch. Requires bash, diff, grep and mktemp.
set -euo pipefail
: "${RECIPE_RUNNER_QA_BINARY:?set RECIPE_RUNNER_QA_BINARY to the candidate recipe-runner-rs binary}"
runner=$(realpath "$RECIPE_RUNNER_QA_BINARY")
fixture=$(mktemp -d "${TMPDIR:-/tmp}/recipe-runner-step-program-qa.XXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
mkdir "$fixture/bin" "$fixture/tmp" "$fixture/work"

cat > "$fixture/bin/amplihack" <<'LAUNCHER'
#!/usr/bin/env bash
cat > /dev/null
program=$1 model=none final= previous=
for argument in "$@"; do
    [[ "$previous" == --model ]] && model=$argument
    [[ "$previous" == --output-last-message ]] && final=$argument
    previous=$argument
done
echo "$program model=$model effort=${AMPLIHACK_STEP_EFFORT-none}" \
    "wait=${AMPLIHACK_USAGE_LIMIT_WAIT-usual}" \
    "overflow=${AMPLIHACK_OVERFLOW_HARNESSES-usual}" >> "$QA_CALLS"
if [[ "$AMPLIHACK_STEP_ID" == review && "$program" == "$QA_LIMITED" ]]; then
    echo "$QA_LIMIT" >&2
    exit 1
fi
if [[ -n "$final" ]]; then exec > "$final"; fi
printf 'answer of %s' "$program"
LAUNCHER
chmod +x "$fixture/bin/amplihack"

cat > "$fixture/work/recipe.yaml" <<'RECIPE'
name: step-program-qa
context: {helper: gemini, others: ""}
steps:
  - {id: plain, type: agent, prompt: hi}
  - {id: named, type: agent, prompt: hi, agent_binary: "{{helper}}"}
  - {id: review, type: agent, prompt: hi, model: opus, effort: high, output: verdict, stand_ins: "{{others}}"}
  - {id: read, command: "echo {{verdict_answered_by}}"}
RECIPE

# run <limited program> <text of its failure> <options of the runner>
run() {
    local limited=$1 limit=$2
    shift 2
    : > "$fixture/calls"
    env -i HOME="$fixture" PATH="$fixture/bin:/usr/bin:/bin" TMPDIR="$fixture/tmp" \
        RECIPE_RUNNER_NO_UPDATE_CHECK=1 QA_CALLS="$fixture/calls" \
        QA_LIMITED="$limited" QA_LIMIT="$limit" \
        AMPLIHACK_RATELIMIT_MAX_RETRIES=2 AMPLIHACK_RATELIMIT_BASE_DELAY_SECS=0 \
        "$runner" "$fixture/work/recipe.yaml" -C "$fixture/work" --no-auto-stage \
        --output-format json "$@" < /dev/null > "$fixture/result.json" 2> "$fixture/stderr"
}

# The entry for another program has neither the model nor the effort of the step.
run claude "You've hit your weekly limit" --set 'others=[{"agent_binary": "copilot"}]'
cat "$fixture/calls"
diff "$fixture/calls" - <<'CALLS'
claude model=none effort=none wait=usual overflow=usual
gemini model=none effort=none wait=usual overflow=off
claude model=opus effort=high wait=0 overflow=off
copilot model=none effort=none wait=usual overflow=off
CALLS
grep -q '"reason": *"usage_limit"' "$fixture/result.json"
grep -q 'answer of copilot' "$fixture/result.json"

# A rate limit of the first entry is not retried, that of the last one is.
if run claude "429 Too Many Requests" --set 'others=[{"model": "sonnet"}]'; then
    echo "a step whose entries all met a limit succeeded" >&2
    exit 1
fi
cat "$fixture/calls"
diff <(tail -n +3 "$fixture/calls") - <<'CALLS'
claude model=opus effort=high wait=0 overflow=off
claude model=sonnet effort=high wait=usual overflow=off
claude model=sonnet effort=high wait=usual overflow=off
claude model=sonnet effort=high wait=usual overflow=off
CALLS

# The usage limit of Codex gives the step to the next entry.
run codex $'transcript\nERROR: You\'ve hit your usage limit.' --agent-binary codex \
    --set 'others=[{"agent_binary": "claude", "model": "sonnet"}]'
cat "$fixture/calls"
diff <(tail -n +3 "$fixture/calls") - <<'CALLS'
codex model=opus effort=high wait=0 overflow=off
claude model=sonnet effort=none wait=usual overflow=off
CALLS
grep -q '"reason": *"usage_limit"' "$fixture/result.json"

# An unknown program stops the step, and nothing is launched for it.
if run none "" --set helper=unknown-program; then
    echo "an unknown program was accepted" >&2
    exit 1
fi
[[ $(cat "$fixture/calls") == "claude model=none effort=none wait=usual overflow=usual" ]]
echo "step program QA passed"

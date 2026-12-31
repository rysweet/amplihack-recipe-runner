#!/usr/bin/env bash
# Run a recipe whose middle step fails and compare what the command in its
# `after` wrote down. Requires bash, diff, grep and mktemp.
set -euo pipefail
: "${RECIPE_RUNNER_QA_BINARY:?set RECIPE_RUNNER_QA_BINARY to the candidate recipe-runner-rs binary}"
runner=$(realpath "$RECIPE_RUNNER_QA_BINARY")
fixture=$(mktemp -d "${TMPDIR:-/tmp}/recipe-runner-after-qa.XXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
mkdir "$fixture/tmp" "$fixture/work"

cat > "$fixture/work/release.sh" <<'RELEASE'
{
    echo "released after $AMPLIHACK_STEP_ID"
    echo "outcome $AMPLIHACK_STEP_OUTCOME, status ${AMPLIHACK_STEP_EXIT_STATUS-not set}"
    echo "program ${AMPLIHACK_STEP_AGENT_BINARY-not set}, model ${AMPLIHACK_STEP_MODEL-not set}"
    echo "output [$(cat "$AMPLIHACK_STEP_OUTPUT_FILE")]"
} >> "$QA_STEPS"
RELEASE

cat > "$fixture/work/recipe.yaml" <<'RECIPE'
name: after-qa
hooks:
  post_step: echo "post_step" >> "$QA_STEPS"
  on_error: echo "on_error" >> "$QA_STEPS"
steps:
  - id: take
    command: echo "take" >> "$QA_STEPS"; echo place 4
    output: place
    after: bash release.sh
  - id: use
    command: echo "use" {{place}} >> "$QA_STEPS"; exit 3
    continue_on_error: true
    after: bash release.sh; exit 9
  - id: finish
    command: echo "finish" >> "$QA_STEPS"
RECIPE

# run <options of the runner>
run() {
    : > "$fixture/steps"
    env -i HOME="$fixture" PATH="/usr/bin:/bin" TMPDIR="$fixture/tmp" RUST_LOG=warn \
        RECIPE_RUNNER_NO_UPDATE_CHECK=1 QA_STEPS="$fixture/steps" \
        "$runner" "$fixture/work/recipe.yaml" -C "$fixture/work" \
        --no-auto-stage --output-format json "$@" \
        < /dev/null > "$fixture/result.json" 2> "$fixture/stderr"
}

# The step in the middle fails, its command runs before on_error, and the run goes on.
run
cat "$fixture/steps"
diff "$fixture/steps" - <<'STEPS'
take
released after take
outcome succeeded, status 0
program not set, model not set
output [place 4]
post_step
use place 4
released after use
outcome failed, status 3
program not set, model not set
output []
on_error
finish
post_step
STEPS

# The failure of the command itself is a warning, and no output file is left.
grep -q "after failed for step 'use': exit status 9" "$fixture/stderr"
[[ -z "$(ls -A "$fixture/tmp")" ]]

# A dry run runs nothing.
run --dry-run
[[ ! -s "$fixture/steps" ]]
echo "after QA passed"

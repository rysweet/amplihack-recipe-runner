#!/usr/bin/env bash
# Run a recipe whose check, a recipe step, sends the run back to an earlier step,
# and compare the order of the steps that ran. Requires bash, diff, grep and mktemp.
set -euo pipefail
: "${RECIPE_RUNNER_QA_BINARY:?set RECIPE_RUNNER_QA_BINARY to the candidate recipe-runner-rs binary}"
runner=$(realpath "$RECIPE_RUNNER_QA_BINARY")
fixture=$(mktemp -d "${TMPDIR:-/tmp}/recipe-runner-return-to-qa.XXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
mkdir "$fixture/tmp" "$fixture/work"

cat > "$fixture/work/check.yaml" <<'RECIPE'
name: check
steps:
  - id: decide
    command: |
      echo "decide in pass {{recipe_pass}}" >> "$QA_STEPS"
      if [ "{{recipe_pass}}" -lt "{{good_pass}}" ]; then echo again; else echo done; fi
    output: check_next
RECIPE

cat > "$fixture/work/recipe.yaml" <<'RECIPE'
name: return-to-qa
context: {good_pass: 3}
recursion: {max_total_steps: 20}
steps:
  - {id: prepare, command: 'echo "prepare after [{{check_next}}]" >> "$QA_STEPS"'}
  - {id: first-only, condition: recipe_pass == 1, command: echo found, output: finding}
  - {id: work, command: 'echo "work with [{{finding}}]" >> "$QA_STEPS"'}
  - id: check
    type: recipe
    recipe: check
    return_to:
      step: prepare
      when: "check_next == 'again'"
  - {id: finish, command: 'echo "finish after [{{check_next}}]" >> "$QA_STEPS"'}
RECIPE

# run <options of the runner>
run() {
    : > "$fixture/steps"
    env -i HOME="$fixture" PATH="/usr/bin:/bin" TMPDIR="$fixture/tmp" \
        RECIPE_RUNNER_NO_UPDATE_CHECK=1 QA_STEPS="$fixture/steps" \
        "$runner" "$fixture/work/recipe.yaml" -C "$fixture/work" -R "$fixture/work" \
        --no-auto-stage --progress --output-format json "$@" \
        < /dev/null > "$fixture/result.json" 2> "$fixture/stderr"
}

# The check sends the run back twice, and then the run goes on.
run
cat "$fixture/steps"
diff "$fixture/steps" - <<'STEPS'
prepare after []
work with [found]
decide in pass 1
prepare after [again]
work with []
decide in pass 2
prepare after [again]
work with []
decide in pass 3
finish after [done]
STEPS
diff <(grep '↩' "$fixture/stderr") - <<'RETURNS'
↩ check → prepare (pass 2)
↩ check → prepare (pass 3)
RETURNS

# A check that is never content ends at the total step limit.
if run --set good_pass=1000; then
    echo "a loop that does not stop succeeded" >&2
    exit 1
fi
grep -q 'Total step limit (20) exceeded' "$fixture/result.json"

# A dry run shows the field and runs nothing.
run --dry-run
[[ ! -s "$fixture/steps" ]]
grep -q "\"when\": \"check_next == 'again'\"" "$fixture/result.json"
echo "return-to QA passed"

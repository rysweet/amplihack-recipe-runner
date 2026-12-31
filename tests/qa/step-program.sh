#!/usr/bin/env bash
# Run a recipe whose first reviewer meets a usage limit, with a small stand-in
# launcher in place of amplihack. Requires bash, diff, grep and mktemp.
set -euo pipefail
: "${RECIPE_RUNNER_QA_BINARY:?set RECIPE_RUNNER_QA_BINARY to the candidate recipe-runner-rs binary}"
runner=$(realpath "$RECIPE_RUNNER_QA_BINARY")
fixture=$(mktemp -d "${TMPDIR:-/tmp}/recipe-runner-step-program-qa.XXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
mkdir "$fixture/bin" "$fixture/tmp" "$fixture/work"

cat > "$fixture/bin/amplihack" <<'LAUNCHER'
#!/usr/bin/env bash
cat > /dev/null
echo "$1 wait=${AMPLIHACK_USAGE_LIMIT_WAIT-usual}" >> "$QA_CALLS"
if [[ "$1" == claude && "$AMPLIHACK_STEP_ID" == review ]]; then
    echo "You've hit your session limit" >&2
    exit 1
fi
printf 'answer of %s' "$1"
LAUNCHER
chmod +x "$fixture/bin/amplihack"

cat > "$fixture/work/recipe.yaml" <<'RECIPE'
name: step-program-qa
context: {helper: gemini, others: ""}
steps:
  - {id: plain, type: agent, prompt: hi}
  - {id: named, type: agent, prompt: hi, agent_binary: "{{helper}}"}
  - {id: review, type: agent, prompt: hi, output: verdict, stand_ins: "{{others}}"}
  - {id: read, command: "echo {{verdict_answered_by}}"}
RECIPE

run() {
    : > "$fixture/calls"
    env -i HOME="$fixture" PATH="$fixture/bin:/usr/bin:/bin" TMPDIR="$fixture/tmp" \
        RECIPE_RUNNER_NO_UPDATE_CHECK=1 QA_CALLS="$fixture/calls" \
        "$runner" "$fixture/work/recipe.yaml" -C "$fixture/work" --no-auto-stage \
        --output-format json "$@" < /dev/null > "$fixture/result.json" 2> "$fixture/stderr"
}

run --set 'others=[{"agent_binary": "copilot"}]'
diff "$fixture/calls" - <<'CALLS'
claude wait=usual
gemini wait=usual
claude wait=0
copilot wait=usual
CALLS
grep -q '"reason": *"usage_limit"' "$fixture/result.json"
grep -q 'answer of copilot' "$fixture/result.json"

# An unknown program stops the step, and nothing is launched for it.
if run --set helper=unknown-program; then
    echo "an unknown program was accepted" >&2
    exit 1
fi
[[ $(cat "$fixture/calls") == "claude wait=usual" ]]
echo "step program QA passed"

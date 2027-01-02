#!/usr/bin/env bash
# Run a step with a stand-in while a small launcher in place of amplihack turns
# the first entry away with status 83 and its report line, and check who took the
# step and what the record and the log say. Requires bash, diff, grep and mktemp.
set -euo pipefail
: "${RECIPE_RUNNER_QA_BINARY:?set RECIPE_RUNNER_QA_BINARY to the candidate recipe-runner-rs binary}"
runner=$(realpath "$RECIPE_RUNNER_QA_BINARY")
fixture=$(mktemp -d "${TMPDIR:-/tmp}/recipe-runner-turned-away-qa.XXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
mkdir "$fixture/bin" "$fixture/tmp" "$fixture/work"

cat > "$fixture/bin/amplihack" <<'LAUNCHER'
#!/usr/bin/env bash
echo "$1" >> "$QA_CALLS"
if [[ "$1" == "$QA_TURNED_AWAY" ]]; then
    # As for a missing program, the prompt is not read.
    echo "$QA_TEXT" >&2
    exit "$QA_STATUS"
fi
cat > /dev/null
printf 'answer of %s' "$1"
LAUNCHER
chmod +x "$fixture/bin/amplihack"

cat > "$fixture/work/recipe.yaml" <<'RECIPE'
name: turned-away-qa
steps:
  - {id: review, type: agent, prompt: hi, stand_ins: [{agent_binary: copilot}]}
RECIPE

# run <program turned away> <status> <text on standard error>
run() {
    : > "$fixture/calls"
    env -i HOME="$fixture" PATH="$fixture/bin:/usr/bin:/bin" TMPDIR="$fixture/tmp" \
        RECIPE_RUNNER_NO_UPDATE_CHECK=1 QA_CALLS="$fixture/calls" \
        QA_TURNED_AWAY="$1" QA_STATUS="$2" QA_TEXT="$3" \
        AMPLIHACK_RATELIMIT_MAX_RETRIES=0 \
        "$runner" "$fixture/work/recipe.yaml" -C "$fixture/work" --no-auto-stage \
        --agent-binary "$1" --output-format json \
        < /dev/null > "$fixture/result.json" 2> "$fixture/stderr"
}

# expect <text> <file>
expect() {
    grep -qF -- "$1" "$fixture/$2" || {
        echo "no '$1' in $2:" >&2
        cat "$fixture/$2" >&2
        exit 1
    }
}

line="amplihack.launch.turned_away reason="

# Each reason gives the step to the stand-in, for both ways of launching.
for program in claude codex; do
    for reason in usage_limit rate_limit sign_in_rejected program_unavailable another_reason; do
        if ! run "$program" 83 "$line$reason"; then
            echo "$program, $reason: the stand-in did not take the step" >&2
            cat "$fixture/stderr" >&2
            exit 1
        fi
        diff "$fixture/calls" <(printf '%s\n' "$program" copilot)
        expect "\"reason\": \"$reason\"" result.json
        expect "answer of copilot" result.json
        expect "$reason, read from the launcher's report; stand-in 1 of 1" stderr
        echo "$program, $reason: copilot took the step"
    done
done

# The kind and the reset go into the record.
run claude 83 "${line}usage_limit kind=weekly reset=2026-10-18T15:30:00Z"
expect '"kind": "weekly"' result.json
expect '"reset": "2026-10-18T15:30:00Z"' result.json

# A launcher that does not report is read by its sentence.
run claude 1 "You've hit your weekly limit"
expect '"reason": "usage_limit"' result.json
expect "usage_limit, read from a limit sentence" stderr

# The status without the line, and the line with another status, fail the step.
for failure in "83 the work failed" "1 ${line}usage_limit"; do
    if run claude "${failure%% *}" "${failure#* }"; then
        echo "an ordinary failure gave the step to the stand-in: $failure" >&2
        exit 1
    fi
    diff "$fixture/calls" <(echo claude)
done
echo "turned away QA passed"

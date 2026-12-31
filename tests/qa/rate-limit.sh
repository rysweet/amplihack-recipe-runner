#!/usr/bin/env bash
# Run a one-step recipe whose stand-in codex fails in the ways that do and do
# not count as a rate limit, and count its starts. Requires bash and mktemp.
set -euo pipefail
: "${RECIPE_RUNNER_QA_BINARY:?set RECIPE_RUNNER_QA_BINARY to the candidate recipe-runner-rs binary}"
runner=$(realpath "$RECIPE_RUNNER_QA_BINARY")
fixture=$(mktemp -d "${TMPDIR:-/tmp}/recipe-runner-rate-limit-qa.XXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
mkdir "$fixture/bin" "$fixture/tmp" "$fixture/work"

cat > "$fixture/bin/amplihack" <<'LAUNCHER'
#!/usr/bin/env bash
program=$1
shift 2
exec "$program" "$@"
LAUNCHER
cat > "$fixture/bin/codex" <<'CODEX'
#!/usr/bin/env bash
cat > /dev/null
echo start >> "$QA_DIR/starts"
cat "$QA_DIR/stderr" >&2
exit 1
CODEX
chmod +x "$fixture/bin/amplihack" "$fixture/bin/codex"

cat > "$fixture/work/recipe.yaml" <<'RECIPE'
name: rate-limit-qa
steps:
  - {id: work, type: agent, prompt: hi}
RECIPE

# check <case> <starts> <text of the reported failure>, with stderr on stdin
check() {
    cat > "$fixture/stderr"
    : > "$fixture/starts"
    if env -i HOME="$fixture" PATH="$fixture/bin:/usr/bin:/bin" TMPDIR="$fixture/tmp" \
        RECIPE_RUNNER_NO_UPDATE_CHECK=1 AMPLIHACK_RATELIMIT_BASE_DELAY_SECS=0 \
        QA_DIR="$fixture" \
        "$runner" "$fixture/work/recipe.yaml" -C "$fixture/work" --no-auto-stage \
        --agent-binary codex --output-format json \
        < /dev/null > "$fixture/result.json" 2> "$fixture/log"; then
        echo "$1: the run succeeded" >&2
        exit 1
    fi
    local starts
    starts=$(wc -l < "$fixture/starts")
    echo "$1: starts: $starts; $(grep -o 'Codex exec failed[^"]*' "$fixture/result.json" | head -n 1)"
    [[ "$starts" -eq "$2" ]]
    grep -q "$3" "$fixture/result.json"
}

check "another error" 1 "unclassified" <<'STDERR'
exec
sed -n 429p notes.txt
the rate limit will reset in a minute
ERROR: the model is not supported
tokens used
1,234
STDERR
check "usage limit" 1 "reached your usage limit" <<'STDERR'
exec
ls /tmp/a69b0daf-e8fb-4f6c-88cb-74f429ecfbf2
ERROR: You've hit your usage limit. Try again later.
STDERR
check "rate limit" 6 "service rate limit" <<'STDERR'
exec
ls
ERROR: exceeded retry limit, last status: 429 Too Many Requests
tokens used
1,234
STDERR
echo "rate limit QA passed"

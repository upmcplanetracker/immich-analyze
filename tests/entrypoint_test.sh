#!/bin/bash
# Checks how entrypoint.sh maps environment variables to arguments, using a stub
# immich-analyze that prints one argument per line.
# Usage: tests/entrypoint_test.sh
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
stub_dir="$(mktemp -d)"
trap 'rm -rf "$stub_dir"' EXIT
# shellcheck disable=SC2016 # the stub expands these, not this script
printf '#!/bin/sh\nfor a in "$@"; do printf "ARG:%%s\\n" "$a"; done\nenv | grep -E "^(IMMICH|LOG)_" | sort | sed "s/^/ENV:/;s/$/|/"\n' >"$stub_dir/immich-analyze"
chmod +x "$stub_dir/immich-analyze"

failures=0

# run VAR=value...: runs the entry point in a clean environment.
run() {
    env -i PATH="$stub_dir:$PATH" "$@" bash "$root/entrypoint.sh" 2>&1
}

# expect NAME "space separated args" VAR=value...: compares the exact argument list.
expect() {
    local name="$1" want="$2" got
    shift 2
    got="$(run IMMICH_API_URL=http://immich IMMICH_API_KEY=k "$@" | sed -n 's/^ARG://p' | paste -sd' ' -)" || true
    if [[ "$got" == "$want" ]]; then
        echo "ok   $name"
    else
        echo "FAIL $name: want [$want] got [$got]"
        failures=$((failures + 1))
    fi
}

# expect_output NAME STATUS SUBSTRING VAR=value...: checks exit status and output.
expect_output() {
    local name="$1" want_status="$2" want="$3" out status=0
    shift 3
    out="$(run "$@")" || status=$?
    if [[ "$status" == "$want_status" && "$out" == *"$want"* ]]; then
        echo "ok   $name"
    else
        echo "FAIL $name: status $status, output: $out"
        failures=$((failures + 1))
    fi
}

# expect_unset NAME VAR...: passes each VAR blank and checks that the binary does not see it.
expect_unset() {
    local name="$1" out var blanks=()
    shift
    for var in "$@"; do blanks+=("$var= "); done
    out="$(run IMMICH_API_URL=u IMMICH_API_KEY=k "${blanks[@]}")" || true
    for var in "$@"; do
        if [[ "$out" == *"ENV:$var="* || "$out" != *"ENV:IMMICH_API_KEY=k|"* ]]; then
            echo "FAIL $name: $var in: $out"
            failures=$((failures + 1))
            return
        fi
    done
    echo "ok   $name"
}

expect "default mode is combined" "--combined"
expect "monitor mode" "--monitor" IMMICH_ANALYZE_MODE=monitor
expect "batch mode has no flag" "" IMMICH_ANALYZE_MODE=batch
expect "api mode" "--api" IMMICH_ANALYZE_MODE=api
expect "try mode" "--try" IMMICH_ANALYZE_MODE=Try IMMICH_ANALYZE_TRY_ALBUM=x
expect "values with spaces stay one argument" "--combined --prompt a b c" "IMMICH_ANALYZE_PROMPT=a b c"
expect "hosts win over the deprecated name" "--combined --hosts new" IMMICH_ANALYZE_HOSTS=new IMMICH_ANALYZE_OLLAMA_HOSTS=old
expect "deprecated hosts name" "--combined --hosts old" IMMICH_ANALYZE_OLLAMA_HOSTS=old
expect "overwrite policy wins" "--combined --overwrite-policy missing-ai" IMMICH_ANALYZE_OVERWRITE_POLICY=missing-ai IMMICH_ANALYZE_OVERWRITE_EXISTING=true
expect "legacy overwrite switch" "--combined --overwrite-existing" IMMICH_ANALYZE_OVERWRITE_EXISTING=true
expect "all value options" "--combined --interface llamacpp --model-name m --thumbnail-size preview" \
    IMMICH_ANALYZE_INTERFACE=llamacpp IMMICH_ANALYZE_MODEL_NAME=m IMMICH_ANALYZE_THUMBNAIL_SIZE=preview
expect "all switches" "--combined --enrich-prompt --preserve-human --disable-ai-wrapper --no-final-output --immich-notifications --no-wait-for-immich --no-preflight-model-check --wait-for-smart-search" \
    IMMICH_ANALYZE_WAIT_FOR_SMART_SEARCH=true IMMICH_ANALYZE_ENRICH_PROMPT=true IMMICH_ANALYZE_PRESERVE_HUMAN=true IMMICH_ANALYZE_DISABLE_AI_WRAPPER=true \
    IMMICH_ANALYZE_NO_FINAL_OUTPUT=true IMMICH_ANALYZE_IMMICH_NOTIFICATIONS=true \
    IMMICH_ANALYZE_WAIT_FOR_IMMICH=false IMMICH_ANALYZE_PREFLIGHT_MODEL_CHECK=false
expect "all numbers" "--combined --max-concurrent 1 --unavailable-duration 2 --timeout 3 --health-port 4 --api-poll-interval 5 --max-retries 6 --retry-delay-seconds 7 --breaker-failure-threshold 11 --breaker-max-cooldown 12 --wait-timeout 8 --wait-retry-interval 9 --max-image-size 10 --smart-search-poll-interval 13" \
    IMMICH_ANALYZE_SMART_SEARCH_POLL_INTERVAL=13 \
    IMMICH_ANALYZE_MAX_CONCURRENT=1 IMMICH_ANALYZE_UNAVAILABLE_DURATION=2 IMMICH_ANALYZE_TIMEOUT=3 IMMICH_ANALYZE_HEALTH_PORT=4 \
    IMMICH_ANALYZE_API_POLL_INTERVAL=5 IMMICH_ANALYZE_MAX_RETRIES=6 IMMICH_ANALYZE_RETRY_DELAY_SECONDS=7 \
    IMMICH_ANALYZE_BREAKER_FAILURE_THRESHOLD=11 IMMICH_ANALYZE_BREAKER_MAX_COOLDOWN=12 \
    IMMICH_ANALYZE_WAIT_TIMEOUT=8 IMMICH_ANALYZE_WAIT_RETRY_INTERVAL=9 IMMICH_ANALYZE_MAX_IMAGE_SIZE=10
expect "numbers and values are trimmed" "--monitor --model-name m --max-concurrent 2" \
    "IMMICH_ANALYZE_MODE= Monitor " "IMMICH_ANALYZE_MODEL_NAME=m " "IMMICH_ANALYZE_MAX_CONCURRENT= 2"$'\r'
expect "switches accept any common spelling of true" "--combined --enrich-prompt --preserve-human --no-final-output" \
    IMMICH_ANALYZE_PRESERVE_HUMAN=TRUE IMMICH_ANALYZE_ENRICH_PROMPT=1 IMMICH_ANALYZE_NO_FINAL_OUTPUT=" yes"
expect "false-like switches stay off" "--combined" \
    IMMICH_ANALYZE_PRESERVE_HUMAN=False IMMICH_ANALYZE_ENRICH_PROMPT=0 IMMICH_ANALYZE_WAIT_FOR_IMMICH=yes
expect "negative switches accept any spelling of false" "--combined --no-wait-for-immich --no-preflight-model-check" \
    IMMICH_ANALYZE_WAIT_FOR_IMMICH=NO IMMICH_ANALYZE_PREFLIGHT_MODEL_CHECK=off

expect_output "bad number stops the container" 1 "IMMICH_ANALYZE_TIMEOUT must be a non-negative whole number" IMMICH_API_URL=u IMMICH_API_KEY=k IMMICH_ANALYZE_TIMEOUT=5m
expect_output "bad switch stops the container" 1 "IMMICH_ANALYZE_PRESERVE_HUMAN must be true or false" IMMICH_API_URL=u IMMICH_API_KEY=k IMMICH_ANALYZE_PRESERVE_HUMAN=ture
expect_output "misspelled setting warns" 0 "unknown setting IMMICH_ANALYZE_PRESERVE_HUMANS" IMMICH_API_URL=u IMMICH_API_KEY=k IMMICH_ANALYZE_PRESERVE_HUMANS=true
expect_output "state dir is read by the binary, not warned about" 0 "--combined" IMMICH_API_URL=u IMMICH_API_KEY=k IMMICH_ANALYZE_STATE_DIR=/state
expect_output "state dir is trimmed" 0 "ENV:IMMICH_ANALYZE_STATE_DIR=/state|" IMMICH_API_URL=u IMMICH_API_KEY=k IMMICH_ANALYZE_STATE_DIR="/state "$'\r'
expect_output "AI key is trimmed" 0 "ENV:IMMICH_ANALYZE_API_KEY=sk|" IMMICH_API_URL=u IMMICH_API_KEY=k IMMICH_ANALYZE_API_KEY=sk$'\r'
expect_output "the API token is trimmed" 0 "ENV:IMMICH_ANALYZE_API_TOKEN=t|" IMMICH_API_URL=u IMMICH_API_KEY=k IMMICH_ANALYZE_API_TOKEN="t "$'\r'
expect_unset "blank settings count as unset" LOG_HEARTBEAT_MINUTES IMMICH_ANALYZE_API_TOKEN IMMICH_ANALYZE_API_BIND IMMICH_ANALYZE_API_MAX_ASSETS IMMICH_ANALYZE_LIMIT_TAGS IMMICH_ANALYZE_IMMICH_TIMEOUT IMMICH_ANALYZE_STATE_DIR \
    IMMICH_ANALYZE_DESCRIPTION_LANGUAGE IMMICH_ANALYZE_TRY_ALBUM IMMICH_ANALYZE_TRY_COUNT IMMICH_ANALYZE_TRY_FROM IMMICH_ANALYZE_TRY_MODELS IMMICH_ANALYZE_TRY_TO
expect_output "blank key" 1 "must be set" IMMICH_API_URL=u IMMICH_API_KEY=" "
expect_output "missing credentials" 1 "must be set"
expect_output "unknown mode" 1 "must be one of" IMMICH_API_URL=u IMMICH_API_KEY=k IMMICH_ANALYZE_MODE=nope
expect_output "AI host login is not logged" 0 "--hosts http://[redacted]@ollama:11434 --" IMMICH_API_URL=u IMMICH_API_KEY=k IMMICH_ANALYZE_HOSTS=http://me:hunter2@ollama:11434 IMMICH_ANALYZE_MODEL_NAME=m
expect_output "outdated access mode" 1 "outdated" IMMICH_ANALYZE_DATA_ACCESS_MODE=database

if ((failures > 0)); then
    echo "$failures test(s) failed"
    exit 1
fi
echo "all entrypoint tests passed"

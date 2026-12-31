#!/bin/bash
# Container entry point: translates IMMICH_ANALYZE_* environment variables into
# immich-analyze command line arguments, then replaces itself with the binary.
#
# IMMICH_API_URL, IMMICH_API_KEY, IMMICH_ANALYZE_API_KEY, IMMICH_ANALYZE_API_TOKEN,
# IMMICH_ANALYZE_API_BIND, IMMICH_ANALYZE_API_MAX_ASSETS,
# IMMICH_ANALYZE_MONITOR_RETRY_ATTEMPTS, IMMICH_ANALYZE_LIMIT_TAGS,
# IMMICH_ANALYZE_IMMICH_TIMEOUT, IMMICH_ANALYZE_STATE_DIR, IMMICH_ANALYZE_DESCRIPTION_LANGUAGE,
# IMMICH_ANALYZE_TRY_* and LOG_HEARTBEAT_MINUTES are read from the environment by the binary
# itself, so they are only trimmed here.
#
# Settings are checked strictly: a value that cannot be understood stops the
# container instead of being skipped. A skipped IMMICH_ANALYZE_PRESERVE_HUMAN=TRUE
# would, with overwrite policy "all", silently replace human-written captions.
set -euo pipefail

export RUST_LOG="${RUST_LOG:-info}"

args=()

# Prints an error and stops the container.
die() {
    echo "ERROR: $*" >&2
    exit 1
}

# add_value ENV_NAME FLAG: passes "FLAG value" when the variable is non-empty,
# without surrounding whitespace.
add_value() {
    local value
    value="$(trimmed "${!1:-}")"
    if [[ -n "$value" ]]; then
        args+=("$2" "$value")
    fi
}

# trimmed VALUE: VALUE without surrounding whitespace (env files often carry a
# trailing space or a Windows line ending).
trimmed() {
    local value="$1"
    value="${value#"${value%%[![:space:]]*}"}"
    printf '%s' "${value%"${value##*[![:space:]]}"}"
}

# normalize_env ENV_NAME: for variables the binary reads itself. Exports the value without
# surrounding whitespace, or unsets it when blank (`FOO=` in an env file, `${FOO:-}` in Compose).
# Untrimmed, a state directory of "/state<CR>" is a different directory, outside the volume.
normalize_env() {
    local value
    if [[ -z "${!1+set}" ]]; then
        return
    fi
    value="$(trimmed "${!1}")"
    if [[ -n "$value" ]]; then
        export "$1=$value"
    else
        unset "$1"
    fi
}

# add_number ENV_NAME FLAG: like add_value, but only for non-negative integers.
# Anything else stops the container.
add_number() {
    local value
    value="$(trimmed "${!1:-}")"
    if [[ -z "$value" ]]; then
        return
    fi
    if [[ "$value" =~ ^[0-9]+$ ]]; then
        args+=("$2" "$value")
    else
        die "$1 must be a non-negative whole number (got: ${!1})"
    fi
}

# bool_value ENV_NAME: prints "true", "false", or nothing when unset/empty.
# Accepts true/false, yes/no, on/off and 1/0 in any case; anything else stops
# the container.
bool_value() {
    local value
    value="$(trimmed "${!1:-}")"
    case "${value,,}" in
        "") ;;
        true | yes | on | 1) echo true ;;
        false | no | off | 0) echo false ;;
        *) die "$1 must be true or false (got: ${!1})" ;;
    esac
}

# add_switch ENV_NAME TRIGGER FLAG: passes FLAG when the variable means TRIGGER
# (true or false).
add_switch() {
    local value
    value="$(bool_value "$1")" || exit 1
    if [[ "$value" == "$2" ]]; then
        args+=("$3")
    fi
}

# Every IMMICH_ANALYZE_* variable this image understands. Anything else with that
# prefix is most likely a typo, and its setting would silently not apply.
known_vars=(
    IMMICH_ANALYZE_API_BIND IMMICH_ANALYZE_API_KEY IMMICH_ANALYZE_API_MAX_ASSETS
    IMMICH_ANALYZE_API_POLL_INTERVAL IMMICH_ANALYZE_API_TOKEN
    IMMICH_ANALYZE_BREAKER_FAILURE_THRESHOLD IMMICH_ANALYZE_BREAKER_MAX_COOLDOWN
    IMMICH_ANALYZE_DATA_ACCESS_MODE IMMICH_ANALYZE_DESCRIPTION_LANGUAGE
    IMMICH_ANALYZE_DISABLE_AI_WRAPPER
    IMMICH_ANALYZE_ENRICH_PROMPT IMMICH_ANALYZE_HEALTH_PORT IMMICH_ANALYZE_HOSTS
    IMMICH_ANALYZE_IMMICH_NOTIFICATIONS IMMICH_ANALYZE_IMMICH_TIMEOUT
    IMMICH_ANALYZE_INTERFACE IMMICH_ANALYZE_LIMIT_TAGS IMMICH_ANALYZE_MAX_CONCURRENT
    IMMICH_ANALYZE_MAX_IMAGE_SIZE IMMICH_ANALYZE_MAX_RETRIES IMMICH_ANALYZE_MODE
    IMMICH_ANALYZE_MODEL_NAME IMMICH_ANALYZE_MONITOR_RETRY_ATTEMPTS
    IMMICH_ANALYZE_NO_FINAL_OUTPUT IMMICH_ANALYZE_OLLAMA_HOSTS
    IMMICH_ANALYZE_OVERWRITE_EXISTING IMMICH_ANALYZE_OVERWRITE_POLICY
    IMMICH_ANALYZE_PREFLIGHT_MODEL_CHECK IMMICH_ANALYZE_PRESERVE_HUMAN
    IMMICH_ANALYZE_PROMPT IMMICH_ANALYZE_RETRY_DELAY_SECONDS
    IMMICH_ANALYZE_SMART_SEARCH_POLL_INTERVAL IMMICH_ANALYZE_STATE_DIR
    IMMICH_ANALYZE_THUMBNAIL_SIZE IMMICH_ANALYZE_TIMEOUT IMMICH_ANALYZE_TRY_ALBUM
    IMMICH_ANALYZE_TRY_COUNT IMMICH_ANALYZE_TRY_FROM IMMICH_ANALYZE_TRY_MODELS
    IMMICH_ANALYZE_TRY_TO IMMICH_ANALYZE_UNAVAILABLE_DURATION
    IMMICH_ANALYZE_WAIT_FOR_IMMICH IMMICH_ANALYZE_WAIT_FOR_SMART_SEARCH
    IMMICH_ANALYZE_WAIT_RETRY_INTERVAL
    IMMICH_ANALYZE_WAIT_TIMEOUT
)

# --- Validation --------------------------------------------------------------
for name in IMMICH_API_URL IMMICH_API_KEY IMMICH_ANALYZE_API_KEY \
    IMMICH_ANALYZE_API_TOKEN IMMICH_ANALYZE_API_BIND IMMICH_ANALYZE_API_MAX_ASSETS \
    IMMICH_ANALYZE_MONITOR_RETRY_ATTEMPTS IMMICH_ANALYZE_LIMIT_TAGS \
    IMMICH_ANALYZE_IMMICH_TIMEOUT IMMICH_ANALYZE_STATE_DIR IMMICH_ANALYZE_DESCRIPTION_LANGUAGE \
    IMMICH_ANALYZE_TRY_ALBUM IMMICH_ANALYZE_TRY_COUNT IMMICH_ANALYZE_TRY_FROM \
    IMMICH_ANALYZE_TRY_MODELS IMMICH_ANALYZE_TRY_TO LOG_HEARTBEAT_MINUTES; do
    normalize_env "$name"
done

for name in $(compgen -e); do
    if [[ "$name" == IMMICH_ANALYZE_* && " ${known_vars[*]} " != *" $name "* ]]; then
        echo "WARNING: unknown setting $name is ignored (misspelled?)" >&2
    fi
done

if [[ -n "${IMMICH_ANALYZE_DATA_ACCESS_MODE:-}" && "${IMMICH_ANALYZE_DATA_ACCESS_MODE}" != "immich-api" ]]; then
    die "IMMICH_ANALYZE_DATA_ACCESS_MODE is outdated; remove it (Immich API mode is always used)"
fi

if [[ -z "${IMMICH_API_URL:-}" || -z "${IMMICH_API_KEY:-}" ]]; then
    die "IMMICH_API_URL and IMMICH_API_KEY must be set"
fi

# --- Mode --------------------------------------------------------------------
mode="$(trimmed "${IMMICH_ANALYZE_MODE:-combined}")"
mode="${mode,,}"
case "$mode" in
    monitor) args+=("--monitor") ;;
    combined) args+=("--combined") ;;
    api) args+=("--api") ;;
    try) args+=("--try") ;;
    batch) ;; # batch is the binary's default and has no flag
    *) die "IMMICH_ANALYZE_MODE must be one of: monitor, combined, batch, api, try (got: $mode)" ;;
esac

# --- Options with values -----------------------------------------------------
add_value IMMICH_ANALYZE_INTERFACE --interface
if [[ -n "${IMMICH_ANALYZE_HOSTS:-}" ]]; then
    add_value IMMICH_ANALYZE_HOSTS --hosts
else
    add_value IMMICH_ANALYZE_OLLAMA_HOSTS --hosts # deprecated name
fi
add_value IMMICH_ANALYZE_MODEL_NAME --model-name
add_value IMMICH_ANALYZE_THUMBNAIL_SIZE --thumbnail-size
add_value IMMICH_ANALYZE_PROMPT --prompt

if [[ -n "$(trimmed "${IMMICH_ANALYZE_OVERWRITE_POLICY:-}")" ]]; then
    add_value IMMICH_ANALYZE_OVERWRITE_POLICY --overwrite-policy
else
    add_switch IMMICH_ANALYZE_OVERWRITE_EXISTING true --overwrite-existing
fi

# --- Switches ----------------------------------------------------------------
add_switch IMMICH_ANALYZE_ENRICH_PROMPT true --enrich-prompt
add_switch IMMICH_ANALYZE_PRESERVE_HUMAN true --preserve-human
add_switch IMMICH_ANALYZE_DISABLE_AI_WRAPPER true --disable-ai-wrapper
add_switch IMMICH_ANALYZE_NO_FINAL_OUTPUT true --no-final-output
add_switch IMMICH_ANALYZE_IMMICH_NOTIFICATIONS true --immich-notifications
add_switch IMMICH_ANALYZE_WAIT_FOR_IMMICH false --no-wait-for-immich
add_switch IMMICH_ANALYZE_PREFLIGHT_MODEL_CHECK false --no-preflight-model-check
add_switch IMMICH_ANALYZE_WAIT_FOR_SMART_SEARCH true --wait-for-smart-search

# --- Numeric options ---------------------------------------------------------
add_number IMMICH_ANALYZE_MAX_CONCURRENT --max-concurrent
add_number IMMICH_ANALYZE_UNAVAILABLE_DURATION --unavailable-duration
add_number IMMICH_ANALYZE_TIMEOUT --timeout
add_number IMMICH_ANALYZE_HEALTH_PORT --health-port
add_number IMMICH_ANALYZE_API_POLL_INTERVAL --api-poll-interval
add_number IMMICH_ANALYZE_MAX_RETRIES --max-retries
add_number IMMICH_ANALYZE_RETRY_DELAY_SECONDS --retry-delay-seconds
add_number IMMICH_ANALYZE_BREAKER_FAILURE_THRESHOLD --breaker-failure-threshold
add_number IMMICH_ANALYZE_BREAKER_MAX_COOLDOWN --breaker-max-cooldown
add_number IMMICH_ANALYZE_WAIT_TIMEOUT --wait-timeout
add_number IMMICH_ANALYZE_WAIT_RETRY_INTERVAL --wait-retry-interval
add_number IMMICH_ANALYZE_MAX_IMAGE_SIZE --max-image-size
add_number IMMICH_ANALYZE_SMART_SEARCH_POLL_INTERVAL --smart-search-poll-interval

# Without the login of an AI host given as http://user:password@host.
echo "Running immich-analyze with args: ${args[*]}" |
    sed -E 's#(://)[^/[:space:]]+@#\1[redacted]@#g'

# exec so the binary receives container signals directly.
exec immich-analyze "${args[@]}"

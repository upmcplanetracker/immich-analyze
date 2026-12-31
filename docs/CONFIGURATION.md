# Immich Analyze: configuration and reference

Everything beyond the quick start. [Back to the README](../README.md).

## Changes from original repo

Compared on **December 30, 2026** with [timasoft/immich-analyze](https://github.com/timasoft/immich-analyze) at `1be6b83` (December 27, 2026; latest release v0.8.0). The fork's version is **v1.7.1**; the two number their versions separately. This fork started from v0.6.1 in November 2026 and has been developed separately since, so both have things the other lacks. Every Monday, [a workflow](../.github/workflows/upstream.yml) opens an issue here if the original has changed since. After comparing, update this section and `COMPARED` in that file.

| | Original | This fork |
|---|---|---|
| License | GPL-3.0-or-later | GPL-3.0-or-later (the GPL requires the same license) |
| Immich API | Page-number search and `PUT`, which Immich 5 is to drop | Picked by Immich's version, ready for Immich 5 |
| Several API keys | Every key is tried in the same order; one failing key stops the whole listing | Requests go to the owner's key first; a failing key doesn't affect the others; logs name the owner |
| Already described assets | Each one is looked up on every start | Not even listed (Immich 3.2+) |
| Failing AI hosts | Left out for a fixed time | Circuit breakers with growing pauses; honors `Retry-After` |
| Immich outages, maintenance mode | The asset fails, and a finished answer is lost; in maintenance mode assets count as missing | Waited out, keeping the finished answer |
| Restarts in monitor-only mode | Uploads made while it was stopped are missed | Continues where it stopped; waits for late thumbnails |
| `missing-ai` with a human caption | Caption is replaced unless `PRESERVE_HUMAN` is set | Caption is always kept |
| Image sent to the model | `preview` by default | `thumbnail` by default (faster) |
| Long tag lists in the prompt | Sent in full | Limited (`IMMICH_ANALYZE_LIMIT_TAGS`) |
| Logs | Mixed: some lines without a time or level | Time and level on every line, optional heartbeat |
| Secrets | In v0.6.1, where this fork started: the Immich key goes along when Immich's address redirects to another host | Never sent to another host; API keys and a login in an AI host's URL are masked in the logs |
| Names and error messages from other servers in the logs | Written as they are: a line break can fake a log line, and an error page is logged in full | Extra lines are indented, terminal codes removed, long error pages cut |
| Rotated photos with `fullsize` | The model sees them sideways | Turned upright first |
| Image formats | JPEG XL, which Immich 4 can use for its thumbnails, can't be read: every photo fails | JPEG XL works; decoders for formats Immich never sends are left out |
| Pausing for Immich's machine learning | Smart Search only. With Immich 4, jobs waiting in a paused queue are waited for too. Needs a key with `job.read` | Smart Search, face detection and OCR; a paused queue isn't waited for. Needs an admin's key with `queue.read` |
| On-demand HTTP API | The caller waits for the results. A request can name its assets, nothing else | Same request and results. A request can also set the overwrite policy for its assets, or be answered at once (`"wait": false`) |
| Immich bell notifications | No | Optional |
| Language of the descriptions | By rewriting the prompt | Its own setting |
| Comparing models before using one | No | [Try mode](#trying-models), which writes nothing |

**Only in the original:**

| Feature | What it does | Settings |
|---|---|---|
| Mistral | Mistral's cloud API as a fourth interface, next to Ollama, llama.cpp and OpenRouter. Not in a release yet. | `IMMICH_ANALYZE_INTERFACE=mistral` |
| Russian messages | Interface language, English or Russian. Removed here. | `IMMICH_ANALYZE_LANG` |
| Nix | Flake to build and run it. Removed here. | |
| crates.io | `cargo install immich-analyze` installs the original. This fork installs from GitHub (see [Other ways to run it](#other-ways-to-run-it)). | |

For every single change, see the [commit history](https://github.com/upmcplanetracker/immich-analyze/commits/main); `immich-analyze --version` shows the version you are running.

## How it works

There are five modes (`IMMICH_ANALYZE_MODE`):

| Mode | What it does |
|---|---|
| `combined` (default) | Goes through the whole library once, and at the same time watches for new uploads. Both share the `IMMICH_ANALYZE_MAX_CONCURRENT` limit and take turns. |
| `batch` | Goes through the whole library once, then exits. |
| `monitor` | Only watches for new uploads, every `IMMICH_ANALYZE_API_POLL_INTERVAL` seconds. |
| `api` | Only describes what other programs ask for, see [Describing chosen photos over HTTP](#describing-chosen-photos-over-http). That can also be switched on in `combined` and `monitor` mode. |
| `try` | Describes a few photos with one or more models, prints the answers and exits. Writes nothing, see [Trying models](#trying-models). |

For each asset, the app:

1. checks whether it needs a description (see [Existing descriptions](#existing-descriptions)). From Immich 3.2 on, assets that don't need one aren't even listed; on older versions each costs one metadata request.
2. downloads Immich's thumbnail of it. The default is the small `thumbnail` rendition.
3. sends it to the AI host with the prompt, optionally enriched with the asset's metadata.
4. writes the answer back to the asset's description, wrapped in `[AI]...[/AI]`.

New uploads are only analyzed once Immich has generated their thumbnail. During a large phone backup that can take a while, so the monitor waits up to 6 hours for each one.

## Install

You need a running Immich (tested with 4.x), an Immich API key (see [API key permissions](#api-key-permissions)), and a vision model. A good start with Ollama is the default, `qwen3-vl:4b-thinking-q4_K_M` (`ollama pull qwen3-vl:4b-thinking-q4_K_M`).

The image `ghcr.io/upmcplanetracker/immich-analyze` is published for `linux/amd64` and `linux/arm64`.

### Rootless Podman with Quadlet (recommended)

The repository ships a Quadlet that runs the published image: [`podman/immich-analyze.container`](../podman/immich-analyze.container), with a settings template, [`podman/immich-analyze.env.example`](../podman/immich-analyze.env.example).

1. Copy both into place. The settings file holds API keys, so make it readable only by you:

   ```bash
   mkdir -p ~/immich-analyze ~/.config/containers/systemd
   cp podman/immich-analyze.container ~/.config/containers/systemd/
   install -m 600 podman/immich-analyze.env.example ~/immich-analyze/immich-analyze.env
   ```

2. Edit `~/immich-analyze/immich-analyze.env` (no quotes around values), and in the `.container` file uncomment `Network=` to join the network your Immich and AI containers use.

3. Start it and follow the log:

   ```bash
   loginctl enable-linger "$USER"   # keep user services running after logout
   systemctl --user daemon-reload
   systemctl --user start immich-analyze.service
   journalctl --user -u immich-analyze.service -f
   ```

What the Quadlet sets up:

- **State volume:** `immich-analyze-state` mounted at `/state`, with `IMMICH_ANALYZE_STATE_DIR=/state`, so a restart resumes instead of starting over (see [Restarts, state and clocks](#restarts-state-and-clocks)).
- **`Restart=on-failure`:** batch mode exits normally when its pass is done and is not started over. Combined and monitor mode only exit on a stop request or an error. (`Restart=always` would rerun a finished batch pass forever.)
- **Health check with `HealthOnFailure=kill`:** the endpoint only turns unhealthy when the process has been stuck for `IMMICH_ANALYZE_TIMEOUT` + 60 s, and systemd then restarts it.
- **Hardening:** read-only root file system (the app only writes to `/state`), no new privileges, all capabilities dropped.
- **`LogRateLimitIntervalSec=0`:** keeps the journal from dropping the end of a long library pass.
- **Updates:** uncomment `AutoUpdate=registry` to let `podman auto-update` pull new images, or replace `:latest` with a version tag to pin one.

### Docker Compose

Add this to your Immich `docker-compose.yml`, and put `IMMICH_API_URL` and `IMMICH_API_KEY` in `.env`:

```yaml
services:
  immich-analyze:
    image: ghcr.io/upmcplanetracker/immich-analyze:latest
    container_name: immich-analyze
    restart: unless-stopped
    env_file:
      - .env
    environment:
      - TZ=America/New_York
      - IMMICH_ANALYZE_INTERFACE=ollama   # or llamacpp, openrouter
      - IMMICH_ANALYZE_HOSTS=http://ollama:11434
      - IMMICH_ANALYZE_STATE_DIR=/state
    volumes:
      - immich-analyze-state:/state

volumes:   # add to the file's existing top-level volumes: section
  immich-analyze-state:
```

Then run `docker compose up -d immich-analyze`. For `IMMICH_ANALYZE_MODE=batch`, use `restart: on-failure` instead: `unless-stopped` starts a finished batch pass over again and again.

### Other ways to run it

- **Build the image yourself:** `podman build --format docker -t localhost/immich-analyze:latest .`. The `--format docker` option keeps the image's health check.
- **Without a container:** `cargo install --locked --git https://github.com/upmcplanetracker/immich-analyze`. This needs current stable Rust and a C compiler. Settings are then command-line options instead of environment variables, and `immich-analyze --help` lists them all.

### Stopping, health check

`podman stop`, `systemctl --user stop`, `docker stop` and Ctrl+C stop the app right away in every mode. An analysis in progress is abandoned, and since each description is written in a single request, none is left half-written. What a restart picks up again is described in [Restarts, state and clocks](#restarts-state-and-clocks).

The health endpoint (`:3000/health`) turns unhealthy only after the app has shown no activity for `IMMICH_ANALYZE_TIMEOUT` (or `_IMMICH_TIMEOUT`, if longer) + 60 seconds. Waiting for a slow model, a retry, a paused host, or Immich all count as activity. It measures time with a monotonic clock, so a system clock corrected by NTP does not make a working container look stuck.

## Settings

All settings are environment variables. Only the first two are required.

Values are checked at startup, and a value that can't be understood stops the container with a message rather than being ignored:

- Switches (`true`/`false` settings) also accept `yes`/`no`, `on`/`off` and `1`/`0`, in any case.
- Numbers must be whole numbers. `IMMICH_ANALYZE_MAX_CONCURRENT`, `_TIMEOUT`, `_IMMICH_TIMEOUT`, `_API_POLL_INTERVAL`, `_API_MAX_ASSETS`, `_SMART_SEARCH_POLL_INTERVAL` and `_WAIT_RETRY_INTERVAL` must be at least 1.
- Spaces around values are ignored, and so are empty entries in comma-separated lists (`IMMICH_API_KEY=a, b,`).
- A variable that is set but blank counts as not set.
- AI host addresses must start with `http://` or `https://`.
- An `IMMICH_ANALYZE_…` variable the app doesn't know, usually a typo, is reported in the log.

**Immich**

| Variable | Meaning | Default |
|---|---|---|
| `IMMICH_API_URL` | Immich address, e.g. `http://immich-server:2283`. A path prefix such as `https://example.com/immich` is kept, and a trailing `/api` is ignored. If it redirects to another host, use that address: the API key is not sent there | required |
| `IMMICH_API_KEY` | API key, or several separated by commas (one per user, see [Several users](#several-users)) | required |
| `IMMICH_ANALYZE_IMMICH_TIMEOUT` | Seconds allowed for each Immich request, including thumbnail downloads | `60` |
| `IMMICH_ANALYZE_WAIT_FOR_IMMICH` | Wait for Immich to come up at startup | `true` |
| `IMMICH_ANALYZE_WAIT_TIMEOUT` / `_WAIT_RETRY_INTERVAL` | How long to wait (0 = forever), and how often to check, in seconds | `120` / `5` |
| `IMMICH_ANALYZE_IMMICH_NOTIFICATIONS` | Notify users in Immich's web UI when the library pass finishes, see [Immich notifications](#immich-notifications) | `false` |

**AI host and model**

| Variable | Meaning | Default |
|---|---|---|
| `IMMICH_ANALYZE_INTERFACE` | `ollama`, `llamacpp` or `openrouter` | `ollama` |
| `IMMICH_ANALYZE_HOSTS` | AI host URLs, separated by commas. If one fails, the others take over. A login (`http://user:password@host`) is masked in the logs | `http://localhost:11434`, or `https://openrouter.ai/api` for OpenRouter |
| `IMMICH_ANALYZE_API_KEY` | Key for a llama.cpp server with authentication, or for OpenRouter (`sk-or-…`) | none |
| `IMMICH_ANALYZE_MODEL_NAME` | Model name | `qwen3-vl:4b-thinking-q4_K_M` |
| `IMMICH_ANALYZE_PROMPT` | The prompt (default below) | see below |
| `IMMICH_ANALYZE_DESCRIPTION_LANGUAGE` | Language of the descriptions, e.g. `German` or `Brazilian Portuguese`, see [Description language](#description-language) | that of the prompt |
| `IMMICH_ANALYZE_ENRICH_PROMPT` | Add the asset's metadata to the prompt, see [Prompt enrichment](#prompt-enrichment) | `false` |
| `IMMICH_ANALYZE_LIMIT_TAGS` | With enrichment: the most tag text added to the prompt, in characters (0 = no limit) | `300` |
| `IMMICH_ANALYZE_THUMBNAIL_SIZE` | Image sent to the model: `thumbnail` (fast), `preview`, or `fullsize` (slow) | `thumbnail` |
| `IMMICH_ANALYZE_MAX_IMAGE_SIZE` | Shrink images whose longest side is larger than this many pixels (0 = never) | `0` |
| `IMMICH_ANALYZE_PREFLIGHT_MODEL_CHECK` | At startup, check that a host serves the model. Hosts without it are skipped for the run. If no host answers yet, the app waits for one; if the model is missing everywhere or the key is refused, it stops | `true` |

The default prompt is: *Create a detailed description for the image for proper image search functionality. In the response, provide only the description without introductory words. Also specify the image format (Wallpaper, Screenshot, Drawing, City photo, Selfie, etc.). The format must be correct. If in doubt, name the most likely option and don't think too long.*

**What gets analyzed**

| Variable | Meaning | Default |
|---|---|---|
| `IMMICH_ANALYZE_MODE` | `combined`, `batch`, `monitor`, `api` or `try` | `combined` |
| `IMMICH_ANALYZE_OVERWRITE_POLICY` | `none`, `missing-ai` or `all`, see [Existing descriptions](#existing-descriptions) | `none` |
| `IMMICH_ANALYZE_PRESERVE_HUMAN` | With `all`, keep human-written text and replace only the `[AI]` block | `false` |
| `IMMICH_ANALYZE_DISABLE_AI_WRAPPER` | Store plain text without `[AI]` markers. Later runs can then no longer tell AI text from human text, so it can't be combined with `missing-ai` | `false` |
| `IMMICH_ANALYZE_OVERWRITE_EXISTING` | Older name for `IMMICH_ANALYZE_OVERWRITE_POLICY=all` | `false` |

**Speed, retries and failures**

| Variable | Meaning | Default |
|---|---|---|
| `IMMICH_ANALYZE_MAX_CONCURRENT` | Assets analyzed at the same time | `4` |
| `IMMICH_ANALYZE_TIMEOUT` | Seconds allowed for one analysis, including time spent queued in the model server | `300` |
| `IMMICH_ANALYZE_MAX_RETRIES` | Rounds through all hosts for one asset before it counts as failed (0 = keep trying while the hosts are down, see [Failing hosts](#failing-hosts-and-shared-gpus)) | `0` |
| `IMMICH_ANALYZE_RETRY_DELAY_SECONDS` | First wait between retry rounds (at least 1). It doubles each round | `5` |
| `IMMICH_ANALYZE_MONITOR_RETRY_ATTEMPTS` | Monitor: how many times a new upload that failed for a passing reason is retried later (0 = never) | `5` |
| `IMMICH_ANALYZE_BREAKER_FAILURE_THRESHOLD` | Failures in a row before a host is paused, see [Failing hosts](#failing-hosts-and-shared-gpus) | `3` |
| `IMMICH_ANALYZE_UNAVAILABLE_DURATION` | First pause for a failing host, in seconds. It doubles each time | `60` |
| `IMMICH_ANALYZE_BREAKER_MAX_COOLDOWN` | Longest pause or retry wait, in seconds | `600` |
| `IMMICH_ANALYZE_API_POLL_INTERVAL` | Seconds between checks for new uploads | `10` |
| `IMMICH_ANALYZE_WAIT_FOR_SMART_SEARCH` | Pause while Immich's machine learning has work, see [Pausing for Immich's machine learning](#pausing-for-immichs-machine-learning) | `false` |
| `IMMICH_ANALYZE_SMART_SEARCH_POLL_INTERVAL` | Seconds between checks during that pause | `60` |

**HTTP API** (see [Describing chosen photos over HTTP](#describing-chosen-photos-over-http))

| Variable | Meaning | Default |
|---|---|---|
| `IMMICH_ANALYZE_API_TOKEN` | Password for the API, at least 16 characters. Setting it switches the API on in `combined`, `monitor` and `api` mode; `api` mode needs it | none (off) |
| `IMMICH_ANALYZE_API_BIND` | Address and port it listens on | `0.0.0.0:8080` |
| `IMMICH_ANALYZE_API_MAX_ASSETS` | Most assets asked for and not finished yet, over all requests | `100` |

**Try mode** (see [Trying models](#trying-models))

| Variable | Meaning | Default |
|---|---|---|
| `IMMICH_ANALYZE_TRY_ALBUM` | Album to take photos from: its link in Immich, its ID or its name | none |
| `IMMICH_ANALYZE_TRY_FROM` / `_TRY_TO` | First and last day the photos were taken, e.g. `2024-07-01`, in the `TZ` time zone. One of them is enough | none |
| `IMMICH_ANALYZE_TRY_MODELS` | Models to compare, separated by commas | `IMMICH_ANALYZE_MODEL_NAME` |
| `IMMICH_ANALYZE_TRY_COUNT` | How many photos, 1 to 100 | `5` |

**State**

| Variable | Meaning | Default |
|---|---|---|
| `IMMICH_ANALYZE_STATE_DIR` | Directory (a volume) for what must survive a restart, see [Restarts, state and clocks](#restarts-state-and-clocks). Must be writable by the container user (10001); the app stops at startup if it isn't | none (the Quadlet sets `/state`) |

**Logs and health**

| Variable | Meaning | Default |
|---|---|---|
| `TZ` | Time zone for log timestamps, e.g. `America/New_York` | UTC |
| `RUST_LOG` | `error`, `warn`, `info` or `debug` | `info` |
| `LOG_HEARTBEAT_MINUTES` | Monitor and combined mode: minutes without log output before a heartbeat line shows the app is alive (0 = off), see [Logs](#logs) | `60` |
| `IMMICH_ANALYZE_NO_FINAL_OUTPUT` | Skip the results list and statistics at the end of the library pass | `false` |
| `IMMICH_ANALYZE_HEALTH_PORT` | Health endpoint port (0 = off) | `3000` |

## Restarts, state and clocks

A container restart (an update, a reboot, a crash) must neither lose work nor redo it. What happens depends on the mode and on `IMMICH_ANALYZE_STATE_DIR`:

| After a restart | Without a state directory | With `IMMICH_ANALYZE_STATE_DIR` |
|---|---|---|
| `combined` / `batch`, policy `none` or `missing-ai` | Resumes by itself: finished assets have their description, so they are skipped (Immich 3.2+: not listed at all; older: one metadata request each) | same |
| `combined` / `batch`, policy `all` | Starts the pass over the whole library from the beginning (warned at startup) | Skips what this pass already rewrote and continues |
| `monitor` | Watches from the restart on: uploads made while it was down, and new uploads that were still queued or waiting for a retry, are not picked up (warned at startup) | Resumes from the earliest unfinished point, so those uploads are picked up |

The state directory holds two small files:

- `monitor-watermark`: where the monitor resumes. It is saved about once a minute and replaced atomically, so a crash leaves the previous value, which only means re-checking a little more.
- `overwrite-all-checkpoint`: the assets rewritten in the current `all` pass, each added (and flushed to disk) right after its description is written. The pass is tied to the settings that decide what gets written (model, prompt, interface, image size, enrichment, wrapper options): change one of them and a new pass starts. Delete the file to start a pass over with the same settings. It is kept after the pass completes, so a restart doesn't redo the library; new uploads are still described.

Other safeguards at the edges:

- **Text typed during an analysis wins.** An analysis takes a minute or more. Right before writing, the app reads the description again: with `none`, an asset that got a description in the meantime is left alone, and with `missing-ai` the caption as it is now is the one kept. (`all` replaces descriptions by design; with `PRESERVE_HUMAN` it also reads the current text right before writing.)
- **Immich's clock is used for new uploads.** The monitor finds uploads by Immich's `createdAt`, which Immich stamps with its own clock. The app takes Immich's time from the `Date` header of its responses, so a container clock that is off, or corrected by NTP after boot, doesn't hide uploads. A difference of more than 5 seconds is logged once.
- **An Immich outage is waited out.** If Immich stops answering in the middle of a pass (an update, a reboot), the app waits for it to come back and continues where it was. Immich's maintenance mode, and a reverse proxy answering in place of a stopped Immich, count as an outage too. A description the model has already produced is kept and written then.
- **A failing key catches up.** If one user's key can't list assets for a while, new uploads of the other users carry on. Once the key works again, all of its uploads since then are picked up.
- **Interrupted answers are retried.** An answer cut off midway, from Immich or the AI host, counts as a failed connection and is retried, like a timeout.
- **Failed assets get more chances.** After the library pass, assets that failed for a reason that may pass (a server error, an empty answer from the model, an AI host that refuses requests for a while) are tried up to three more times, after 1, 5 and 15 minutes. In `batch` mode the app exits after that.
- **Doubtful answers never overwrite.** If Immich's answer for an asset can't be read or is about something else, the asset counts as failed. It is not treated as having no description.
- **One instance per state directory.** A second one stops at startup instead of analyzing the same assets.
- **The API follows Immich's version.** From Immich 3.2 on, the new API is used (searches with `filter` and cursors, updates with `PATCH`), because Immich 5 is to drop the old one (page numbers, `PUT`); older servers get the old one. The log names the version and the API at startup and after an Immich update, and suggests an update if Immich is older than version 4. If the version can't be read, Immich's answers decide.
- **Deletions don't hide other assets.** From Immich 4 on, assets deleted while the library is being listed don't shift others out of the list. In older versions an asset can be missed that way until the next library pass.
- **Live Photos are described once.** Immich keeps their video half as a hidden asset without a thumbnail; it is left out.

## API key permissions

Create the key in Immich under *Account Settings → API Keys*. It needs:

| Permission | Why |
|---|---|
| `asset.read` | List assets and read their descriptions and metadata |
| `asset.view` | Download thumbnails (also `asset.download` for `fullsize`) |
| `asset.update` | Write the descriptions |
| `user.read` (recommended) | Show whose photo each log line is about, and find the admin for notifications |
| `notification.create` (optional, admin key only) | Only for [Immich notifications](#immich-notifications) |
| `album.read` (optional) | Only to find an album by its name in [try mode](#trying-models) |
| `queue.read` (optional, admin key only) | Only for [pausing for Immich's machine learning](#pausing-for-immichs-machine-learning). Before Immich 2.4 it is `job.read` |

The first three are checked at startup. A key that lacks one is reported and its assets are left out, because an analysis whose result can't be written is wasted. If no key has all three, the app stops.

## Several users

Immich only lets the owner of an asset change its description. To describe everyone's photos, give the app one key per user in `IMMICH_API_KEY`, separated by commas.

- Each asset is read and written with its owner's key. Assets shared with several users (partner sharing) are only processed once.
- If one key fails, for example because it expired or lacks a permission, the others keep working. At startup, the log shows how many assets each key found: with Immich 3.2+ those still to be described (`Immich key #2: 38 assets to describe listed`), otherwise, and with `all`, its whole library (`1038 assets listed`).
- Assets whose owner has no key here can't be written. If every key has `user.read`, they are left out from the start (the log says how many). Otherwise each costs an analysis and shows up as a failure.
- With `user.read`, log lines name the owner (`Finished processing: [Maria] 82e3…`), and the statistics at the end show totals for each user. The monitor's progress line and the end of each batch of new uploads show them per user too.

## Existing descriptions

Descriptions written by the app are wrapped in `[AI]...[/AI]`, so later runs can tell them apart from text a person typed in Immich. `IMMICH_ANALYZE_OVERWRITE_POLICY` decides which assets are analyzed:

| Existing description | `none` (default) | `missing-ai` | `all` | `all` + `PRESERVE_HUMAN` |
|---|---|---|---|---|
| empty | analyzed | analyzed | analyzed | analyzed |
| only human text | skipped | human text kept, `[AI]` block added | human text replaced | human text kept, `[AI]` block added |
| has an `[AI]` block | skipped | skipped | all of it replaced | only the `[AI]` block replaced |
| blocked by the provider | skipped | skipped | tried again | tried again |

In short:
- **Describe each photo once and never touch existing descriptions:** `none`.
- **Also describe photos that only have a human caption, and keep the caption:** `missing-ai`.
- **Redo all AI descriptions with a new model or prompt, and keep captions:** `all` with `IMMICH_ANALYZE_PRESERVE_HUMAN=true`.

Some providers refuse certain images for good (for example a `PROHIBITED_CONTENT` content-policy block). Such an asset gets the description `[AI] IMMICH-ANALYZE:BLOCKED: <reason> [/AI]`, so it isn't sent again on every run. To try it again, use `all` or delete that description in Immich.

## Trying models

Before a model or prompt goes over the whole library, `IMMICH_ANALYZE_MODE=try` shows what it makes of a few photos. It picks some from an album or a date range, spread over all that match, asks every model about the same photos, prints the answers next to each other with the time each took, and exits. Nothing is written to Immich, and photos that have a description are used too.

It can run inside the container that is already running, which carries on with its work:

```bash
podman exec \
  -e IMMICH_ANALYZE_MODE=try \
  -e IMMICH_ANALYZE_TRY_ALBUM="https://photos.example.com/albums/7f1e4a52-…" \
  -e IMMICH_ANALYZE_TRY_MODELS="qwen3-vl:4b-thinking-q4_K_M,gemma3:12b" \
  immich-analyze entrypoint.sh
```

```
INFO  Asset 1 of 5: IMG_2041.jpg, taken 2024-07-03
    http://immich-server:2283/photos/0b9e1f2c-…

    In Immich now: (no description)

    qwen3-vl:4b-thinking-q4_K_M (21s): A cat on a red sofa…

    gemma3:12b (9s): A tabby cat asleep…
INFO  Result of the trial:
    qwen3-vl:4b-thinking-q4_K_M: 5 of 5 described, 18s each on average
    gemma3:12b: 5 of 5 described, 8s each on average
    Nothing was written to Immich.
```

- All other settings apply as usual, so a prompt, a language, `IMMICH_ANALYZE_ENRICH_PROMPT` or a thumbnail size can be tried the same way: add it with another `-e`.
- For dates instead of an album, use `-e IMMICH_ANALYZE_TRY_FROM=2024-07-01 -e IMMICH_ANALYZE_TRY_TO=2024-07-31`. Both together work too.
- An album's name works as well, if a key has the `album.read` permission.
- All models must be on the AI hosts already (`ollama pull …`). One that isn't is reported and left out. The time of the first photo includes loading the model.
- With OpenRouter, every answer costs money: photos × models.

## Description language

Models answer in the language of the prompt, so the default gives English. `IMMICH_ANALYZE_DESCRIPTION_LANGUAGE=German` adds *Write the whole answer in German.* to the end of any prompt. Use the language you search in: Immich finds words in descriptions as they are written.

Small models may still slip into English, or write less in other languages; [try it](#trying-models) first. Descriptions that exist already stay as they are. To redo them, see [Existing descriptions](#existing-descriptions). A new language counts as a changed prompt, so an `all` pass starts over.

## Describing chosen photos over HTTP

With `IMMICH_ANALYZE_API_TOKEN` set, other programs can ask for certain photos, for example a script that describes an album again with a better prompt. In `combined` and `monitor` mode this comes on top of the usual work; in `api` mode the app does nothing else.

1. Make a token with `openssl rand -hex 32` and set it as `IMMICH_ANALYZE_API_TOKEN`.
2. Publish the port, if the other program isn't in the same container network: `PublishPort=127.0.0.1:8080:8080` in the `.container` file, or `ports: ["127.0.0.1:8080:8080"]` in Compose.
3. Send asset IDs, links copied from Immich, or both:

   ```bash
   curl http://127.0.0.1:8080/analyze \
     -H "Authorization: Bearer $TOKEN" \
     -d '{"asset_ids": ["0b9e1f2c-…"], "urls": ["https://photos.example.com/photos/5d2a7c90-…"]}'
   ```

The answer comes when all of them are done:

```json
{"results": [
  {"asset_id": "0b9e1f2c-…", "status": "analyzed", "description": "A cat on a red sofa…"},
  {"asset_id": "5d2a7c90-…", "status": "skipped"}
]}
```

| `status` | Meaning |
|---|---|
| `analyzed` | Described. The description is in Immich, and in the answer |
| `skipped` | It has a description that the overwrite policy keeps |
| `blocked` | The AI provider refuses this image for good; `error` has the reason |
| `in_progress` | An earlier request for it isn't done yet |
| `error` | Failed, see `error`. It isn't tried again unless you ask |

Two optional fields:

- `"overwrite_policy"`: `none`, `missing-ai` or `all`, for this request only. Use `all` to replace a description; whether human text in it is kept still depends on `IMMICH_ANALYZE_PRESERVE_HUMAN`.
- `"wait": false`: answers right away with status 202 and the list of accepted assets. An analysis takes a minute or more, so use this for more than a few photos, or if a proxy in between cuts off long requests.

Good to know:

- Photos asked for share `IMMICH_ANALYZE_MAX_CONCURRENT` with the library pass and the monitor and take turns with them, so a request doesn't wait for the whole library.
- Work goes on if the other program hangs up. A restart of the app drops it; ask again.
- While all AI hosts are down, requests wait for them (see `IMMICH_ANALYZE_MAX_RETRIES`).
- A request over the limit is refused as a whole: with status 413 if it alone asks for more than `IMMICH_ANALYZE_API_MAX_ASSETS`, and with 429 if there is no room right now. A wrong token gets 401, and a request that can't be understood 400. All of these come with `{"error": "…"}`.
- Links are only searched for the ID; the app never opens them.
- **Keep it in your own network.** The connection isn't encrypted, and whoever has the token can read and replace descriptions of every user whose key the app has. Behind a reverse proxy, use HTTPS.

## Prompt enrichment

With `IMMICH_ANALYZE_ENRICH_PROMPT=true`, the prompt also includes what Immich knows about the asset: date taken, place, camera, recognized people with their ages, tags, resolution, file type, and any human-written description. A previous `[AI]` block is never included. This usually gives more specific descriptions.

The date taken is the local time where the photo was taken (Immich's `localDateTime`, e.g. `2024-05-01 13:00 (local time)`), so the model doesn't mistake an afternoon photo for a night shot. Only when Immich has no local time is the UTC time used, and then it is labeled `UTC`.

Assets with many tags could make the prompt too long, so the tag line is limited to `IMMICH_ANALYZE_LIMIT_TAGS` characters (300). Tags that are only a date (`2024-03-15`, `2024/March`) are left out first, and tags are never cut in half. Only the prompt is affected; your tags in Immich are not changed.

## Immich notifications

With `IMMICH_ANALYZE_IMMICH_NOTIFICATIONS=true`, the app posts a notification to the bell in Immich's web UI when a pass over the library finishes:

- Each user whose photos got a description sees their own count, e.g. *391 of your photos and videos got an AI description (3 failed). The pass took 4h 05m.*
- The admin also sees the totals: *All users: 1203 described, 3 failed (Jane: 812, Maria: 391).*
- Nothing is sent if no photo got a description. New uploads picked up between passes don't send notifications.

Immich only lets admins create notifications. One key must therefore belong to an admin and have `notification.create`, and that key sends the notifications for everyone. Each key also needs `user.read`. At startup, the log says which key will send them, or warns that none can.

## Logs

Every line has a timestamp in your `TZ` time zone. The pass over the library counts down like this:

```
INFO  [ 84%] 100626/119085 (2h 38m, ETA: 6h 12m)
INFO      Finished processing: [Maria] 5d2a7c90-… (took 40s)
```

Every described or failed asset gets its own line. Assets that are skipped (most of the library after the first run) don't, so a restart doesn't print tens of thousands of lines. While the pass is only skipping, the progress line appears every 10 seconds. `RUST_LOG=debug` also shows a line for each skipped asset. That much output can go over the systemd journal's rate limit, which then drops lines; see [Troubleshooting](#troubleshooting).

New uploads are counted the same way, per batch of uploads, and the monitor says when it has nothing to do:

```
INFO  Monitor: detected 3 new asset(s) (3 in this run)
INFO  Monitor [ 67%] 2/3 (40s, ETA: 40s) - Jane Miller 1/2, Maria Miller 1/1
INFO      Finished processing: [Jane Miller] 0b9e1f2c-… (took 40s)
INFO  Monitor: Jane Miller: 2 successful, 0 failed, 0 skipped, 0 blocked (2 total)
INFO  Monitor: Maria Miller: 1 successful, 0 failed, 0 skipped, 0 blocked (1 total)
INFO  Monitor: all caught up, waiting for new uploads (checking every 10s, next check in 7s at 2026-12-14 16:47:01; next log update by 2026-12-14 17:46:54)
```

With several API keys, the progress line also shows how many of each user's uploads are done (`Jane Miller 1/2`), and when the batch ends the monitor prints one summary line per user. With a single key these are left out.

In monitor and combined mode, a heartbeat line is written whenever nothing else has been logged for `LOG_HEARTBEAT_MINUTES` (default 60, `0` turns it off; also `--log-heartbeat-minutes`), whether the monitor is idle or in the middle of a batch of uploads:

```
INFO  Monitor: heartbeat: idle, no new uploads for 1h 00m; still watching (checking every 10s, next check in 3s at 2026-12-14 17:47:01; next log update by 2026-12-14 18:46:58)
INFO  Monitor: heartbeat: still working, 2/5 done (checking every 10s, next check in 3s at 2026-12-14 17:47:01; next log update by 2026-12-14 18:46:58)
```

So unless the heartbeat is off, a longer silence means the container needs a look. At the end of a library pass, the app lists the failed and blocked assets (the first 100 of each), counts the described and skipped ones, and prints the statistics. The descriptions themselves are in Immich, and `RUST_LOG=debug` lists everything that was left out. Bursts of more than 50 new uploads show skips in the progress line only, like the library pass. `RUST_LOG=debug` adds request details. API keys are never logged: if an AI server quotes yours in an error message, it is replaced with `[redacted]`. An indented line belongs to the message above it.

## Failing hosts and shared GPUs

Each AI host has its own circuit breaker. After `IMMICH_ANALYZE_BREAKER_FAILURE_THRESHOLD` failures in a row (errors, timeouts, no connection), the host is paused, for 60 s at first and longer each time, up to 10 min. Then one test request decides whether it is back. A "too many requests" (429) answer only pauses the host for as long as the host asks, and never counts as a failure. If every host is paused, the app waits instead of sending requests anyway, and it still reports healthy while waiting.

Now and then a single image makes a model server crash or time out every time. After 5 failed rounds the app therefore sends the host a short text request. If that works, the image is the problem: it is set aside so the rest can go on, and tried again later like any other failed asset. If it doesn't, the host is down and the app keeps waiting.

**If the model runs on a local GPU that other apps also use** (Ollama, llama.cpp, or a LiteLLM proxy in front of them), the timeout also counts time spent waiting in the model server's queue. To avoid pausing a host that is only busy:

- set `IMMICH_ANALYZE_MAX_CONCURRENT=1`, since extra requests only wait in the model server's queue.
- set `IMMICH_ANALYZE_TIMEOUT` to your slowest single analysis plus the longest request another app might put in front of it (e.g. `900`). Make sure any proxy in between allows at least as long.

With OpenRouter, the defaults are fine.

### Pausing for Immich's machine learning

If Immich's own machine learning runs on the same GPU, set `IMMICH_ANALYZE_WAIT_FOR_SMART_SEARCH=true`. Before each analysis, the app then checks Immich's Smart Search, face detection and OCR queues, and waits until they have nothing left. An analysis already running is finished first.

- It needs the key of an Immich admin with the `queue.read` permission, as only admins may see the queues. At startup the log says that analysis will pause, or that no key may read the queues; without one, the app works as if this were off.
- Jobs waiting in a queue you have paused in Immich don't count; they could wait forever.
- While it waits, the queues are checked every `IMMICH_ANALYZE_SMART_SEARCH_POLL_INTERVAL` seconds, and the log says so every 5 minutes. The time counts toward `took …` in the log line of that asset.
- If Immich can't be asked, analysis goes on. During a pause, 10 failed checks in a row end it.

## Troubleshooting

- **Nothing gets described:** check the key permissions, and that `curl $IMMICH_API_URL/api/server/ping` answers `pong` from inside the container's network.
- **`Immich key #… lacks the permission …` at startup:** edit the key in Immich (see [API key permissions](#api-key-permissions)) and restart.
- **A key shows `0 assets to describe listed`:** everything of that user is described already. With `0 assets listed`, the user has no assets.
- **Model not found at startup:** check the model name against `curl http://ollama:11434/api/tags` (Ollama) or the server's model list.
- **"Immich sent an AVIF original":** AVIF can't be read. Only `IMMICH_ANALYZE_THUMBNAIL_SIZE=fullsize` can get one; use `preview` or `thumbnail`. JPEG, WebP, JPEG XL, PNG, GIF and BMP all work.
- **Slow analysis:** keep the `thumbnail` size. If descriptions miss detail, try `IMMICH_ANALYZE_THUMBNAIL_SIZE=preview` with `IMMICH_ANALYZE_MAX_IMAGE_SIZE=1024`.
- **Hosts keep getting paused:** see [Failing hosts and shared GPUs](#failing-hosts-and-shared-gpus).
- **`another immich-analyze is using it` at startup:** two containers share one state volume. Stop one, or give each its own.
- **`Cannot use state directory` at startup:** the volume isn't writable by the container user (10001). A new named volume gets the right owner automatically; for a bind mount, run `podman unshare chown 10001:10001 <dir>` (rootless Podman) or `chown 10001:10001 <dir>` (Docker).
- **`Immich's clock is …s ahead of/behind this container's`:** harmless for new-upload detection, which uses Immich's clock, but log timestamps and Immich's differ. Check NTP on both hosts.
- **Need more detail:** run with `RUST_LOG=debug`.
- **The log stops partway and the summary is missing:** the systemd journal (Podman's default under Quadlet, and where `podman logs` and Dozzle read from) drops lines from a service that logs more than about 10,000 lines in 30 seconds. `journalctl --since today | grep -i suppressed` shows whether that happened. Add `LogRateLimitIntervalSec=0` to the `[Service]` section of the `.container` file to switch the limit off for this service.

## Development

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -Dwarnings
cargo test
tests/entrypoint_test.sh
```

The **CI** workflow runs the same checks on every pull request and also builds the image.

To publish an image, push a `v*` tag. The **Docker** workflow builds amd64 and arm64 and pushes one multi-arch tag. It can also be started by hand from the Actions tab to rebuild an existing tag.

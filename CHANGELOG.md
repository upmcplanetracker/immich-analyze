# Changelog

Breaking changes and security fixes, newest first. For everything else, see the [releases](https://github.com/upmcplanetracker/immich-analyze/releases).

## v1.7.2

No breaking changes, and the app works as before.

- The base images are pinned to a digest, so a new build can't pick up a changed one unnoticed. Dependabot proposes the updates.
- Dependabot waits a week before it proposes a new version, because hijacked releases are usually found within days. Security updates do not wait.

## v1.7.1

No breaking changes, and the app works as before.

- The weekly issue "The original has changed" no longer comes back after you closed it, just because a bot committed something to the original.
- The tests use made-up names and addresses.

## v1.7.0

No breaking changes. Nothing changes unless you use the new settings.

**New**

- **Try models first.** `IMMICH_ANALYZE_MODE=try` describes a few photos of an album or a date range with one or more models, prints the answers next to each other with the time each took, and writes nothing. It can run inside the running container. See [Trying models](docs/CONFIGURATION.md#trying-models).
- **Description language.** `IMMICH_ANALYZE_DESCRIPTION_LANGUAGE=German` asks for descriptions in German, whatever the prompt. See [Description language](docs/CONFIGURATION.md#description-language).

## v1.6.2

No breaking changes, and the app works as before.

- Documentation: `LOG_HEARTBEAT_MINUTES` was missing from the settings tables. Examples use made-up names. Compared with the original again: nothing new since December 27.

## v1.6.1

No breaking changes, and the app works as before.

- A weekly Trivy scan of the dependencies and the image now runs on GitHub, so new vulnerabilities are noticed between releases.

## v1.6.0

No breaking changes, and both new features are off by default.

**New**

- **Describe chosen photos over HTTP.** With `IMMICH_ANALYZE_API_TOKEN` set, other programs can send asset IDs or Immich links to `POST /analyze` and get the descriptions back. `IMMICH_ANALYZE_MODE=api` does only that. See [Describing chosen photos over HTTP](docs/CONFIGURATION.md#describing-chosen-photos-over-http).
- **Pause while Immich's machine learning is busy.** With `IMMICH_ANALYZE_WAIT_FOR_SMART_SEARCH=true`, analysis waits until Immich's Smart Search, face detection and OCR queues are empty, for when both use the same GPU. It needs an admin's key with `queue.read`. See [Pausing for Immich's machine learning](docs/CONFIGURATION.md#pausing-for-immichs-machine-learning).

## v1.5.9

No breaking changes. When the app stops because of an error, the reason is now a normal log line with time and level; it was a second, differently formatted `Error: …` line before.

**Security**

- An API key could end up in the log if an AI server or proxy quoted the key it refused: its answer was logged as it came. Your Immich and AI keys are now replaced with `[redacted]`. If you have shared logs that show your key this way, change it.
- An Immich user name or a server's error message with a line break in it could fake a log line, and one with terminal codes could clear the screen. Extra lines are now indented, and such codes are left out.
- An error page from an AI server was logged in full with every retry. Only the first 500 characters are now.

**Fixed**

- With `IMMICH_ANALYZE_THUMBNAIL_SIZE=fullsize`, portrait photos could reach the model sideways, because phones store them that way and note the rotation separately. They are turned upright first. `thumbnail` and `preview` were always fine.

## v1.5.7

No breaking changes.

**New**

- JPEG XL thumbnails can be read. Immich 4 can use the format for its thumbnails and previews (**Administration > Settings > Image Settings**); every photo failed with it before.

**Security**

- Five libraries with published security advisories were updated: `h2` (RUSTSEC-2026-0258, a server could keep a connection busy with empty frames), `quinn-udp`, `crossbeam-epoch`, `webpki-root-certs` and `anyhow`.
- Image decoders and encoders this program never needs are no longer built in.
- Text in a photo could make the model write a nested marker such as `[/[/AI]AI]`, which became a real `[/AI]` and ended the AI block early. The rest then counted as text you wrote.

## v1.5.6

**Breaking**

- **Redirects from Immich to another host are refused.** If `IMMICH_API_URL` redirects to a different host name, from https to http, or with a 303, requests fail and the log names the address to use. Set `IMMICH_API_URL` to that address. A redirect on the same host, such as http to https, still works.

**Security**

- The Immich API key was sent along to whatever host `IMMICH_API_URL` redirected to.
- A login in an AI host's URL (`http://user:password@host`) is masked in the logs. It was logged with every request; if you use one and have shared logs, change that password.

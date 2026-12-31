# Immich Analyze

Writes AI descriptions for the photos and videos in your [Immich](https://immich.app) library, so you can find them with Immich's search. It uses a vision model served by **Ollama**, a **llama.cpp server**, or **OpenRouter**, and works entirely through the Immich API.

> **Fork of [timasoft/immich-analyze](https://github.com/timasoft/immich-analyze).** Thank you to [timasoft](https://github.com/timasoft), who designed and built the application this fork is based on and released it as free software. This fork is maintained independently: changes aren't sent upstream and upstream releases aren't merged, so please report problems with it here.

> [!WARNING]
> **AI-written code.** I am not a programmer and don't understand Rust. The changes in this fork were 100% coded by Claude (Anthropic's AI). I take no credit for the code, so please review it with that in mind.

## Quick start

Tested with Immich 4.x.

You need a running Immich, an Immich API key ([permissions](docs/CONFIGURATION.md#api-key-permissions)) and a vision model. Add this to your Immich `docker-compose.yml`, with `IMMICH_API_URL` and `IMMICH_API_KEY` in `.env`:

```yaml
services:
  immich-analyze:
    image: ghcr.io/upmcplanetracker/immich-analyze:latest   # linux/amd64, linux/arm64
    container_name: immich-analyze
    restart: unless-stopped
    env_file:
      - .env
    environment:
      - TZ=America/New_York
      - IMMICH_ANALYZE_INTERFACE=ollama   # or llamacpp, openrouter
      - IMMICH_ANALYZE_HOSTS=http://ollama:11434
      - IMMICH_ANALYZE_STATE_DIR=/state   # lets a restart resume instead of starting over
    volumes:
      - immich-analyze-state:/state

volumes:   # add to the file's existing top-level volumes: section
  immich-analyze-state:
```

Then run `docker compose up -d immich-analyze`. For rootless Podman, a ready-to-use Quadlet is in [`podman/`](podman/immich-analyze.container) (setup in the [docs](docs/CONFIGURATION.md#rootless-podman-with-quadlet-recommended)).

Invalid settings (a misspelled switch value, a non-number, a `0` where at least 1 is needed) stop the container with a message instead of being ignored.

## Documentation

Breaking changes are in **[CHANGELOG.md](CHANGELOG.md)**, everything else is in **[docs/CONFIGURATION.md](docs/CONFIGURATION.md)**:

- [Changes from original repo](docs/CONFIGURATION.md#changes-from-original-repo)
- [How it works and operating modes](docs/CONFIGURATION.md#how-it-works)
- [Install: Podman Quadlet, Compose, building from source](docs/CONFIGURATION.md#install)
- [Restarts, state and clocks](docs/CONFIGURATION.md#restarts-state-and-clocks)
- [All settings](docs/CONFIGURATION.md#settings)
- [Trying models](docs/CONFIGURATION.md#trying-models) on a few photos before the whole library
- [Describing chosen photos over HTTP](docs/CONFIGURATION.md#describing-chosen-photos-over-http)
- [Several users](docs/CONFIGURATION.md#several-users) and [existing descriptions](docs/CONFIGURATION.md#existing-descriptions)
- [Troubleshooting](docs/CONFIGURATION.md#troubleshooting) and [development](docs/CONFIGURATION.md#development)

## License

[GPL-3.0-or-later](LICENSE), for both the original code (© timasoft and contributors) and the changes made here since November 2026. The GPL requires a fork to keep the same license.

## Hobby project

I'm a hobbyist. This isn't meant for sale, and I never intend to make money from this fork. No thanks needed: I'm not doing this for attention.

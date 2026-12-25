# Changelog

Breaking changes and security fixes, newest first. For everything else, see the [releases](https://github.com/upmcplanetracker/immich-analyze/releases).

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

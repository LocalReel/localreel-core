# WebDAV storage provider

Read-only WebDAV storage provider for LocalReel. The plugin speaks the sidecar
protocol and maps `PROPFIND`/`GET` against a configured WebDAV base collection to
the host's storage contract (`stat`, `list`, `read`). Object URIs are the full
HTTP(S) URLs of the remote objects.

The crate depends only on `localreel-plugin-sdk` among LocalReel crates; it does
not link the host runtime, kernel, database or storage registry.

## Configuration

The sidecar receives JSON in `LOCALREEL_PLUGIN_CONFIG`:

```json
{
  "base_url": "https://nas.local/dav/library",
  "username": "reader",
  "password": "secret"
}
```

- `base_url` is required, must be an `http://` or `https://` URL, and must be
  the collection exposed to LocalReel. Trailing slashes are trimmed.
- `username`/`password` are optional; when a username is present the plugin
  sends HTTP Basic authorization.
- Object URIs outside `base_url` (or its sub-paths) are rejected before any
  request is made, with the error text
  `uri is outside the configured WebDAV base: <uri>`.

## Sidecar protocol

`webdav-plugin` uses the SDK's `run` entry point: it binds loopback, prints the
`ready` line with its port, checks `LOCALREEL_PLUGIN_TOKEN`, and serves
`/v1/health`, `/v1/stat`, `/v1/list`, `/v1/walk` and `/v1/read`. An empty `read`
(`len = 0`) returns immediately without contacting the server.

## Build and stage a package

The repository's `manifest.json` uses the old `.lrplug` v1 layout (`id = webdav`,
`version = 0.1.0`, `kind = storage`, entry `bin/webdav-plugin.exe`,
`permissions = ["network"]`).

```powershell
# Windows: stages pkg/manifest.json and pkg/bin/webdav-plugin.exe
.\build.ps1
```

```sh
# Unix: stages pkg/manifest.json and pkg/bin/webdav-plugin; the staged manifest
# is rewritten to the extensionless binary name.
./build.sh
```

Both scripts run `cargo build --release --locked --offline -j 1` and honour
`CARGO_TARGET_DIR`. Pack the staged directory with the public plugin CLI:

```sh
localreel-plugin-cli pack pkg --out dist/webdav.lrplug
localreel-plugin-cli inspect dist/webdav.lrplug
```

## Tests

`cargo test -p localreel-plugin-webdav --locked --offline -j 1` runs the unit
tests plus offline loopback tests in `tests/webdav_behavior.rs`. The tests start
a minimal mock WebDAV server on `127.0.0.1` (standard library only) and freeze
the request shapes and error/range semantics of the original implementation.

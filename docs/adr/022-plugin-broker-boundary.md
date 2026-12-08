# ADR 022 — the plugin broker's trust boundary

Status: accepted. Reviewed while preparing 0.5.23.

## The question

`/api/v1/plugin-broker/*` sits in the unauthenticated router, because a sidecar
process has no browser session. That makes it the one place where "who is
allowed to call this" is answered by hand, so it is worth writing down what
actually guards it. The audit below was done by reading the code and the tests,
not by probing a running host.

## What guards each endpoint

| Endpoint | Guard |
| --- | --- |
| `fetch` | `x-localreel-plugin` token → live runtime, then the `net.fetch` grant |
| `fs` | same token, then the plugin's granted roots |
| `catalog` | same token, then the `catalog` grant |
| `schedule` | same token, then the `schedule` grant |
| `blob` (put/get/delete) | same token; blobs are per-plugin and quota'd |

The token is `Uuid::new_v4()` per run, held by the child and compared against
the runtime the host is currently supervising (`PluginHost::authenticate`). A
stopped or crashed plugin therefore has no working token: the map entry goes
away with the runtime.

## The parts that carry real risk

**Filesystem access.** A plugin names a `file://` URI and the host resolves it.
The path is canonicalised before comparison, compared against canonicalised
grant roots with a separator check (so `/media-other` is not inside `/media`),
and on Windows the *opened handle's* final path is re-verified — the check
happens after the open, so a symlink swapped in between resolve and read does
not get through.

**Outbound requests.** `net.fetch` enforces the host allowlist, method and byte
cap, then resolves the destination and rejects loopback, private, link-local,
multicast, documentation, CGNAT and IPv6 unique-local addresses. Redirects are
followed under the same policy. There is a test-only escape (`allow_private`)
that exists so the loopback fixture can be fetched, and it is not reachable from
configuration.

**Blob names.** Stored in SQLite, never mapped to a filesystem path, and the name
is rejected if it is empty, too long, or contains `/`, `\`, `.` or `..`.

## What this ADR does not claim

The audit covers authentication, both brokers' scope checks and the blob store.
It does not cover: whether a plugin can exhaust the host with many concurrent
requests (rate limits exist but were not exercised), the Windows job-object
lifetime rules, or what a plugin can reach through its own sandbox. Those are
separate questions and should not be read as cleared by this note.

## Consequence

No change. The point of writing it down is that the next person asking "is the
broker safe?" starts from the table above instead of from nothing.

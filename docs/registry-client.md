# Official registry client contract

The checked-out client recognizes one registry base:
`https://dusty.blurskye.dev/registry/v1`. The client never follows redirects,
uses no environment proxy, and rejects URLs escaping that exact HTTPS
scheme/host/port/path prefix. Configurable mirrors are unsupported. This is an
implemented client contract, not evidence that a public registry service or
publisher programme is deployed or reachable.

The current API manifest reports `package_network = official-https-no-redirect-v1`.
In-app `package.registry.search` and `.show` are explicit network actions;
`package.registry.install` additionally requires the workspace to be trusted and is
blocked by safe mode. Registry and plugin code cannot grant trust; only the user's
answer to the trust prompt or `:trust` does. The application has no automatic startup
update.

## Endpoints consumed

- `GET packages/search?q=QUERY&limit=N`, `Accept: application/json`
- `GET packages/PUBLISHER/NAME/VERSION`, `Accept: application/json`
- `GET packages/PUBLISHER/NAME/VERSION/artifacts/FILE`,
  `Accept: application/wasm`

Search and release metadata use schema `1`. Release metadata names the publisher,
package, and version, and says whether the release was withdrawn. It includes the
download path for that version, the SHA-256 checksum, and the typed package and plugin
capability manifests. The package ID must be `publisher/name`. Repeated version,
checksum, and source fields must agree. Dusty won't install a withdrawn release.

Publisher and package names use 1–128 ASCII letters, digits, dashes, or underscores.
A version uses 1–128 ASCII letters, digits, dots, dashes, or plus signs. Dusty doesn't
parse SemVer. Search terms must contain 1–256 bytes and no control characters.
Descriptions may contain up to 4,096 bytes and no control characters. Search replies
have a maximum number of results. Downloads must stay under
`packages/PUBLISHER/NAME/VERSION/artifacts/` on the official registry address.

Dusty checks the HTTP status and exact media type and rejects redirects. If
`Content-Length` is present, it must appear once, be readable, and be within the
limit. Dusty also reads at most `maximum + 1` bytes to detect an oversized response.
It verifies each download's SHA-256 checksum before preparing the package. Every
request uses the same connection and overall timeouts. Metadata and downloads have
separate size limits. If the queue is full or the worker has stopped, Dusty cannot
start the request. The client reports the specific cause of a failure. A failed
request never starts an install.

## Application defaults

Dusty uses `RegistryPolicy::default()`. It does not read a `[packages.registry]`
settings section. You cannot change the registry address or allow redirects.

- A connection has 5 seconds to open. The whole request has 30 seconds.
- Metadata can use up to 1 MiB and downloads can use up to 64 MiB.
- The cache holds up to 512 MiB or 4,096 entries, whichever comes first.
- A search returns up to 100 results. The request queue holds up to 8 requests.

The library can read the cache offline. The application always uses
`offline = false` and doesn't expose an offline setting.

## Cache and offline behavior

Dusty names saved responses using the SHA-256 hash of the URL. Each response has a
separate SHA-256 checksum file. Both must be regular files. On Unix the cache
folder and new files are accessible only to their owner. Dusty won't use saved
data if the folder is unsafe, either file is missing, a path is a symbolic link,
the bytes have changed, or the cache is over its limits.

Dusty checks both destinations before replacing either file. It writes new
temporary files, flushes them to disk, renames them into place atomically, and
then flushes the folder. It removes old entries to stay within the file-count
and size limits. Offline requests use only saved responses that pass these
checks. If none is available, Dusty reports that the response isn't cached.

## Making an install active

Registry schema 1 includes a JSON package description and the schema-1 plugin
TOML manifest. It does not include or imply `dusty-package.toml` schema 2.
See the [current SDK](plugin-sdk.md#current-package-and-lock-formats) for the
package and version-1 lock formats.

Dusty puts the download in the immutable package store and validates it with the
production 0.2 Component host. The package worker prepares an in-memory token.
It does not change the active package list. Dusty asks the plugin worker to load
the plugin. Only a `Loaded` event commits the token and switches the lock
atomically. Failure or exit before the switch leaves the previous lock active.

At startup, Dusty checks the manifests against the checksums in the saved lock
before loading them. If a plugin fails to load, Dusty unloads just that attempt
and tries the last verified package list once. Late replies from a canceled
load can't finish the install or affect a replacement with the same ID. If
the queue is full, Dusty treats the canceled load as inactive and waits to send
its disable request before loading a replacement with the same ID. The queue
capacity limits current loads and pending disable requests. If the worker stops,
Dusty drops unfinished installs and removes their commands. An explicit remove
or rollback starts a new, single attempt to apply the package list. If Dusty
can't queue a rollback, it reports the failure.

## Explicitly absent

This client does not implement registry-server namespace enrollment,
publisher signing, moderation, advisory generation, artifact publication,
mirrors, background updates or authenticated advisory/yank feeds. SHA-256
proves downloaded-byte integrity against the received metadata; without an
authenticated publisher/service signature it does not prove publisher identity.
Direct Git network transport is also not implemented and never shells out to a
Git CLI. The target 0.3 package, permission/grant, provider/service and release
contracts remain unavailable through this schema-1 client.

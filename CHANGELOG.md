Changelog
=========

## v1.16.1

### Changes

* Diffing a single commit now costs what that commit changed rather than what the repository holds. Every write (file, folder, move, order, reorder, revert and rollback) is about ten times faster on repositories holding tens of thousands of files, and so are the commit detail route (`GET /v1/:collection_id/:tenant_id/commits/:sha`) and the commit listing route with `include_statistics=true`.
* Date-filtered file listings (`include_date_from` / `include_date_to`) now date files by comparing the directories that hold them instead of diffing whole repositories, so they answer in a fraction of the time on large repositories and long histories.
* The commit listing route with `file_path` walks history faster, notably on repositories holding many files.
* History walks of one repository — the commit listing route with `file_path`, and date-filtered file listings — now run one at a time per repository. Concurrent walks of the same repository used to slow each other down until none finished within `limits.read_maximum_ms`. A walk waiting its turn counts against that same budget and answers `504` if the budget runs out first. Other reads never wait.
* Directories holding more than about eighty entries are now cached in memory once read, so reads, batch reads, listings and history walks inside large directories no longer parse those directories again on every lookup.
* Background maintenance no longer holds a repository's write lock while it builds its consolidated pack, so writes to that repository go on during the pass instead of waiting for it, which took tens of seconds on long histories. It still holds the lock throughout when `maintenance.destructive_prune` is enabled.
* Writing a directory's file order (`PUT /v1/:collection_id/:tenant_id/order/*path`) now validates large orders in milliseconds, where an order of tens of thousands of entries used to take minutes.

### Bug Fixes

* Fixed the commit detail route (`GET /v1/:collection_id/:tenant_id/commits/:sha`) returning an empty `diff` for every file but one among files of identical content changed in the same commit, with all of their diffs attached to that one file. Large commits, such as moves of thousands of files, now also return their detail in seconds instead of minutes.

## v1.16.0

### Breaking Changes

* ⚠️ Every read of a tenant (each `GET` under `/v1/:collection_id/:tenant_id`, and `POST /v1/:collection_id/:tenant_id/batch/files/read`) now runs under an execution budget of ten seconds, configured by the new `limits.read_maximum_ms` key. A read that spends it stops working and answers `504` instead of running to completion however long that takes. A date-filtered file listing is the exception: it answers `200` with `partial: true` when the budget runs out first. Set the key to `0` to turn the budget off and keep the previous behaviour. Writes have no budget.

### New Features

* Added the `limits.read_maximum_ms` configuration key (default `10000`, `0` to disable), the execution budget of one tenant read.

### Changes

* The commit listing route (`GET /v1/:collection_id/:tenant_id/commits`) no longer reads a repository's whole history before answering: a page now costs the commits up to and including that page, rather than the entire history on every request. Date-filtered file listings using `include_date_type=updated` likewise stop reading history as soon as every file is dated. The order of commits is unchanged.
* Updated all dependencies to latest.

## v1.15.4

### Changes

* File dates (`include_updated_at` / `include_created_at` on the read file route, and `include` on the batch read files route) are now recorded when files change rather than computed from history when read: every commit githttp-fs makes stores the dates of the files it changed in a per-directory `.dates.json` index, in that same commit. Reading a date now costs one small read of the file's directory index, however large the repository's history, instead of a commit-history walk that slowed down sharply on large repositories.
* A requested date that is not recorded is now returned as `null` instead of being computed. Content written before upgrading has `null` dates until its next change, after which its `created_at` stays `null`, since its creation was never recorded. Files committed to a repository by anything other than githttp-fs are not recorded either.
* `.dates.json` is a new reserved file name, invisible to every `/files` route like `.order.json`: it cannot be written, moved onto or read through the API, never appears in a commit's detail or statistics, and never triggers a webhook.

## v1.15.3

### Changes

* Reading a file's `updated_at` without its `created_at` (on the read file and batch read files routes) no longer runs rename detection on the commit that last touched the file, so it now costs tree lookups only, even when that commit created or moved the file.

## v1.15.2

### New Features

* Added an `include` object to the batch read files route (`POST /v1/:collection_id/:tenant_id/batch/files/read`) body, holding the `updated_at` and `created_at` booleans (each defaulting to `false`) — nested the same way `seek` is. They carry the same meaning as the read file route's `include_updated_at` / `include_created_at` and add `updated_at` / `created_at` at the end of every found file's entry. All the files of a batch are dated by one shared history walk, so a batch costs what its oldest answer costs rather than one walk per file.

## v1.15.1

### Bug Fixes

* Fixed the macOS release binaries failing to build, since GitHub retired the `macos-14` runner image they were built on; they are now built on `macos-26`.

## v1.15.0

### New Features

* Added the `include_updated_at` and `include_created_at` options to the read file route (`GET /v1/:collection_id/:tenant_id/files/*path`), both defaulting to `false`. They add the file's `updated_at` (the date of the last commit that changed or moved it) and `created_at` (the date of the commit that created it, following moves back to the original file) at the end of the response. Each is read from commit history rather than from the tree, so it is opt-in: `updated_at` stops at the file's last change, while `created_at` walks back to the file's creation.
* Release binaries are now also built for macOS.

### Changes

* Replaced the Paw API client file with an OpenCollection collection (`dev/opencollection/`, opened with Bruno), covering every route with its parameters, response assertions, and Local and SSH Tunnel environments for both the master and the replica.
* Removed the unused `tower-http` dependency.
* Updated all dependencies to latest.

## v1.14.0

### New Features

* File listings using `apply_order_index=true` now report each entry's `position` in its directory's stored order, or `-1` when the entry is not explicitly ordered. The field is omitted when ordering is not requested, and reuses the indexes already read for sorting without additional Git reads.

## v1.13.0

### New Features

* Added the `file_paths` option to the file listing route (`GET /v1/:collection_id/:tenant_id/files`), narrowing a listing to exactly the paths it names — a bare path or a JSON-array string of paths, each relative to `prefix_path` when one is set. A path the repository does not hold is left out of the result rather than erroring, so the option doubles as a bulk existence check, and naming a folder returns its whole subtree. It cannot be combined with `file_name_starts_with` (`400`), and it is the cheapest listing mode: one tree lookup per path, nothing else walked.

## v1.12.0

### Breaking Changes

* ⚠️ A date-filtered file listing (`include_date_from` / `include_date_to`) now walks commit history under a safety timer of ten seconds, configured by the new `limits.date_filter_maximum_ms` key. A listing that exhausts it answers `200` with the entries it had dated by then and the new `partial` response field set to `true`, instead of walking to completion however long that takes. Set the key to `0` to turn the timer off and keep the previous, always-exact behaviour.
* ⚠️ A date-filtered file listing combined with `maximum_depth` now returns the directories sitting at the depth limit, as childless stubs, whenever the subtree below one holds a file inside the date window — previously every such directory was dropped, so a depth-limited date filter answered with files only. A directory whose subtree holds nothing in the window is still pruned. Deciding that requires walking below the depth limit, so a depth-limited date filter now costs what an unlimited one costs.

### New Features

* Added the `limits.date_filter_maximum_ms` configuration key (default `10000`, `0` to disable), a safety timer on the commit-history walk a date-filtered file listing runs.
* Added a `partial` field to the file listing response, `true` when the answer is short because that safety timer ran out, and `false` on every other listing. Unlike `has_more`, it means asking again will not return the missing entries.

### Changes

* A date-filtered file listing scoped with `prefix_path` now diffs each commit inside that prefix alone rather than in full, so a repository whose history spreads over many sibling directories no longer pays for the ones the listing never looks at. On a repository of 8 700 commits holding one sub-tree per locale, a listing scoped to one locale's articles went from 32 s to 1.8 s.
* A replica now reports its own `replication.poll_interval_secs` to its master, which sizes the silence that makes it call that replica `degraded` from it (bounded to between two and fifteen minutes) instead of from a fixed two-minute threshold. Raising a replica's poll interval therefore no longer turns a healthy replica into an alert.

## v1.11.4

### Changes

* Hook replays (`POST /v1/:collection_id/:tenant_id/batch/replay/hook`) now deliver their events in tree order, top down: a folder's own files first, then each of its sub-folders in turn, each finished before its next sibling begins, with hidden (dot-prefixed) entries leading inside each folder. A receiver is therefore never told about a file before the files of the folders above it. This holds in both directions and whatever order the `files` list was sent in; events were previously delivered in the order of that list, or in git's depth-first name order when it was omitted, which could deliver a deeply nested file before a file of one of its parent folders.
* The `order.updated` events closing a hook replay are now delivered top down as well: the repository root first, a directory before its sub-directories, hidden directories leading.
* Updated all dependencies to latest.

### Bug Fixes

* Fixed reads answering a raw `500` when they raced a tenant being created, deleted, or first synced on a replica: a repository now appears and disappears in one atomic step, and a read whose tenant is deleted while it runs answers `404`.
* Fixed a replica recording a repository's new head only after checking its working tree out, which left its listing — and any replica chained to it — behind its own reads for the length of that checkout, and could let a late sync record its head over a newer one.

## v1.11.3

### Changes

* Auto-generated commit messages for order writes (`PUT` and `DELETE` on `/order`, and `POST .../reorder`) now use the `reorder:` prefix instead of `order:`, and the reorder route no longer appends the entry's position (formerly `order: docs/intro.md -> 2` or `order: docs/intro.md -> unlisted`, now `reorder: docs/intro.md`).
* Auto-generated commit messages for file and folder moves now separate source and destination with `→` instead of `->`, e.g. `move: docs/old.md → docs/new.md`.

## v1.11.2

### Changes

* Auto-generated commit messages for order writes (`PUT` and `DELETE` on `/order`, and `POST .../reorder`) now all share the `order:` prefix, e.g. `order: docs/guides` or `order: docs/intro.md -> 2`, replacing the former `order update:`, `order delete:` and `order position:` prefixes.
* Updated all dependencies to latest.

## v1.11.1

### New Features

* Added the `server.checkout_files` configuration key (default `true`), which controls whether each tenant's files are kept on the working tree; turning it off saves the uncompressed size of all content, as nothing githttp-fs serves reads those files.
* Added the `server.checkout_files_autoheal` configuration key (default `false`), which checks every tenant out to its HEAD at startup, writing files that are missing on disk and removing files HEAD no longer names — what makes turning `checkout_files` back on retroactive.

### Bug Fixes

* A replica now mirrors its working tree like a master does: each landed pack checks the repository out to its new HEAD, so `ls` shows the same files on either node and `git status` is clean on both. A failed checkout is logged and never fails the sync.
* A replica restarting now reconnects its notification stream immediately instead of being refused for up to two heartbeats: the master releases a node id as soon as the peer's socket dies, and a `node_id_collision` issue is only raised once a refusal has persisted.

## v1.11.0

### New Features

* Added read-only replication: a node can run as a `master` (serving replicas) or a `replica` (following a master), configured with a new `[replication]` section. Replication is pull-based, replicas dial out to the master, can chain behind another replica, and never accept content writes (a write to a replica answers `423`).
* Added a dedicated replication HTTP server on its own port (default `5356`), guarded by `replication.secret` and serving `/_replication/{state,health,events,:collection_id/:tenant_id/pack}`.
* Added public (unauthenticated) health routes: `GET /v1/_health/status` reports the process name, version, role, writability and uptime with no I/O; `GET /v1/_health/replication` reports the replication picture (role, master health, every replica and its `sync` verdict, and an `issues` list) on every node, including standalone ones.
* Added a `replica` object to the `GET /v1` response on replicas, reporting bootstrap state, stream connectivity, last reconcile time, pending repositories and a one-word `sync` verdict.
* Added the `maximum_packs` maintenance option, which runs the maintenance pass immediately once a repository holds that many packfiles (meant for replicas).

### Changes

* A replica never destroys its own data on its own: a repository whose history is ahead of, or diverged from, its master's is kept, served and locked out of replication with a reported issue, and a master listing that would delete more than half of a replica's repositories is refused (`deletion_guard`).
* Every timestamp in an API body is now an RFC 3339 date-time (`2026-06-16T10:00:00Z`), including the new health and replication bodies.
* The shipped `config.toml` is now a standalone node (no `[replication]` section); `config.master.toml` and `config.replica.toml` are provided separately for running both roles side by side.

## v1.10.2

### Changes

* Hook replays now also re-dispatch one `order.updated` event per in-scope directory holding an order index, delivered after all file events, so a downstream order table is reconciled along with the files.
* Added Debian package installation instructions.

## v1.10.1

### Changes

* Auto-initialize the order index when changing the position of a file and the index is not yet initialized.
* Do not include hidden files by default in the order index (make it opt-in).

## v1.10.0

### New Features

* Added batch route to replay Web Hooks (allowing for full re-synchronization to target database).

## v1.9.1

### New Features

* Added `/reorder` route on files to re-order using a numerical position.

### Changes

* Return order position in read file route.

## v1.9.0

### New Features

* Added routes to manage file ordering in listings.

## v1.8.0

### New Features

* Added recursive file move, delete and directory exist check arguments.

### Changes

* Web Hook payloads now carry `collection_id` alongside `tenant_id`.

## v1.7.0

### New Features

* Added commit rollback route.

## v1.6.0

### New Features

* Added `include_date_from`, `include_date_to` and `include_date_type` options to file listing route.

### Changes

* `file_name_starts_with` now also accepts an array of prefixes.

## v1.5.1

### New Features

* Added `file_name_starts_with` option to file listing route.

## v1.5.0

### New Features

* Added changed files reporting in commits history routes.

## v1.4.0

### New Features

* Added file and directory count statistics route.

## v1.3.0

### New Features

* Added `include_hidden_files` option to file listing route.
* Added per-file seek overrides to batch file read route.

## v1.2.0

### New Features

* Implemented `seek_` options in the read file route, to filter returned content.
* Added batch file read route, to read multiple files at once (with support for the `seek` option).

## v1.1.1

### New Features

* Added route to ping server.

## v1.1.0

### New Features

* Added new option to maintenance configuration: `destructive_prune`.

### Changes

* Do not commit if a written file did not change.
* Improved background maintenance: repack, prune, reflog expiry and index refresh.

## v1.0.7

### Changes

* Security improvements.
* Performance improvements (for large repositories with lots of files, and/or deep nesting).

## v1.0.6

### New Features

* Added maximum depth argument to list files route.

## v1.0.5

### New Features

* Implemented route to check file existence.

## v1.0.4

### New Features

* Implemented listing of files at a directory prefix.
* Implemented listing of commits matching an exact file path.

## v1.0.3

### New Features

* Implemented collection nesting of per-tenant repositories.

### Changes

* Improved management of paged results.
* Updated all dependencies to latest.

## v1.0.2

### New Features

* Initial release.

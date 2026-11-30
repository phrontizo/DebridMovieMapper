# `dav_fs.rs`

Maps VFS to WebDAV; on read resolves a `FileLocator` to a CDN URL via `provider.resolve_url` (cached per provider: ~1h Real-Debrid, ~3h TorBox), attempts synchronous instant repair on `AppError::Unavailable` (resolve-time) or a persistent CDN **5xx** (byte-fetch time, via the shared `attempt_instant_repair`).
An opened file's locator first goes through `RepairManager::redirect`, so a Real-Debrid new-id repair reaches every later open before the VFS is rebuilt.
The service builds the file system over the provider holder (`AppState::dav_handler`), so a resolve goes to the client set when it starts; with none set it is an `AppError::Config`, and the read fails without a repair (`a_read_with_no_provider_set_fails_without_starting_a_repair`, `connections.md`).
The tree the database last held is still listed then, so a media server keeps its items, but none of its files can be read until a provider is set.
Such a read logs its failure at debug, since the readiness warning has said once that no provider is set (`connections::is_no_provider`); a resolve that fails for any other reason logs "Resolve failed … (not repairing)" at warn as before (`a_read_with_no_provider_set_writes_no_warning_and_another_failed_resolve_does`).
The byte fetch is **window-bounded**: a Range-ignoring CDN that replies `200 OK` streaming the WHOLE multi-GB object from byte 0 (**TorBox** can do this; normally it honours ranges and replies `206`) is read only for the requested `[pos, range_end]` window then has its connection dropped — it is accepted at `pos == 0` and serves correctly, NOT rejected as "oversized" on its full-file `Content-Length` (mirrors `probe::read_body`).
A `200` at any `pos > 0` is still rejected (it would be the wrong bytes), as is a `206` whose `Content-Range` start disagrees with `pos`.
A connection error while sending the request OR reading the body (a mid-body reset, a closed pooled keep-alive connection, the 30 s client timeout firing during the body) is retried once on the same URL without invalidating the resolution; a 5xx is likewise retried on the same URL before escalating to instant repair, and only a stale 4xx / non-compliant response re-resolves.

**Connection reuse:** a bounded `206` (Content-Length ≤ the requested window) is instead read to its natural end so reqwest returns the TCP+TLS socket to the keep-alive pool — the next read-ahead window reuses it rather than re-handshaking per 2 MB.

**First-read window:** the first fetch while the read-ahead buffer is empty — the FIRST fetch per opened file, and again after an instant-repair buffer reset — uses the larger `CDN_FIRST_READ_MB` window to front-load the header/early index; later (warm-buffer) fetches use the 2 MB `BUFFER_SIZE`.
The file system reads that window from the configuration (`with_config`, a `ConfigHandle`) each time it opens a file, clamped to [`BUFFER_SIZE`, `MAX_FETCH_SIZE`], so a change applies to the files opened after it and a file already open keeps the window it was opened with (`a_file_opened_after_a_change_uses_the_new_first_read_size`).
Without `with_config` the window is `BUFFER_SIZE`.

An instant repair a read starts holds the run gate for reading, since it re-adds by hash and can delete: `RepairManager::try_instant_repair` takes the gate itself, inside its 30 s bound (`repair.md`), so it waits while a switch to another debrid account holds the gate, never straddles one, and still answers the read within the bound (`an_instant_repair_waits_for_a_switch_to_another_account`, `account_move.md`).
The resolve of the repaired copy that follows writes nothing, and runs without the gate.
The resolve of the repaired copy that follows writes nothing and goes on without the gate, and a read itself never takes it.

# openmausbot-storage v0.2.0

Storage and search for OpenRustBot in the on-disk formats of OpenMausBot `v0.1.177` (`f02fb41`, Profile A). Features `F04`, `F08`, `F16`, `F45`. See ADR-008 in `../DECISIONS.md`.

| Original | Module | What it holds |
| --- | --- | --- |
| `server/message-db.ts` | `src/db.rs` | `messages.db`: the original's schema statement for statement, rows in `rowid` order, append, update, active leaf, thread deletion in one synced transaction; an owner handle and a read-only handle |
| `server/thread-history.ts`, `server/thread-cache.ts` | `src/history.rs` | newest page, page before a message, page around a message, the active path, rows from before parents chained on a full load |
| `server/host/message-pages.ts` | `src/message.rs` | one message; its page form (a screen frame without its image, a long tool output clipped to 1,000 code units) |
| `server/registry-store.ts` (read side) | `src/registry.rs` | `bots.json` and `groups.json`: which bot or room has a thread, and that thread's title |
| `server/message-search-query.ts`, `GET /api/search` in `server/routes/threads.ts` | `src/search.rs` | substring search with UTF-16 offsets, and the hit as the route answers it |
| `server/cjk-search.ts` | `src/cjk.rs` | the U+200B form of the FTS5 recall index, recall bigrams |
| `server/routes/bulk-delete.ts` | `src/bulk_delete.rs` | the body of a bulk thread deletion (500 ids, counted before duplicates are dropped) |
| JavaScript itself | `src/js.rs` | `trim`, `/\s/`, `Number()`, `toLowerCase`, `slice` and `JSON.stringify` of a string cut through a surrogate pair |

Not here yet: writing `bots.json` (creating bots and threads, forking, deleting threads in the registry), importing a transcript file from before `messages.db`, the `memory_files` rows of `F16`.

```sh
cargo clippy -p openmausbot-storage --all-targets -- -D warnings
cargo test -p openmausbot-storage --locked
```

`tests/fixtures/original-slice2/` is a `bots.json` and `messages.db` the original wrote in one run of the Slice 2 parity scenario: synthetic bots, the fake Claude fixture, a temporary home.

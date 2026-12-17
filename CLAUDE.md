# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

Lemmy: a federated (ActivityPub) link aggregator backend. Rust workspace (~40 crates), actix-web + diesel-async + PostgreSQL, published to crates.io as `1.0.0-beta.x`. Toolchain is pinned in `rust-toolchain.toml` (stable); `rustfmt` requires **nightly**. Dev docs live at https://join-lemmy.org/docs/contributors/01-overview.html (not in-repo). `git submodule update --init` is required once (email translations).

## Commands

Everything DB-related needs PostgreSQL. `scripts/start_dev_db.sh` (meant to be `source`d) spins up a throwaway cluster under `target/dev_pgdata` on a unix socket and exports `LEMMY_DATABASE_URL`; `scripts/test.sh` and `scripts/update_schema_file.sh` do this for you. Needs `pg_ctl`, `psql`, `jq` on PATH.

```bash
# Build / run
cargo build                                    # debug (debug info is off in dev profile on purpose)
cargo run                                      # server; reads config/config.hjson (or $LEMMY_CONFIG_LOCATION)
cargo run -- migration run --all               # migrations only, then exit (also: migration revert --number N)
cargo run --package lemmy_diesel_utils --features full   # same migrations, far fewer crates compiled

# Tests (Rust). Spins up dev DB, sets LEMMY_CONFIG_LOCATION, RUST_BACKTRACE, LEMMY_TEST_FAST_FEDERATION.
./scripts/test.sh                              # whole workspace, --features full
./scripts/test.sh lemmy_db_schema              # one package
./scripts/test.sh lemmy_db_schema test_crud    # one package + test-name filter
# Manually: cargo test -p <pkg> --features full <filter> -- --nocapture, with env
#   LEMMY_DATABASE_URL=postgres://lemmy:password@localhost:5432/lemmy
#   LEMMY_CONFIG_LOCATION=$PWD/config/config.hjson  LEMMY_TEST_FAST_FEDERATION=1
# DB tests are #[serial] and share one database; run with -p, not --workspace, when iterating.

# Lint / format (this is what CI enforces; run before pushing)
./scripts/lint.sh          # cargo +nightly fmt, taplo format, pg_format on SQL, clippy --fix -D warnings
cargo +nightly fmt -- --check
cargo clippy --workspace --tests --all-targets --all-features -- -D warnings
cargo shear --deny-warnings                    # unused deps
prettier -c . '!**/volumes' '!**/dist' '!target' '!**/translations' '!api_tests/pnpm-lock.yaml'
typos --exclude crates/email/ --exclude crates/apub/apub/assets/ --exclude migrations --exclude readmes

# Regenerate checked-in generated files (CI diffs both; a stale one fails the build)
./scripts/update_schema_file.sh                # -> crates/db_schema_file/src/schema.rs (needs diesel_cli)
./scripts/update_config_defaults.sh            # -> config/defaults.hjson (also asserted by a unit test in crates/utils/src/main.rs)

# Federation / API e2e tests (TypeScript, api_tests/)
cd api_tests && pnpm i && pnpm lint
cd api_tests && ./run-federation-test.sh       # builds server w/ --features plugins, starts 5 instances + pict-rs, runs jest
cd api_tests && pnpm api-test-post             # single spec (api-test-comment, -user, -community, -follow, -image, -tags, -private-message, -apiv3 ...)
```

Federation tests need `lemmy-alpha` … `lemmy-epsilon` in `/etc/hosts` pointing at 127.0.0.1, a local Postgres reachable at `postgres://lemmy:password@localhost:5432`, and Linux amd64 for the pinned pict-rs binary. Server logs go to `target/log/lemmy_*.out`. They are flaky on slow machines; CI retries up to 4 times.

CI-enforced invariants that are easy to break (see `.woodpecker.yml`):
- `cargo check -p lemmy_api_common` with **no features** must build, and on `wasm32-unknown-unknown`. diesel must not be reachable from it (`! cargo tree -p lemmy_api_common --no-default-features -i diesel`).
- `extism` must only appear under `--all-features`; `aws-lc-sys` must never appear (rustls uses `ring`).
- `cargo publish --workspace --dry-run` must pass: all internal deps are pinned `=<version>` in the root `Cargo.toml`.
- No empty files, no files that are gitignored but tracked; SQL in `migrations/` and `crates/diesel_utils/replaceable_schema/` must be `pg_format`-clean; shell must be `shfmt -i 2`-clean.

Clippy is strict at the workspace level: `unwrap_used`, `expect_used`, `indexing_slicing`, `as_conversions`, `string_slice`, `unreachable`, `allow_attributes` are all `deny`. Return `LemmyResult` and use `?`; use `#[expect(...)]` not `#[allow(...)]`.

## Architecture

### Crate layering (bottom to top, dependencies only point down)

| Layer | Crates | Notes |
|---|---|---|
| Config, errors, utils | `crates/utils` (`lemmy_utils`) | `SETTINGS` static, `LemmyError`/`LemmyErrorType`, rate limit, markdown. No DB. Its binary prints `config/defaults.hjson`. |
| Schema + IDs | `crates/db_schema_file` | diesel-generated `schema.rs`, `enums.rs`, `joins.rs`, all ID newtypes (`PostId`, `PersonId`, …), `aliases!`. Lowest layer owns IDs. |
| DB plumbing | `crates/diesel_utils` | Pool (`build_db_pool` runs migrations as a side effect), the **`Crud` trait** (lives here, not in db_schema), pagination cursors, `schema_setup/` migration engine, `replaceable_schema/*.sql`. |
| Rows + DB ops | `crates/db_schema` | `source/<table>.rs` = row struct + `*InsertForm`/`*UpdateForm`; `impls/<table>.rs` = `impl Crud`/`Likeable`/`Followable`… plus most `#[serial]` DB tests. `traits.rs` has the action traits; `utils/queries/` has shared select/filter fragments. |
| Views + API DTOs | `crates/db_views/*` (one crate per domain) | See convention below. These crates own the HTTP request/response types. |
| Email | `crates/email` | lettre + rosetta-i18n; translations are a git submodule. |
| Context / auth / plugins | `crates/api/api_utils` | `LemmyContext`, JWT `Claims`, permission checks (`is_admin`, `check_community_mod_action`, …), `ActivityChannel`, extism plugin hooks. |
| Federation | `crates/apub/objects` → `activities` → `apub`; `apub/send` | Built on the external `activitypub_federation` crate. |
| Handlers | `crates/api/api` (actions: like, ban, search…), `crates/api/api_crud` (create/read/update/delete) | Plain actix handlers; plugin hooks fire in api_crud. |
| Non-API HTTP | `crates/routes` | RSS feeds, pictrs image proxy, nodeinfo, webfinger, session/idempotency middleware, prometheus, scheduled tasks, `setup_local_site`. |
| Route tables | `crates/api/routes` (`/api/v4`), `crates/api/routes_v3` (`/api/v3`) | Thin. v3 calls the same v4 handlers and converts types to/from the 0.19 `lemmy_api_common` from crates.io (`convert.rs`). |
| Binary | `crates/server` | clap `CmdArgs`, startup sequence, `create_http_server`. |
| Client facade | `crates/api/api_common` | **Leaf, nothing depends on it.** Pure `pub use` re-exports of every public type, published for clients/plugins. Must stay diesel-free and wasm-clean. |

### The `full` feature

Lower crates are written diesel-optional. Without `full` they compile as plain serde structs (for `lemmy_api_common`, wasm plugins, TS generation); with `full`, `#[cfg(feature = "full")]` enables `Queryable`/`Selectable`/`DieselNewType` derives and the `impls`/`traits`/`joins` modules. When adding a field or type, mirror the existing `cfg_attr` pattern exactly:

```rust
#[cfg_attr(feature = "full", derive(Queryable, Selectable, ...))]
#[cfg_attr(feature = "ts-rs", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-rs", ts(optional_fields, export))]
```

`ts-rs` output (`bindings/`, gitignored) is consumed by the separate lemmy-js-client repo; there is no in-repo generation step, but every API-visible type needs the derives.

### db_views crate convention

Each `crates/db_views/<domain>/` has:
- `lib.rs`: the `*View` structs. Fields are `#[diesel(embed)]` row structs or `#[diesel(select_expression = ...)]` computed columns from `lemmy_db_schema::utils::queries`.
- `api.rs`: request/response DTOs for that domain (`CreateComment`, `GetComments`, `CommentResponse`, …). Unconditional.
- `impls.rs` (`full`-gated): `impl *View { async fn read }` and the `*Query` builder with `.list()`. Joins come from `lemmy_db_schema_file::joins`. `LocalUserView` here also `impl FromRequest`, which is what lets handlers take `local_user_view: LocalUserView` (or `Option<...>` for optional auth).

`*_combined` crates back trigger-maintained "combined" tables (reports, person content, inbox…): a `*ViewInternal` with all-`Option` variants is collapsed via `InternalToCombinedView::map_to_enum` into a tagged enum so one paginated list can mix posts/comments/etc. `*_sql` crates (`notification_sql`, `report_combined_sql`) hold just one huge `#[diesel::dsl::auto_type]` join function and depend only on `db_schema_file`, to keep compile times and type inference manageable.

### Database migrations and the replaceable schema

- `migrations/<timestamp>_<name>/{up,down}.sql`, embedded via `embed_migrations!` in `crates/diesel_utils/src/schema_setup/mod.rs`. After adding one, regenerate `schema.rs` (`scripts/update_schema_file.sh`) and update any affected `source/` structs and `joins.rs`.
- `crates/diesel_utils/replaceable_schema/{utils,triggers}.sql` is **not versioned**: on every migration run, schema `r` is dropped and these files re-executed (rank functions, aggregate/combined-table triggers). Everything in them must live in schema `r`. The exact SQL text is stored in the one-row `previously_run_sql` table; if it matches and no migrations are pending, startup skips the advisory lock entirely, which is what lets many server processes boot concurrently. Triggers read the `lemmy.protocol_and_hostname` GUC set on the connection string to build local ap_ids.
- A test in `schema_setup/diff_check.rs` `pg_dump`s before/after to prove replaceable SQL creates nothing outside `r`; it needs a `pg_dump` matching the server version.
- `triggers.sql` documents a mandatory table update order (person → comment → post → community → site) to avoid deadlocks.

### Request flow

`crates/server/src/lib.rs::start_lemmy_server`: handle `migration` subcommand and exit → bind a temporary 503 "starting" server → load plugins in background → `build_db_pool` (runs migrations) → `Secret`, `setup_local_site`, `RateLimit` → `LemmyContext` → `FederationConfig` → spawn `handle_outgoing_activities`, scheduled tasks → real HTTP server → federation `SendManager` (unless `--disable-activity-sending`) → wait for signal. Flags `--disable-http-server`, `--disable-scheduled-tasks`, `--federate-process-index/count` let one deployment split roles across processes; each flag also has a `LEMMY_*` env var.

Handlers look like `async fn f(Json(data): Json<Req>, context: Data<LemmyContext>, local_user_view: LocalUserView) -> LemmyResult<Json<Resp>>` where `Data` is `activitypub_federation::config::Data`, not actix's. `LemmyContext` holds the pool, two reqwest clients (one no-proxy for pictrs), the JWT secret and rate limiter; settings come from the `SETTINGS` static, not the context. Middleware (outermost first): error jsonifier, logger, compress, CORS, tracing, then `FederationMiddleware`, `IdempotencyMiddleware`, `SessionMiddleware`. Apub and webfinger routes are only mounted when `local_site.federation_enabled`.

### Federation

- `apub/objects`: newtypes over DB rows (`ApubPost(Post)`, `ApubComment`, `ApubCommunity`, `ApubPerson`, …) implementing `Object` with `read_from_id` / `into_json` / `verify` / `from_json`. Wire structs in `protocol/`. `Either`-based unions (`PostOrComment`, `UserOrCommunity`, `SearchableObjects`) route inbox/search/report.
- `apub/activities`: `impl Activity` per activity type, dirs mirrored under `protocol/`; `send_*` helpers and `handle_outgoing_activities` (consumer of `ActivityChannel`, writes `sent_activity` rows). `activity_lists.rs` is the inbox dispatch enum.
- `apub/apub`: HTTP routes (`/c/{name}`, `/u/{name}`, `/post/{id}`, `/inbox`, …), `VerifyUrlData` (allow/blocklist at fetch time), and `assets/`: a corpus of real JSON from Mastodon, Pleroma, PeerTube, etc. used by parsing tests. Add a fixture there when changing protocol structs.
- `apub/send`: the persistent outgoing queue. One `InstanceWorker` per remote instance reads `sent_activity` by id, delivers, and checkpoints to `federation_queue_state`. Producer side is `ActivityChannel::submit_activity` in api_utils. `LEMMY_TEST_FAST_FEDERATION=1` removes the 30s–5min delays.

### Plugins

extism/WASM, `crates/api/api_utils/src/plugins.rs`, behind the `plugins` cargo feature. `plugin_hook_before::<T>(name, data)` chains every plugin that exports `name` and returns the rewritten value; `plugin_hook_after` is fire-and-forget. Hook names are string literals at call sites (`local_post_before_create`, `local_comment_after_create`, …). Without the feature the hooks are no-ops and the server exits if `plugins` is configured. The federation test instance epsilon downloads a `go_replace_words.wasm` plugin (URL in `docker/federation/lemmy_epsilon.hjson`) as the e2e test.

### Config

`SETTINGS` is read once from `$LEMMY_CONFIG_LOCATION` or `config/config.hjson` (dev default: `hostname: lemmy-alpha`). Struct + doku annotations in `crates/utils/src/settings/structs.rs`; `config/defaults.hjson` is generated from it. `LEMMY_DATABASE_URL` overrides `database.connection`. Tests run with CWD = crate dir, so they need an absolute `LEMMY_CONFIG_LOCATION`.

## Tests

Rust tests are inline `#[cfg(test)] mod tests` (the only `tests/` dir is `crates/utils/tests/test_errors_used.rs`, which greps `crates/` to assert every `LemmyErrorType` variant is used, so remove unused variants when you remove their last use). DB tests use `#[serial]`, `build_db_pool_for_tests()`, and fixtures from `lemmy_db_schema::test_data`; `LemmyContext::init_test_context()` sets `http_fetch_limit(0)` so tests cannot hit the network. Migrations and `impls/` changes should get a `#[serial]` test next to the existing ones.

## Code ownership

`crates/apub/` changes are reviewed by @Nutomic; `migrations/` by the DB maintainers (see `.github/CODEOWNERS`). Changelog is generated with git-cliff from PR titles, so keep PR titles descriptive.

//! OpenRustBot's own store and turn runtime, in the behavior of OpenMausBot v0.1.177 (`f02fb41`,
//! Profile A): Rust is the one writer of the data directory (ADR-011).
//!
//! - [`store`]: bots, threads and transcripts (`server/store.ts`), saved as `bots.json` and
//!   `messages.db` in the original's formats through `openmausbot-storage`.
//! - [`wire`]: what clients are sent (`wireBot`, `wireTask`, message pages).
//! - [`turn`]: a person's message and the turn it starts (`acceptDirectSend`, `beginTurn`).
//! - [`claude`]: the `claudeAgent` engine, turns of the `claude` CLI; [`cost`]: a turn's cost from
//!   the CLI's running total.
//! - [`bus`]: what an engine's events pass through before anyone hears them (merged words, a
//!   reply's item id, a tool call's step and the status line).
//! - [`incidents`], [`chief`]: what is said and done about a run that failed (one retry, then a
//!   report to the bot's Chief of Staff or to the person).
//! - [`routes`]: the HTTP routes this crate answers.
//! - [`profile`]: a bot's profile as a `PATCH` changes it, and the history a change leaves.
//! - [`preview`]: Markdown as the one plain line a notification shows.
//! - [`tools`]: a tool call in the words a person reads (its preview, summary and step).
//! - [`config`]: `config.json` and the environment, as far as the above read them.
//! - [`words`], [`digest`], [`redact`], [`js`]: names and greetings, the turn digest, secret
//!   redaction and the JavaScript object rules the wire format depends on.
//!
//! Features, by the unified spec's table (`01_PRD_v4.0.0.md`): `F06` bots, `F07` a one-to-one
//! conversation (idempotent send, the turn, its stream), `F08` threads and branches, `F12` the
//! notification feed, `F26` webhooks, app triggers and check-backs ([`webhooks`], [`app_triggers`],
//! [`check_backs`]), `F45` bulk delete. What a request asks for and is not ported is refused, never
//! approximated. What an engine does in the middle of a turn cannot be refused: what is not ported
//! of that is named in each module's "Not ported" and in `rust/HANDOFF.md`.

pub mod about_me;
pub mod agents_person_tools;
pub mod agents_usage_tool;
pub mod app_config;
pub mod app_triggers;
pub mod approvals;
pub mod ask_question;
pub mod attachments;
pub mod audience;
pub mod audit;
pub mod bot_access;
pub mod bot_cwd;
pub mod bot_link;
pub mod bot_link_protocol;
pub mod bot_overview;
pub mod bot_owners;
pub mod bot_presets;
pub mod brief;
pub mod bus;
pub mod calendar_calls;
pub mod check_backs;
pub mod chief;
pub mod claude;
pub mod claude_limits;
pub mod command_allowlist;
pub mod computers;
pub mod config;
pub mod cost;
pub mod decisions;
pub mod digest;
pub mod drivers_claude_billing;
pub mod engine_errors;
pub mod hooks;
pub mod host_fault;
pub mod incidents;
pub mod internal_cap;
pub mod js;
pub mod js_date;
pub mod js_text;
#[cfg(test)]
mod k003_replay;
pub mod launch;
pub mod limit_clock;
pub mod live;
pub mod login_site;
pub mod mcp;
pub mod mcp_http;
pub mod memory_forget;
pub mod memory_journal;
pub mod memory_move;
pub mod memory_store;
pub mod memory_upkeep;
pub mod message_file;
pub mod model_manifest_schema;
pub mod move_freeze;
pub mod new_bot_sharing;
pub mod notices;
pub mod observability;
pub mod peer_reach;
pub mod permission_proxy;
pub mod person_names;
pub mod places_elsewhere;
pub mod presets;
pub mod preview;
pub mod prices;
pub mod profile;
pub mod profile_learned;
pub mod prompt;
pub mod recall;
#[cfg(test)]
mod recorded_errors;
#[cfg(test)]
mod recorded_k007;
#[cfg(test)]
mod recorded_k012;
pub mod redact;
pub mod retry;
pub mod room_access;
pub mod roster;
pub mod routes;
pub mod routine_lines;
pub mod routine_recovery;
pub mod section_context;
pub mod shared_computers;
pub mod skills;
pub mod speech_text;
pub mod stop_line;
pub mod store;
pub mod team_memory;
pub mod team_tools;
pub mod team_visibility;
#[cfg(test)]
mod test_folder;
pub mod themes;
pub mod thread_starters;
pub mod tool_surface;
pub mod tools;
pub mod turn;
pub mod usage_attribution;
pub mod usage_caps;
pub mod usage_caps_config;
pub mod usage_insights;
pub mod usage_ledger;
pub mod usage_trace;
pub mod usage_trace_detail;
pub mod vault;
pub mod visibility;
pub mod visibility_host;
pub mod voice;
pub mod webhooks;
pub mod wire;
pub mod words;
pub mod workspace;
pub mod workspace_banner;
pub mod zod;

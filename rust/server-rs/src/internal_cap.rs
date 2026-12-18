//! Turn-scoped internal capability tokens (`server/index.ts:1574-1784`,
//! `server/host/late-tool-results.ts`, `server/host/internal-body-ids.ts`,
//! `server/turn-dispatch-guard.ts`, `server/engine-prestart.ts:17-29`).
//!
//! Each turn opens a capability generation (`begin_generation`) and mints bearers for the
//! internal services it needs. Bearers stay stable per `(threadId, slot, grants)` across warm
//! turns (`SessionCredentials`) so the engine's launch contract does not churn, while the live
//! capability record behind a bearer exists only while that turn is active.
//!
//! When a turn finishes, its `hooks` capability is handed to [`LateToolResults`] for up to
//! [`LATE_TOOL_RESULT_MS`] (10 minutes) so asynchronous `PostToolUse` hook deliveries that still
//! owe full tool output can land on the finished turn's activity rows without keeping the bearer
//! valid for any other event, bot, or conversation.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::Value;

use crate::js::{Obj, get, get_str, new_id, now_ms};

/// `INTERNAL_CAPABILITY_ORPHAN_MS` (`server/index.ts:1615`): 12 hours.
pub const INTERNAL_CAPABILITY_ORPHAN_MS: i64 = 12 * 60 * 60 * 1_000;

/// `LATE_TOOL_RESULT_MS` (`server/host/late-tool-results.ts:9`): 10 minutes.
pub const LATE_TOOL_RESULT_MS: i64 = 10 * 60 * 1_000;

/// `TURN_ENDED_REFUSAL` (`server/index.ts:1639`).
pub const TURN_ENDED_REFUSAL: &str = "this turn has ended; its tools can no longer be called";

/// `RETIRED_PROVIDER_TURN_LIMIT` (`server/turn-dispatch-guard.ts:4`).
pub const RETIRED_PROVIDER_TURN_LIMIT: usize = 4_096;

/// `REVOKED_KEPT` (`server/host/late-tool-results.ts:11`).
const REVOKED_KEPT: usize = 64;

/// All 10 internal capability kinds (`InternalCapabilityKind`, `server/index.ts:1574-1575`).
///
/// B2-1 mints and serves [`CapabilityKind::Hooks`]; the remaining 9 variants are reserved here so
/// B2-2..B2-4 MCP servers plug straight into the same ledger without reshaping types or routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CapabilityKind {
    Agents,
    Connectors,
    Computer,
    Browser,
    Hooks,
    Phone,
    Data,
    Email,
    Device,
    Lent,
}

impl CapabilityKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agents => "agents",
            Self::Connectors => "connectors",
            Self::Computer => "computer",
            Self::Browser => "browser",
            Self::Hooks => "hooks",
            Self::Phone => "phone",
            Self::Data => "data",
            Self::Email => "email",
            Self::Device => "device",
            Self::Lent => "lent",
        }
    }

    /// `requiredInternalCapabilityKind(path)` (`server/index.ts:1624-1635`).
    pub fn required_for_path(path: &str) -> Option<Self> {
        if path.starts_with("/api/internal/connectors/") {
            Some(Self::Connectors)
        } else if path.starts_with("/api/internal/computer/") {
            Some(Self::Computer)
        } else if path.starts_with("/api/internal/browser/") {
            Some(Self::Browser)
        } else if path == "/api/internal/hook" {
            Some(Self::Hooks)
        } else if path.starts_with("/api/internal/phone/") {
            Some(Self::Phone)
        } else if path.starts_with("/api/internal/data/") {
            Some(Self::Data)
        } else if path.starts_with("/api/internal/email/") {
            Some(Self::Email)
        } else if path.starts_with("/api/internal/device/") {
            Some(Self::Device)
        } else if path.starts_with("/api/internal/lent/") {
            Some(Self::Lent)
        } else if path.starts_with("/api/internal/") {
            Some(Self::Agents)
        } else {
            None
        }
    }
}

/// Live capability record (`InternalCapability`, `server/index.ts:1577-1595`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InternalCapability {
    pub bot_id: String,
    pub thread_id: String,
    pub generation: String,
    pub depth: u32,
    pub kind: CapabilityKind,
    pub skill_authoring: bool,
    pub connectors_for: Option<String>,
    pub room_handoff_id: Option<String>,
    pub team_computer_id: Option<String>,
    pub local_vm_target: Option<String>,
    pub created_bots: u32,
    pub opened_threads: u32,
    pub orphan_expires_at: i64,
    pub turn_started_at: i64,
}

/// Input to [`InternalCapabilityLedger::mint`].
#[derive(Debug, Clone)]
pub struct MintInput {
    pub bot_id: String,
    pub thread_id: String,
    pub generation: String,
    pub depth: u32,
    pub kind: CapabilityKind,
    pub skill_authoring: bool,
    pub connectors_for: Option<String>,
    pub room_handoff_id: Option<String>,
    pub team_computer_id: Option<String>,
    pub local_vm_target: Option<String>,
    pub approval_mode: Option<String>,
    pub per_turn: bool,
}

impl MintInput {
    /// Hooks capability for a direct turn (`hooksIntegration`, `server/index.ts:1810-1822`).
    pub fn hooks(
        bot_id: impl Into<String>,
        thread_id: impl Into<String>,
        generation: impl Into<String>,
        approval_mode: Option<String>,
    ) -> Self {
        Self::for_kind(
            CapabilityKind::Hooks,
            bot_id,
            thread_id,
            generation,
            approval_mode,
        )
    }

    /// Turn-scoped capability for any [`CapabilityKind`] (`mintInternalCapability`).
    pub fn for_kind(
        kind: CapabilityKind,
        bot_id: impl Into<String>,
        thread_id: impl Into<String>,
        generation: impl Into<String>,
        approval_mode: Option<String>,
    ) -> Self {
        Self {
            bot_id: bot_id.into(),
            thread_id: thread_id.into(),
            generation: generation.into(),
            depth: 0,
            kind,
            skill_authoring: false,
            connectors_for: None,
            room_handoff_id: None,
            team_computer_id: None,
            local_vm_target: None,
            approval_mode,
            per_turn: false,
        }
    }

    /// `agents` MCP server capability for a turn.
    pub fn agents(
        bot_id: impl Into<String>,
        thread_id: impl Into<String>,
        generation: impl Into<String>,
        approval_mode: Option<String>,
    ) -> Self {
        Self::for_kind(
            CapabilityKind::Agents,
            bot_id,
            thread_id,
            generation,
            approval_mode,
        )
    }

    /// `data` MCP server capability for a turn.
    pub fn data(
        bot_id: impl Into<String>,
        thread_id: impl Into<String>,
        generation: impl Into<String>,
        approval_mode: Option<String>,
    ) -> Self {
        Self::for_kind(
            CapabilityKind::Data,
            bot_id,
            thread_id,
            generation,
            approval_mode,
        )
    }

    fn slot(&self) -> String {
        match &self.connectors_for {
            Some(connectors_for) if !connectors_for.is_empty() => {
                format!("{} {} {}", self.bot_id, self.kind.as_str(), connectors_for)
            }
            _ => format!("{} {}", self.bot_id, self.kind.as_str()),
        }
    }

    /// `sessionGrants` (`server/index.ts:1658-1661`): excludes per-turn fields (`generation`,
    /// `depth`, `roomHandoffId`, `skillAuthoring`) and binds the thread's approval mode.
    fn grants_key(&self) -> String {
        let mut obj = Obj::new();
        obj.insert("botId".into(), Value::String(self.bot_id.clone()));
        obj.insert("threadId".into(), Value::String(self.thread_id.clone()));
        obj.insert("kind".into(), Value::String(self.kind.as_str().to_owned()));
        if let Some(v) = &self.connectors_for {
            obj.insert("connectorsFor".into(), Value::String(v.clone()));
        }
        if let Some(v) = &self.team_computer_id {
            obj.insert("teamComputerId".into(), Value::String(v.clone()));
        }
        if let Some(v) = &self.local_vm_target {
            obj.insert("localVmTarget".into(), Value::String(v.clone()));
        }
        obj.insert("createdBots".into(), Value::from(0));
        obj.insert("openedThreads".into(), Value::from(0));
        obj.insert(
            "approval".into(),
            self.approval_mode
                .as_ref()
                .map_or(Value::Null, |m| Value::String(m.clone())),
        );
        crate::js::stringify_raw(&Value::Object(obj))
    }
}

/// Constant-time equality over UTF-8 bytes (`timingSafeEqual` with length check).
pub fn timing_safe_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Generates a 24-byte random hex token (48 lowercase hex characters), matching
/// `randomBytes(24).toString("hex")`.
pub fn generate_bearer_token() -> String {
    let mut bytes = [0u8; 24];
    (auth_rs::system_entropy())(&mut bytes).expect("system entropy for internal capability bearer");
    let mut out = String::with_capacity(48);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Bounded set of retired provider turn ids (`RetiredTurnRegistry`, `server/turn-dispatch-guard.ts`).
#[derive(Debug, Default)]
pub struct RetiredTurnRegistry {
    order: VecDeque<String>,
    set: HashSet<String>,
    limit: usize,
}

impl RetiredTurnRegistry {
    pub fn new(limit: usize) -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
            limit: limit.max(1),
        }
    }

    pub fn add(&mut self, turn_id: &str) {
        if turn_id.is_empty() {
            return;
        }
        if self.set.contains(turn_id) {
            self.order.retain(|item| item != turn_id);
        } else {
            self.set.insert(turn_id.to_owned());
        }
        self.order.push_back(turn_id.to_owned());
        while self.order.len() > self.limit {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
    }

    pub fn has(&self, turn_id: &str) -> bool {
        !turn_id.is_empty() && self.set.contains(turn_id)
    }

    pub fn delete(&mut self, turn_id: &str) {
        if self.set.remove(turn_id) {
            self.order.retain(|item| item != turn_id);
        }
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.set.clear();
    }
}

/// Maps `(threadId, turnId)` to its owning `(threadId, generation)` and buffers completions that
/// race ahead of `bind` (`ProviderTurnGenerationRegistry`, `server/turn-dispatch-guard.ts:46-91`).
#[derive(Debug, Default)]
pub struct ProviderTurnGenerationRegistry {
    owners: HashMap<String, (String, String)>,
    completed_before_bind: HashSet<String>,
}

impl ProviderTurnGenerationRegistry {
    fn key(thread_id: &str, turn_id: &str) -> String {
        format!("{thread_id}:{turn_id}")
    }

    /// Returns `false` if `complete` was already observed before `bind`.
    pub fn bind(&mut self, thread_id: &str, generation: &str, turn_id: &str) -> bool {
        let key = Self::key(thread_id, turn_id);
        if self.completed_before_bind.remove(&key) {
            return false;
        }
        self.owners
            .insert(key, (thread_id.to_owned(), generation.to_owned()));
        true
    }

    pub fn complete(&mut self, thread_id: &str, turn_id: &str) -> Option<(String, String)> {
        let key = Self::key(thread_id, turn_id);
        if let Some(owner) = self.owners.remove(&key) {
            return Some(owner);
        }
        self.completed_before_bind.insert(key);
        None
    }

    pub fn delete_generation(&mut self, thread_id: &str, generation: &str) {
        self.owners
            .retain(|_, (tid, gen_id)| !(tid == thread_id && gen_id == generation));
    }

    pub fn clear(&mut self) {
        self.owners.clear();
        self.completed_before_bind.clear();
    }
}

/// Stable bearer table per `(threadId, slot)` (`bearerForGrants`, `server/engine-prestart.ts:17-29`).
#[derive(Debug, Default)]
pub struct SessionCredentials {
    by_thread: HashMap<String, HashMap<String, (String, String)>>,
}

impl SessionCredentials {
    /// Returns the existing bearer if `(thread_id, slot)` still has identical `grants`; otherwise
    /// mints a fresh 48-hex bearer and stores it.
    pub fn bearer_for_grants(
        &mut self,
        thread_id: &str,
        slot: &str,
        grants: &str,
        fresh_token: impl FnOnce() -> String,
    ) -> String {
        let slots = self.by_thread.entry(thread_id.to_owned()).or_default();
        if let Some((saved_grants, saved_token)) = slots.get(slot)
            && saved_grants == grants
        {
            return saved_token.clone();
        }
        let token = fresh_token();
        slots.insert(slot.to_owned(), (grants.to_owned(), token.clone()));
        token
    }

    pub fn delete_thread(&mut self, thread_id: &str) {
        self.by_thread.remove(thread_id);
    }

    pub fn clear(&mut self) {
        self.by_thread.clear();
    }
}

/// Ended-turn `PostToolUse` window (`createLateToolResults`, `server/host/late-tool-results.ts`).
#[derive(Debug, Clone)]
struct LateEntry {
    bot_id: String,
    thread_id: String,
    turn_id: String,
    token: String,
    pending: HashSet<String>,
    expires_at: i64,
}

#[derive(Debug, Clone)]
struct RevokedHookHolder {
    thread_id: String,
    bot_id: String,
    token: String,
}

/// Identity returned by [`LateToolResults::ended_turn_capability`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndedTurnCapability {
    pub bot_id: String,
    pub thread_id: String,
}

#[derive(Debug, Default)]
pub struct LateToolResults {
    /// Ordered list of active late windows keyed by `(threadId, turnId)` in insertion order.
    entries: Vec<(String, LateEntry)>,
    /// Bounded LRU of revoked generations (`REVOKED_KEPT = 64`), in case `remember` runs right
    /// after `generation_revoked`.
    revoked: VecDeque<(String, RevokedHookHolder)>,
}

impl LateToolResults {
    fn entry_key(thread_id: &str, turn_id: &str) -> String {
        format!("{thread_id}:{turn_id}")
    }

    fn sweep(&mut self, now: i64) {
        self.entries
            .retain(|(_, entry)| entry.expires_at > now && !entry.pending.is_empty());
    }

    /// `generationRevoked(generation, holder)` (`server/host/late-tool-results.ts:27-32`).
    pub fn generation_revoked(
        &mut self,
        generation: &str,
        thread_id: &str,
        bot_id: &str,
        token: &str,
    ) {
        self.revoked.retain(|(gen_id, _)| gen_id != generation);
        self.revoked.push_back((
            generation.to_owned(),
            RevokedHookHolder {
                thread_id: thread_id.to_owned(),
                bot_id: bot_id.to_owned(),
                token: token.to_owned(),
            },
        ));
        while self.revoked.len() > REVOKED_KEPT {
            self.revoked.pop_front();
        }
    }

    /// `remember(threadId, generation, turnId, live, rows)` (`server/host/late-tool-results.ts:34-42`).
    pub fn remember(
        &mut self,
        thread_id: &str,
        generation: &str,
        turn_id: &str,
        live: Option<(&str, &str)>,
        rows: &[Obj],
        now: i64,
    ) {
        self.sweep(now);
        let holder = if let Some((bot_id, token)) = live {
            Some((bot_id.to_owned(), token.to_owned()))
        } else {
            self.revoked
                .iter()
                .rev()
                .find(|(gen_id, h)| gen_id == generation && h.thread_id == thread_id)
                .map(|(_, h)| (h.bot_id.clone(), h.token.clone()))
        };
        let Some((bot_id, token)) = holder else {
            return;
        };
        let pending: HashSet<String> = rows
            .iter()
            .filter_map(|m| {
                if get_str(m, "kind") != Some("activity") || get_str(m, "turnId") != Some(turn_id) {
                    return None;
                }
                let tool = get(m, "tool")?.as_object()?;
                if tool.get("fullResult") == Some(&Value::Bool(true)) {
                    return None;
                }
                let item_id = get_str(tool, "itemId").filter(|id| !id.is_empty())?;
                Some(item_id.to_owned())
            })
            .collect();
        if pending.is_empty() {
            return;
        }
        let key = Self::entry_key(thread_id, turn_id);
        self.entries.retain(|(k, _)| k != &key);
        self.entries.push((
            key,
            LateEntry {
                bot_id,
                thread_id: thread_id.to_owned(),
                turn_id: turn_id.to_owned(),
                token,
                pending,
                expires_at: now.saturating_add(LATE_TOOL_RESULT_MS),
            },
        ));
    }

    /// `endedTurnCapability(header)` (`server/host/late-tool-results.ts:44-50`).
    pub fn ended_turn_capability(
        &mut self,
        header: Option<&str>,
        now: i64,
    ) -> Option<EndedTurnCapability> {
        self.sweep(now);
        let got = header.unwrap_or("").as_bytes();
        for (_, entry) in &self.entries {
            let expected = format!("Bearer {}", entry.token);
            if timing_safe_equal(got, expected.as_bytes()) {
                return Some(EndedTurnCapability {
                    bot_id: entry.bot_id.clone(),
                    thread_id: entry.thread_id.clone(),
                });
            }
        }
        None
    }

    /// `turnFor(header, threadId, botId, toolUseId)` (`server/host/late-tool-results.ts:52-59`).
    pub fn turn_for(
        &mut self,
        header: Option<&str>,
        thread_id: &str,
        bot_id: &str,
        tool_use_id: &str,
        now: i64,
    ) -> Option<String> {
        self.sweep(now);
        let got = header.unwrap_or("").as_bytes();
        for (_, entry) in &self.entries {
            if entry.thread_id != thread_id
                || entry.bot_id != bot_id
                || !entry.pending.contains(tool_use_id)
            {
                continue;
            }
            let expected = format!("Bearer {}", entry.token);
            if timing_safe_equal(got, expected.as_bytes()) {
                return Some(entry.turn_id.clone());
            }
        }
        None
    }

    /// `saved(threadId, turnId, toolUseId)` (`server/host/late-tool-results.ts:61-66`).
    pub fn saved(&mut self, thread_id: &str, turn_id: &str, tool_use_id: &str) {
        let key = Self::entry_key(thread_id, turn_id);
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries[pos].1.pending.remove(tool_use_id);
            if self.entries[pos].1.pending.is_empty() {
                self.entries.remove(pos);
            }
        }
    }

    /// `forgetThread(threadId)` (`server/host/late-tool-results.ts:68-71`).
    pub fn forget_thread(&mut self, thread_id: &str) {
        self.entries
            .retain(|(_, entry)| entry.thread_id != thread_id);
        self.revoked
            .retain(|(_, holder)| holder.thread_id != thread_id);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.revoked.clear();
    }
}

/// Complete turn-scoped internal capability ledger (`server/index.ts:1597-1784`).
pub struct InternalCapabilityLedger {
    /// Live token -> capability record.
    capabilities: HashMap<String, InternalCapability>,
    /// Active capability generation per thread (`activeInternalGenerationByThread`).
    active_generation_by_thread: HashMap<String, String>,
    /// `(threadId, turnId)` -> `(threadId, generation)` (`internalGenerationByProviderTurn`).
    provider_turns: ProviderTurnGenerationRegistry,
    /// Bounded retired provider turn ids (`retiredProviderTurns`).
    pub retired_turns: RetiredTurnRegistry,
    /// Stable per-thread bearer cache (`sessionCredentials`).
    session_credentials: SessionCredentials,
    /// Post-turn asynchronous `PostToolUse` window (`lateToolResults`).
    late_tool_results: LateToolResults,
}

impl Default for InternalCapabilityLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl InternalCapabilityLedger {
    pub fn new() -> Self {
        Self {
            capabilities: HashMap::new(),
            active_generation_by_thread: HashMap::new(),
            provider_turns: ProviderTurnGenerationRegistry::default(),
            retired_turns: RetiredTurnRegistry::new(RETIRED_PROVIDER_TURN_LIMIT),
            session_credentials: SessionCredentials::default(),
            late_tool_results: LateToolResults::default(),
        }
    }

    /// `beginInternalCapabilityGeneration` (`server/index.ts:1642-1647`).
    pub fn begin_generation(&mut self, thread_id: &str, generation: Option<String>) -> String {
        let generation = generation.unwrap_or_else(new_id);
        self.revoke_earlier_turns(thread_id);
        self.active_generation_by_thread
            .insert(thread_id.to_owned(), generation.clone());
        generation
    }

    /// `mintInternalCapability` (`server/index.ts:1667-1683`).
    pub fn mint(&mut self, input: MintInput) -> Result<String, String> {
        self.mint_at(input, now_ms(), generate_bearer_token)
    }

    pub fn mint_at(
        &mut self,
        input: MintInput,
        now: i64,
        fresh_token: impl FnOnce() -> String,
    ) -> Result<String, String> {
        if self
            .active_generation_by_thread
            .get(&input.thread_id)
            .map(String::as_str)
            != Some(input.generation.as_str())
        {
            return Err("cannot mint an integration capability for an inactive turn".to_owned());
        }
        let token = if input.per_turn {
            fresh_token()
        } else {
            let slot = input.slot();
            let grants = input.grants_key();
            self.session_credentials.bearer_for_grants(
                &input.thread_id,
                &slot,
                &grants,
                fresh_token,
            )
        };
        if self
            .capabilities
            .get(&token)
            .is_none_or(|existing| existing.generation != input.generation)
        {
            self.capabilities.insert(
                token.clone(),
                InternalCapability {
                    bot_id: input.bot_id,
                    thread_id: input.thread_id,
                    generation: input.generation,
                    depth: input.depth,
                    kind: input.kind,
                    skill_authoring: input.skill_authoring,
                    connectors_for: input.connectors_for,
                    room_handoff_id: input.room_handoff_id,
                    team_computer_id: input.team_computer_id,
                    local_vm_target: input.local_vm_target,
                    created_bots: 0,
                    opened_threads: 0,
                    orphan_expires_at: now.saturating_add(INTERNAL_CAPABILITY_ORPHAN_MS),
                    turn_started_at: now,
                },
            );
        }
        Ok(token)
    }

    /// `bindInternalCapabilityToProviderTurn` (`server/index.ts:1732-1736`).
    pub fn bind_provider_turn(
        &mut self,
        thread_id: &str,
        generation: &str,
        turn_id: &str,
        rows: &[Obj],
        now: i64,
    ) {
        if turn_id.is_empty() {
            return;
        }
        if !self.provider_turns.bind(thread_id, generation, turn_id) {
            self.remember_late_tool_results(thread_id, generation, turn_id, rows, now);
            self.revoke_generation(thread_id, generation);
        }
    }

    /// `revokeInternalCapabilityForProviderEvent` (`server/index.ts:1738-1743`).
    pub fn revoke_for_provider_event(
        &mut self,
        thread_id: &str,
        turn_id: &str,
        rows: &[Obj],
        now: i64,
    ) {
        if turn_id.is_empty() {
            return;
        }
        let Some((owner_thread, owner_generation)) =
            self.provider_turns.complete(thread_id, turn_id)
        else {
            return;
        };
        self.remember_late_tool_results(&owner_thread, &owner_generation, turn_id, rows, now);
        self.revoke_generation(&owner_thread, &owner_generation);
    }

    fn remember_late_tool_results(
        &mut self,
        thread_id: &str,
        generation: &str,
        turn_id: &str,
        rows: &[Obj],
        now: i64,
    ) {
        let live = self.capabilities.iter().find_map(|(token, cap)| {
            (cap.kind == CapabilityKind::Hooks
                && cap.thread_id == thread_id
                && cap.generation == generation)
                .then(|| (cap.bot_id.clone(), token.clone()))
        });
        self.late_tool_results.remember(
            thread_id,
            generation,
            turn_id,
            live.as_ref().map(|(b, t)| (b.as_str(), t.as_str())),
            rows,
            now,
        );
    }

    /// `revokeInternalCapabilityGeneration` (`server/index.ts:1695-1704`).
    pub fn revoke_generation(&mut self, thread_id: &str, generation: &str) {
        let to_remove: Vec<(String, String, bool)> = self
            .capabilities
            .iter()
            .filter(|(_, cap)| cap.thread_id == thread_id && cap.generation == generation)
            .map(|(token, cap)| {
                (
                    token.clone(),
                    cap.bot_id.clone(),
                    cap.kind == CapabilityKind::Hooks,
                )
            })
            .collect();
        for (token, bot_id, is_hooks) in to_remove {
            if is_hooks {
                self.late_tool_results
                    .generation_revoked(generation, thread_id, &bot_id, &token);
            }
            self.capabilities.remove(&token);
        }
        if self
            .active_generation_by_thread
            .get(thread_id)
            .map(String::as_str)
            == Some(generation)
        {
            self.active_generation_by_thread.remove(thread_id);
        }
        self.provider_turns.delete_generation(thread_id, generation);
    }

    /// `revokeEarlierTurnCapabilities` (`server/index.ts:1707-1714`): revokes earlier turns'
    /// live records while keeping `sessionCredentials` bearers intact so warm engines survive.
    pub fn revoke_earlier_turns(&mut self, thread_id: &str) {
        if let Some(generation) = self.active_generation_by_thread.get(thread_id).cloned() {
            self.revoke_generation(thread_id, &generation);
        }
        self.capabilities
            .retain(|_, cap| cap.thread_id != thread_id);
    }

    /// `revokeInternalCapabilitiesForThread` (`server/index.ts:1717-1720`): revokes live records,
    /// clears pending late tool-result windows, and retires `sessionCredentials` bearers for the thread.
    pub fn revoke_for_thread(&mut self, thread_id: &str) {
        self.revoke_earlier_turns(thread_id);
        self.late_tool_results.forget_thread(thread_id);
        self.session_credentials.delete_thread(thread_id);
    }

    /// `revokeAllInternalCapabilities` (`server/index.ts:1722-1730`).
    pub fn revoke_all(&mut self) {
        self.capabilities.clear();
        self.late_tool_results.clear();
        self.session_credentials.clear();
        self.active_generation_by_thread.clear();
        self.provider_turns.clear();
    }

    /// `internalCapabilityIsActive` (`server/index.ts:1761-1784`).
    pub fn is_active(&self, cap: &InternalCapability, now: i64) -> bool {
        cap.orphan_expires_at > now
            && self
                .active_generation_by_thread
                .get(&cap.thread_id)
                .map(String::as_str)
                == Some(cap.generation.as_str())
    }

    /// `authorizedInternalCapability` (`server/index.ts:1748-1759`).
    pub fn authorize_live(&mut self, header: Option<&str>, now: i64) -> Option<InternalCapability> {
        let got = header.unwrap_or("").as_bytes();
        let mut stale = Vec::new();
        let mut found = None;
        for (token, cap) in &self.capabilities {
            if !self.is_active(cap, now) {
                stale.push(token.clone());
                continue;
            }
            if found.is_none() {
                let expected = format!("Bearer {token}");
                if timing_safe_equal(got, expected.as_bytes()) {
                    found = Some(cap.clone());
                }
            }
        }
        for token in stale {
            self.capabilities.remove(&token);
        }
        found
    }

    /// `authorizedInternalCapability(header) ?? endedTurnHooksCapability(header)` for
    /// `POST /api/internal/hook` (`server/index.ts:12744-12747`).
    pub fn authorize_hook(&mut self, header: Option<&str>, now: i64) -> Option<AuthorizedHookCap> {
        if let Some(cap) = self.authorize_live(header, now) {
            return Some(AuthorizedHookCap::Live(cap));
        }
        self.late_tool_results
            .ended_turn_capability(header, now)
            .map(AuthorizedHookCap::EndedTurn)
    }

    pub fn ended_turn_capability(
        &mut self,
        header: Option<&str>,
        now: i64,
    ) -> Option<EndedTurnCapability> {
        self.late_tool_results.ended_turn_capability(header, now)
    }

    pub fn late_turn_for(
        &mut self,
        header: Option<&str>,
        thread_id: &str,
        bot_id: &str,
        tool_use_id: &str,
        now: i64,
    ) -> Option<String> {
        self.late_tool_results
            .turn_for(header, thread_id, bot_id, tool_use_id, now)
    }

    pub fn late_saved(&mut self, thread_id: &str, turn_id: &str, tool_use_id: &str) {
        self.late_tool_results
            .saved(thread_id, turn_id, tool_use_id);
    }
}

/// Result of authorizing `POST /api/internal/hook`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorizedHookCap {
    Live(InternalCapability),
    EndedTurn(EndedTurnCapability),
}

impl AuthorizedHookCap {
    pub fn bot_id(&self) -> &str {
        match self {
            Self::Live(c) => &c.bot_id,
            Self::EndedTurn(c) => &c.bot_id,
        }
    }

    pub fn thread_id(&self) -> &str {
        match self {
            Self::Live(c) => &c.thread_id,
            Self::EndedTurn(c) => &c.thread_id,
        }
    }

    pub fn kind(&self) -> CapabilityKind {
        match self {
            Self::Live(c) => c.kind,
            Self::EndedTurn(_) => CapabilityKind::Hooks,
        }
    }
}

/// JavaScript `String(value)` for JSON values (used by `internalBodyRefusal` and `SessionStart`).
pub fn js_string_value(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
        Value::Number(_) => openmausbot_runtime::js::stringify(value),
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    js_string_value(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// `internalBodyRefusal` (`server/host/internal-body-ids.ts:3-13`).
///
/// The bearer is the authority: a JSON object body naming a different `fromBotId`/`botId` or
/// `fromThreadId`/`threadId` than the capability's own is refused with 403.
pub fn internal_body_refusal(body: &Value, bot_id: &str, thread_id: &str) -> Option<&'static str> {
    let fields = body.as_object()?;
    for key in ["fromBotId", "botId"] {
        if let Some(value) = fields.get(key)
            && js_string_value(value) != bot_id
        {
            return Some("the internal capability belongs to a different bot");
        }
    }
    for key in ["fromThreadId", "threadId"] {
        if let Some(value) = fields.get(key)
            && js_string_value(value) != thread_id
        {
            return Some("the internal capability belongs to a different conversation");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js::obj;
    use serde_json::json;

    #[test]
    fn capability_kind_path_routing_covers_all_ten_kinds() {
        assert_eq!(
            CapabilityKind::required_for_path("/api/internal/hook"),
            Some(CapabilityKind::Hooks)
        );
        assert_eq!(
            CapabilityKind::required_for_path("/api/internal/connectors/list"),
            Some(CapabilityKind::Connectors)
        );
        assert_eq!(
            CapabilityKind::required_for_path("/api/internal/computer/click"),
            Some(CapabilityKind::Computer)
        );
        assert_eq!(
            CapabilityKind::required_for_path("/api/internal/browser/open"),
            Some(CapabilityKind::Browser)
        );
        assert_eq!(
            CapabilityKind::required_for_path("/api/internal/phone/call"),
            Some(CapabilityKind::Phone)
        );
        assert_eq!(
            CapabilityKind::required_for_path("/api/internal/data/sql"),
            Some(CapabilityKind::Data)
        );
        assert_eq!(
            CapabilityKind::required_for_path("/api/internal/email/send"),
            Some(CapabilityKind::Email)
        );
        assert_eq!(
            CapabilityKind::required_for_path("/api/internal/device/info"),
            Some(CapabilityKind::Device)
        );
        assert_eq!(
            CapabilityKind::required_for_path("/api/internal/lent/proxy"),
            Some(CapabilityKind::Lent)
        );
        assert_eq!(
            CapabilityKind::required_for_path("/api/internal/bots"),
            Some(CapabilityKind::Agents)
        );
        assert_eq!(CapabilityKind::required_for_path("/api/bots"), None);
    }

    #[test]
    fn bearer_stability_across_warm_turns_and_revocation_on_thread_reset() {
        let mut ledger = InternalCapabilityLedger::new();
        let g1 = ledger.begin_generation("th-1", Some("gen-1".into()));
        let t1 = ledger
            .mint_at(
                MintInput::hooks("bot-1", "th-1", g1.clone(), Some("full".into())),
                1_000,
                || "a".repeat(48),
            )
            .unwrap();
        assert_eq!(t1, "a".repeat(48));

        // Re-minting for a new generation with identical grants keeps the exact same bearer.
        let g2 = ledger.begin_generation("th-1", Some("gen-2".into()));
        let t2 = ledger
            .mint_at(
                MintInput::hooks("bot-1", "th-1", g2.clone(), Some("full".into())),
                2_000,
                || "b".repeat(48),
            )
            .unwrap();
        assert_eq!(t2, t1);

        // Changing grants (approval mode) rotates the bearer.
        let g3 = ledger.begin_generation("th-1", Some("gen-3".into()));
        let t3 = ledger
            .mint_at(
                MintInput::hooks("bot-1", "th-1", g3.clone(), Some("ask".into())),
                3_000,
                || "c".repeat(48),
            )
            .unwrap();
        assert_eq!(t3, "c".repeat(48));

        // `revoke_for_thread` clears session credentials so the next turn mints a fresh bearer.
        ledger.revoke_for_thread("th-1");
        let g4 = ledger.begin_generation("th-1", Some("gen-4".into()));
        let t4 = ledger
            .mint_at(
                MintInput::hooks("bot-1", "th-1", g4, Some("ask".into())),
                4_000,
                || "d".repeat(48),
            )
            .unwrap();
        assert_eq!(t4, "d".repeat(48));

        // Minting for an inactive generation fails closed.
        assert!(
            ledger
                .mint_at(
                    MintInput::hooks("bot-1", "th-1", "gen-stale", Some("ask".into())),
                    5_000,
                    || "e".repeat(48),
                )
                .is_err()
        );
    }

    #[test]
    fn late_tool_result_window_honours_owed_tools_only_and_expires() {
        let mut ledger = InternalCapabilityLedger::new();
        let g1 = ledger.begin_generation("th-1", Some("gen-1".into()));
        let token = ledger
            .mint_at(
                MintInput::hooks("bot-1", "th-1", g1.clone(), Some("full".into())),
                10_000,
                || "1".repeat(48),
            )
            .unwrap();
        let auth = format!("Bearer {token}");
        let rows = vec![
            obj(
                json!({ "kind": "activity", "turnId": "turn-1", "tool": { "itemId": "tu-1", "name": "Bash" } }),
            ),
            obj(
                json!({ "kind": "activity", "turnId": "turn-1", "tool": { "itemId": "tu-2", "name": "Read", "fullResult": true } }),
            ),
        ];
        ledger.bind_provider_turn("th-1", &g1, "turn-1", &rows, 10_000);
        ledger.revoke_for_provider_event("th-1", "turn-1", &rows, 10_500);

        // Live capability is gone, but ended-turn late capability holds while tu-1 is still owed.
        assert!(ledger.authorize_live(Some(&auth), 10_600).is_none());
        assert_eq!(
            ledger.authorize_hook(Some(&auth), 10_600),
            Some(AuthorizedHookCap::EndedTurn(EndedTurnCapability {
                bot_id: "bot-1".into(),
                thread_id: "th-1".into(),
            }))
        );
        assert_eq!(
            ledger.late_turn_for(Some(&auth), "th-1", "bot-1", "tu-1", 10_600),
            Some("turn-1".into())
        );
        // Already saved tool is NOT owed.
        assert_eq!(
            ledger.late_turn_for(Some(&auth), "th-1", "bot-1", "tu-2", 10_600),
            None
        );

        // Once tu-1 is saved, the ended-turn bearer is immediately dead (401).
        ledger.late_saved("th-1", "turn-1", "tu-1");
        assert_eq!(ledger.authorize_hook(Some(&auth), 10_700), None);
    }

    #[test]
    fn complete_before_bind_still_remembers_late_window_and_revokes() {
        let mut ledger = InternalCapabilityLedger::new();
        let g1 = ledger.begin_generation("th-1", Some("gen-1".into()));
        let token = ledger
            .mint_at(
                MintInput::hooks("bot-1", "th-1", g1.clone(), Some("full".into())),
                10_000,
                || "2".repeat(48),
            )
            .unwrap();
        let auth = format!("Bearer {token}");
        let rows = vec![obj(
            json!({ "kind": "activity", "turnId": "turn-race", "tool": { "itemId": "tu-race", "name": "Bash" } }),
        )];
        // Complete arrives before bind.
        ledger.revoke_for_provider_event("th-1", "turn-race", &rows, 10_100);
        assert!(ledger.authorize_live(Some(&auth), 10_100).is_some());
        // Now bind runs: immediately revokes live capability and opens late window.
        ledger.bind_provider_turn("th-1", &g1, "turn-race", &rows, 10_200);
        assert!(ledger.authorize_live(Some(&auth), 10_200).is_none());
        assert_eq!(
            ledger.late_turn_for(Some(&auth), "th-1", "bot-1", "tu-race", 10_200),
            Some("turn-race".into())
        );
        // After 10 minutes, window expires.
        assert_eq!(
            ledger.authorize_hook(Some(&auth), 10_200 + LATE_TOOL_RESULT_MS),
            None
        );
    }

    #[test]
    fn internal_body_refusal_matches_original_rules() {
        assert_eq!(
            internal_body_refusal(&json!({ "botId": "b1", "threadId": "t1" }), "b1", "t1"),
            None
        );
        assert_eq!(
            internal_body_refusal(&json!({ "botId": "b2" }), "b1", "t1"),
            Some("the internal capability belongs to a different bot")
        );
        assert_eq!(
            internal_body_refusal(&json!({ "fromBotId": null }), "b1", "t1"),
            Some("the internal capability belongs to a different bot")
        );
        assert_eq!(
            internal_body_refusal(&json!({ "threadId": 42 }), "b1", "t1"),
            Some("the internal capability belongs to a different conversation")
        );
        assert_eq!(
            internal_body_refusal(&json!({ "fromThreadId": "t2" }), "b1", "t1"),
            Some("the internal capability belongs to a different conversation")
        );
        assert_eq!(internal_body_refusal(&json!([1, 2]), "b1", "t1"), None);
    }

    #[test]
    fn retired_turn_registry_bounds_at_limit() {
        let mut reg = RetiredTurnRegistry::new(2);
        reg.add("a");
        reg.add("b");
        reg.add("c");
        assert!(!reg.has("a"));
        assert!(reg.has("b"));
        assert!(reg.has("c"));
    }
}

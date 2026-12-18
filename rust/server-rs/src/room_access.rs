//! May this bot speak into this room, and may work be handed to it there
//! (`server/host/room-access.ts`).
//!
//! The one copy of the room rules every caller maps to its own wording: a bot's `post_to_room`
//! tool and a webhook's room delivery (`roomTalks`), a hand-off into a room or to a bot
//! (`roomHandoffProblem`, `roomRootProblem`, `roomHandoffTarget`), a room's unfinished setup
//! (`roomSetupPending`) and a room job in a thread of its own (`laneRoomThread`).
//!
//! What it reads of the store, of who a conversation is private to, of who looks after a bot and
//! of a person's own MausBot's reach is given by the caller ([`RoomStore`], [`RoomAccess`]).
//! Reach itself is [`crate::peer_reach`]'s.
//!
//! The nodes and parents it is given are hand-offs (`HandoffView`): `botId` and `threadId` are
//! strings, `groupId` a string when present.
//!
//! Replayed against answers recorded from the original (`scripts/record-k003.mjs`).

use serde_json::Value;

use crate::bot_link_protocol::is_linked_id;
use crate::js::{Obj, get, get_str, truthy};
use crate::peer_reach::{LookedAfterBy, peer_allowed, reach_refusal};

/// `PRIVATE_CHAT_ROOM_WRITE` (`server/host/room-access.ts:17`). Security: what is said in a Team
/// Cloud member's private chat never reaches a room.
pub const PRIVATE_CHAT_ROOM_WRITE: &str = "This is a private chat, and nothing said here goes into a room, where others would read it. Hand the work to the bot directly (leave group_id out), or tell the person what you wanted to post so they can post it themselves.";

const NOT_A_MEMBER: &str = "The addressed agent isn't a member of this room; work sent to it again goes to it directly, in a thread of its own";
const LEFT_THE_ROOM: &str = "The addressed agent is no longer a member of this room, so its room job stopped; work sent to it again goes to it directly, in a thread of its own";
const NO_AGENT: &str = "The addressed agent no longer exists";
const NO_ROOM_TASK: &str = "Destination room task no longer exists";

/// Why a bot may not speak into a room (`RoomTalksVerdict`, `server/host/room-access.ts:21-26`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomTalksProblem {
    Dm,
    NotMember,
    Private,
    Setup,
}

impl RoomTalksProblem {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dm => "dm",
            Self::NotMember => "not-member",
            Self::Private => "private",
            Self::Setup => "setup",
        }
    }
}

/// What the room rules read of the store, with the original store's meaning.
pub trait RoomStore {
    /// `store.bot(id)`: an own bot, else a stand-in.
    fn bot(&self, id: &str) -> Option<&Obj>;
    /// `store.group(id)`.
    fn group(&self, id: &str) -> Option<&Obj>;
    /// `store.groupByThread(threadId)`: the room whose thread, or one of whose tasks' threads, it is.
    fn group_by_thread(&self, thread_id: &str) -> Option<&Obj>;
    /// `store.groupTaskByThread(groupId, threadId)`: none in a direct-message room.
    fn group_task_by_thread(&self, group_id: &str, thread_id: &str) -> Option<&Obj>;
    /// `store.taskByThread(botId, threadId)`: an own bot's task.
    fn task_by_thread(&self, bot_id: &str, thread_id: &str) -> Option<&Obj>;
    /// `store.messagesFor(threadId).length`.
    fn message_count(&self, thread_id: &str) -> usize;
}

/// A person's own MausBot reaching the bots they may chat with (`server/host/personal-reach.ts`).
pub trait PersonalReach {
    fn carries(&self, from: &Obj, target: &Obj, from_thread_id: &str, node: &Obj) -> bool;
    /// Why this MausBot cannot reach the bot, when its person decides it; none leaves the usual
    /// refusal.
    fn refusal(&self, from: &Obj, target: &Obj, thread_id: &str) -> Option<String>;
}

/// `createRoomAccess` (`server/host/room-access.ts:31-114`).
pub struct RoomAccess<'a, S: RoomStore> {
    pub store: &'a S,
    /// The person a conversation is private to on a Team Cloud; none elsewhere.
    pub private_to: &'a dyn Fn(&str) -> Option<String>,
    pub looked_after_by: Option<LookedAfterBy<'a>>,
    pub personal_reach: Option<&'a dyn PersonalReach>,
}

fn id(record: &Obj) -> &str {
    get_str(record, "id").unwrap_or("")
}

fn thread_of(record: &Obj) -> &str {
    get_str(record, "threadId").unwrap_or("")
}

/// `node.groupId` when it is set (a non-empty string).
fn group_id(node: &Obj) -> Option<&str> {
    get_str(node, "groupId").filter(|id| !id.is_empty())
}

fn has_member(group: &Obj, bot_id: &str) -> bool {
    get(group, "memberIds")
        .and_then(Value::as_array)
        .is_some_and(|members| members.iter().any(|member| member.as_str() == Some(bot_id)))
}

fn hidden(bot: &Obj) -> bool {
    truthy(get(bot, "hidden"))
}

fn dm(group: &Obj) -> bool {
    truthy(get(group, "dm"))
}

impl<S: RoomStore> RoomAccess<'_, S> {
    fn private(&self, thread_id: &str) -> bool {
        (self.private_to)(thread_id).is_some_and(|person| !person.is_empty())
    }

    fn reach_problem(&self, from: &Obj, bot: &Obj, parent: &Obj, node: &Obj) -> Option<String> {
        if peer_allowed(from, bot) {
            return None;
        }
        let parent_thread = thread_of(parent);
        if let Some(personal) = self.personal_reach
            && personal.carries(from, bot, parent_thread, node)
        {
            return None;
        }
        self.personal_reach
            .and_then(|personal| personal.refusal(from, bot, parent_thread))
            .or_else(|| reach_refusal(from, bot, self.looked_after_by))
    }

    /// `roomRootProblem`: why a room hand-off's root can no longer go where it was addressed.
    pub fn room_root_problem(&self, node: &Obj) -> Option<&'static str> {
        let group = group_id(node).and_then(|id| self.store.group(id));
        let bot = match self.store.bot(thread_bot(node)) {
            Some(bot) if !hidden(bot) => bot,
            _ => return Some(NO_AGENT),
        };
        let Some(group) = group else {
            return Some(NO_ROOM_TASK);
        };
        let task_there = if dm(group) {
            get_str(group, "threadId") == get_str(node, "threadId")
        } else {
            self.store
                .group_task_by_thread(id(group), thread_of(node))
                .is_some()
        };
        if !task_there {
            return Some(NO_ROOM_TASK);
        }
        if !has_member(group, id(bot)) {
            return Some("The addressed agent is no longer a member of this room");
        }
        None
    }

    /// `roomHandoffProblem`: why work addressed to `node` (from `parent`, when a bot sent it) is
    /// refused; none when it may go.
    pub fn room_handoff_problem(&self, node: &Obj, parent: Option<&Obj>) -> Option<String> {
        // A bot of the person's other place is no record here: whether it can be reached is the
        // link's to say.
        if is_linked_id(get_str(node, "botId")) {
            return None;
        }
        let node_group = group_id(node);
        let group = node_group.and_then(|id| self.store.group(id));
        let bot = match self.store.bot(thread_bot(node)) {
            Some(bot) if !hidden(bot) => bot,
            _ => return Some(NO_AGENT.to_owned()),
        };
        if node_group.is_some()
            && group.is_none_or(|group| {
                dm(group)
                    || self
                        .store
                        .group_task_by_thread(id(group), thread_of(node))
                        .is_none()
            })
        {
            return Some(NO_ROOM_TASK.to_owned());
        }
        if node_group.is_none()
            && self
                .store
                .task_by_thread(id(bot), thread_of(node))
                .is_none()
        {
            return Some("Destination bot task no longer exists".to_owned());
        }
        if let Some(group) = group {
            if parent.is_some_and(|parent| self.private(thread_of(parent))) {
                return Some(PRIVATE_CHAT_ROOM_WRITE.to_owned());
            }
            if self.room_setup_pending(group) {
                return Some("Destination room setup is unfinished".to_owned());
            }
            if !has_member(group, id(bot)) {
                return Some(NOT_A_MEMBER.to_owned());
            }
        }
        // A room job in a thread of its own still answers to its room: a member who left it stops.
        let lane_room = self
            .lane_room_thread(node)
            .and_then(|thread| self.store.group_by_thread(&thread));
        if lane_room.is_some_and(|room| !dm(room) && !has_member(room, id(bot))) {
            return Some(LEFT_THE_ROOM.to_owned());
        }
        // Work the person's other place handed over the link has no sender here to check.
        let parent = parent.filter(|parent| !is_linked_id(get_str(parent, "botId")))?;
        let parent_group = group_id(parent);
        let source = parent_group.and_then(|id| self.store.group(id));
        let from = match self.store.bot(thread_bot(parent)) {
            Some(from) if !hidden(from) => from,
            _ => return Some("Source membership or task was removed".to_owned()),
        };
        let source_gone = if parent_group.is_some() {
            source.is_none_or(|source| {
                !has_member(source, id(from))
                    || self
                        .store
                        .group_task_by_thread(id(source), thread_of(parent))
                        .is_none()
            })
        } else {
            self.store
                .task_by_thread(id(from), thread_of(parent))
                .is_none()
        };
        if source_gone {
            return Some("Source membership or task was removed".to_owned());
        }
        if let (Some(source), Some(group)) = (source, group)
            && id(source) == id(group)
            && thread_of(parent) != thread_of(node)
        {
            return Some("Same-room work must stay in the originating conversation".to_owned());
        }
        // A bot's own thread (start_thread's report_back) is no teammate.
        if !(id(from) == id(bot) && node_group.is_none()) {
            let refused = self.reach_problem(from, bot, parent, node);
            if let Some(refused) = refused.filter(|refused| !refused.is_empty()) {
                return Some(refused);
            }
        }
        None
    }

    /// `roomHandoffTarget`: work addressed into a room for a bot outside it goes to that bot
    /// directly, in a thread of its own (`{ botId, threadId }` of the bot's own), so the room's
    /// readers never change. A private chat and an unfinished room keep their refusals: the node
    /// is answered as it is.
    pub fn room_handoff_target(&self, node: &Obj, parent: Option<&Obj>) -> Obj {
        let group = group_id(node).and_then(|id| self.store.group(id));
        let bot = self.store.bot(thread_bot(node));
        let (Some(group), Some(bot)) = (group, bot) else {
            return node.clone();
        };
        if dm(group) || hidden(bot) || has_member(group, id(bot)) {
            return node.clone();
        }
        if parent.is_some_and(|parent| self.private(thread_of(parent)))
            || self.room_setup_pending(group)
        {
            return node.clone();
        }
        let mut target = Obj::new();
        target.insert(
            "botId".into(),
            bot.get("id").cloned().unwrap_or(crate::js::undefined()),
        );
        target.insert(
            "threadId".into(),
            bot.get("threadId")
                .cloned()
                .unwrap_or(crate::js::undefined()),
        );
        target
    }

    /// `laneRoomThread`: the room thread a room job in a thread of its own was opened from.
    pub fn lane_room_thread(&self, node: &Obj) -> Option<String> {
        if group_id(node).is_some() {
            return None;
        }
        let opener = self
            .store
            .task_by_thread(thread_bot(node), thread_of(node))
            .and_then(|task| get(task, "openedBy"))
            .and_then(Value::as_object)?;
        let thread = get_str(opener, "threadId").filter(|thread| !thread.is_empty())?;
        (get_str(opener, "kind") == Some("work")
            && truthy(get(opener, "roomLane"))
            && self.store.group_by_thread(thread).is_some())
        .then(|| thread.to_owned())
    }

    /// `roomTalks`: may this bot speak into this room. `from_thread_id`: the conversation a bot
    /// speaks from; a webhook speaks from none.
    pub fn room_talks(
        &self,
        bot_id: &str,
        group: &Obj,
        from_thread_id: Option<&str>,
    ) -> Result<(), RoomTalksProblem> {
        if dm(group) {
            return Err(RoomTalksProblem::Dm);
        }
        if !has_member(group, bot_id) {
            return Err(RoomTalksProblem::NotMember);
        }
        if from_thread_id.is_some_and(|thread| self.private(thread)) {
            return Err(RoomTalksProblem::Private);
        }
        if self.room_setup_pending(group) {
            return Err(RoomTalksProblem::Setup);
        }
        Ok(())
    }

    /// `roomSetupPending`: a room made with a setup step that was neither finished nor skipped,
    /// and in which nothing has been said yet.
    pub fn room_setup_pending(&self, group: &Obj) -> bool {
        let has_marker =
            group.contains_key("setupCompletedAt") || group.contains_key("setupSkippedAt");
        let unset = |key: &str| get(group, key).is_none_or(Value::is_null);
        !dm(group)
            && has_marker
            && unset("setupCompletedAt")
            && unset("setupSkippedAt")
            && self
                .store
                .message_count(get_str(group, "threadId").unwrap_or(""))
                == 0
    }
}

/// `node.botId`.
fn thread_bot(node: &Obj) -> &str {
    get_str(node, "botId").unwrap_or("")
}

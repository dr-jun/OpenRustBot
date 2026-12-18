//! The parts of `server/bot-visibility.ts` that [`crate::visibility`] leaves out.
//!
//! [`crate::visibility`] ports who sees what on a personal server, where there are no rooms and no
//! conversation has an audience of its own (`groups == []`, `audiences == null`), and is what the
//! front door uses today. This module is the original's rules whole, as `server/host/
//! visibility-host.ts`, `server/bot-owners.ts` and the room checks ask them: rooms and their
//! audience floors, a Team Cloud's audiences (`audience.ts`), what a member may do with a bot
//! (`parseBotAccess`, `accessOf`, `memberLevel`), the arithmetic of audiences (`audienceWithin`,
//! `intersectAudience`, `narrowestAudience`, `roomFeeds`), routines, and which subject a request
//! path names (`pathSubject`, `notFoundFor`).
//!
//! It stands on [`crate::visibility`]: `storedVisibility`, `viewerSees`, `sameAudience`,
//! `entryMatches` and `BotVisibility` are used from there, not written again. [`VisibleSet`] here
//! is the original's class with every argument; on a personal server it answers as
//! [`crate::visibility::VisibleSet`] does.
//!
//! Not ported here: `memberBot` and the frames of a Team Cloud (`withLevel`, `shownConversations`,
//! `namedSharedChat`, `frameForMember` with rooms or audiences), `requestThreadIds`,
//! `bodyThreadIds`, `webhookVisible`, `routineForViewer`, `VisibleSet.ownTask`.
//!
//! Every function is replayed against answers recorded from the original
//! (`scripts/record-k003.mjs`, `crate::k003_replay`).

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use serde_json::{Value, json};

use crate::audience::{AudienceViewer, audience_includes};
use crate::bot_access::{
    BotAccess, BotAccessLevel, access_from_visibility, higher_level, shared_level, visibility_value,
};
use crate::js::{Obj, get, get_str, slice_utf16, trim, utf16_len};
use crate::visibility::{
    self, BotVisibility, MAX_VISIBILITY_PEOPLE, entry_matches, is_restricted, same_audience,
    stored_visibility, viewer_sees,
};

/// `z.string().max(320)`, in UTF-16 units.
const MAX_ENTRY_UTF16_LEN: usize = 320;

/// `ENTRY` (`server/bot-visibility.ts:38`):
/// `/^(?:[^\s@,;<>"]+@[^\s@,;<>"]+\.[^\s@,;<>"]+|@[^\s@,;<>"]+\.[^\s@,;<>"]+)$/` with ECMAScript
/// `\s`. The same test [`crate::visibility`] runs, which keeps it private.
fn entry_valid(entry: &str) -> bool {
    let mut at_index: Option<usize> = None;
    for (idx, ch) in entry.char_indices() {
        if auth_rs::js::is_space(ch) || matches!(ch, ',' | ';' | '<' | '>' | '"') {
            return false;
        }
        if ch == '@' {
            if at_index.is_some() {
                return false;
            }
            at_index = Some(idx);
        }
    }
    let Some(at) = at_index else {
        return false;
    };
    let domain = &entry[at + 1..];
    domain
        .char_indices()
        .any(|(idx, ch)| ch == '.' && idx > 0 && idx + 1 < domain.len())
}

/// What `parseBotAccess` says of a value that is not the shape of a sharing.
pub const ACCESS_SHAPE_ERROR: &str = "access must be { \"everyone\": \"none\" | \"view\" | \"chat\" | \"edit\", \"people\": { email: \"view\" | \"chat\" | \"edit\" } }";

/// `parseBotAccess` (`server/bot-visibility.ts:89-100`): a bot's sharing as a request sends it,
/// every entry an address or `@domain`, at most [`MAX_VISIBILITY_PEOPLE`] of them.
///
/// The shape is zod's (`accessSchema`, strict): exactly `everyone` and `people`, `people` an object
/// whose keys are at most 320 UTF-16 units and whose values are `view`, `chat` or `edit`, read in
/// the original's key order (integer-like keys first). A `__proto__` key is skipped unread, its
/// value too, as zod's record skips it.
pub fn parse_bot_access(value: &Value) -> Result<BotAccess, String> {
    let shape = || ACCESS_SHAPE_ERROR.to_owned();
    let map = value.as_object().ok_or_else(shape)?;
    if map.len() != 2 {
        return Err(shape());
    }
    let everyone = map
        .get("everyone")
        .and_then(Value::as_str)
        .and_then(BotAccessLevel::parse)
        .ok_or_else(shape)?;
    let people = map
        .get("people")
        .and_then(Value::as_object)
        .ok_or_else(shape)?;
    let mut checked: Vec<(&str, BotAccessLevel)> = Vec::new();
    for key in auth_rs::js::object_keys(people) {
        if key == "__proto__" {
            continue;
        }
        if utf16_len(key) > MAX_ENTRY_UTF16_LEN {
            return Err(shape());
        }
        let level = people[key]
            .as_str()
            .and_then(BotAccessLevel::parse_granted)
            .ok_or_else(shape)?;
        checked.push((key, level));
    }
    let mut access = BotAccess {
        everyone,
        people: Vec::new(),
    };
    for (raw, level) in checked {
        let entry = trim(raw).to_lowercase();
        if !entry_valid(&entry) {
            return Err(format!(
                "\"{}\" is not an email address",
                slice_utf16(raw, 0, 80)
            ));
        }
        access.set(&entry, level);
    }
    if access.people.len() > MAX_VISIBILITY_PEOPLE {
        return Err(format!("at most {MAX_VISIBILITY_PEOPLE} people"));
    }
    Ok(access)
}

/// `accessOf` (`server/bot-visibility.ts:106-110`): the bot's sharing; one set before levels
/// existed means what its visibility meant, and a damaged stored value gives nobody more than
/// viewing it. `access` and `visibility` are read raw, as stored.
pub fn access_of(bot: &Obj) -> BotAccess {
    match bot.get("access") {
        None => access_from_visibility(Some(&stored_visibility(bot.get("visibility")))),
        Some(access) => parse_bot_access(access).unwrap_or_else(|_| BotAccess::nobody()),
    }
}

/// `memberLevel` (`server/bot-visibility.ts:114-119`): what a Team Cloud member may do with the
/// bot. Seeing it is its visibility's to decide; the owner can always edit; anyone who sees it
/// can at least view it.
pub fn member_level(bot: &Obj, email: Option<&str>) -> BotAccessLevel {
    let address = email
        .map(|email| trim(email).to_lowercase())
        .unwrap_or_default();
    let member = visibility::Viewer::Member {
        email: Some(address.clone()),
    };
    if !viewer_sees(&member, bot.get("visibility")) {
        return BotAccessLevel::None;
    }
    if !address.is_empty() && crate::roster::bot_owner(bot).as_deref() == Some(address.as_str()) {
        return BotAccessLevel::Edit;
    }
    higher_level(
        shared_level(&access_of(bot), &address),
        BotAccessLevel::View,
    )
}

/// `audienceWithin` on two visibilities already read.
fn within(small: &BotVisibility, large: &BotVisibility) -> bool {
    match (small, large) {
        (_, BotVisibility::Everyone) | (BotVisibility::Admins, _) => true,
        (BotVisibility::Everyone, _) | (_, BotVisibility::Admins) => false,
        (BotVisibility::People(small), BotVisibility::People(large)) => small.iter().all(|entry| {
            large.contains(entry)
                || (!entry.starts_with('@')
                    && large
                        .iter()
                        .any(|other| other.starts_with('@') && entry_matches(other, entry)))
        }),
    }
}

/// `audienceWithin` (`server/bot-visibility.ts:130-137`): everyone who may see `inner` may see
/// `outer`. `None` is `undefined`.
pub fn audience_within(inner: Option<&Value>, outer: Option<&Value>) -> bool {
    within(&stored_visibility(inner), &stored_visibility(outer))
}

/// `intersectAudience` (`server/bot-visibility.ts:140-152`): an intersection that names nobody is
/// admins only.
///
/// Each kept entry is asked as the original asks it, `audienceWithin({ people: [entry] }, other)`,
/// so both sides are read again: an entry that lowercasing made longer than 320 units, or a side
/// of more than 500 entries, reads as `"admins"` there as it does in the original.
pub fn intersect_audience(a: Option<&Value>, b: Option<&Value>) -> BotVisibility {
    let left = stored_visibility(a);
    let right = stored_visibility(b);
    match (&left, &right) {
        (BotVisibility::Everyone, _) => right,
        (_, BotVisibility::Everyone) => left,
        (BotVisibility::Admins, _) | (_, BotVisibility::Admins) => BotVisibility::Admins,
        (BotVisibility::People(left_people), BotVisibility::People(right_people)) => {
            let left_again = stored_visibility(Some(&visibility_value(&left)));
            let right_again = stored_visibility(Some(&visibility_value(&right)));
            let alone = |entry: &String| stored_visibility(Some(&json!({ "people": [entry] })));
            let mut people: Vec<String> = Vec::new();
            let kept = left_people
                .iter()
                .filter(|entry| within(&alone(entry), &right_again))
                .chain(
                    right_people
                        .iter()
                        .filter(|entry| within(&alone(entry), &left_again)),
                );
            for entry in kept {
                if !people.contains(entry) {
                    people.push(entry.clone());
                }
            }
            if people.is_empty() {
                BotVisibility::Admins
            } else {
                BotVisibility::People(people)
            }
        }
    }
}

/// `narrowestAudience` (`server/bot-visibility.ts:154-156`): every value intersected, from
/// `"everyone"`.
pub fn narrowest_audience(values: &[Option<&Value>]) -> BotVisibility {
    values.iter().fold(BotVisibility::Everyone, |floor, value| {
        intersect_audience(Some(&visibility_value(&floor)), *value)
    })
}

/// `audienceEquals` (`server/bot-visibility.ts:158-160`): `sameAudience`.
pub fn audience_equals(a: Option<&Value>, b: Option<&Value>) -> bool {
    same_audience(a, b)
}

/// `roomFeeds` (`server/bot-visibility.ts:163-165`): only when everyone who can see the bot can
/// see every bot in the room.
pub fn room_feeds(member_visibilities: &[Option<&Value>], bot_visibility: Option<&Value>) -> bool {
    member_visibilities
        .iter()
        .all(|visibility| audience_within(bot_visibility, *visibility))
}

/// `defaultBotPerson` (`shared/default-bot.ts`): the lowercased address of the member a Team
/// Cloud MausBot belongs to; empty for any other bot.
pub fn default_bot_person(bot: &Obj) -> String {
    get(bot, "defaultBot")
        .and_then(Value::as_object)
        .and_then(|mark| get_str(mark, "person"))
        .map(|person| trim(person).to_lowercase())
        .unwrap_or_default()
}

/// `Viewer` (`server/bot-visibility.ts:33`) whole: on a Team Cloud an admin session is `all` with
/// its address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Viewer {
    All { email: Option<String> },
    Member { email: Option<String> },
}

impl Viewer {
    /// `SEES_EVERYTHING` (`server/bot-visibility.ts:35`).
    pub fn sees_everything() -> Self {
        Self::All { email: None }
    }

    pub fn is_all(&self) -> bool {
        matches!(self, Self::All { .. })
    }

    pub fn email(&self) -> Option<&str> {
        match self {
            Self::All { email } | Self::Member { email } => email.as_deref(),
        }
    }

    /// The viewer as [`crate::visibility::viewer_sees`] takes it.
    pub fn personal(&self) -> visibility::Viewer {
        match self {
            Self::All { .. } => visibility::Viewer::All,
            Self::Member { email } => visibility::Viewer::Member {
                email: email.clone(),
            },
        }
    }

    /// The original's object: `{ kind, email? }`.
    pub fn to_value(&self) -> Value {
        let (kind, email) = match self {
            Self::All { email } => ("all", email),
            Self::Member { email } => ("member", email),
        };
        match email {
            Some(email) => json!({ "kind": kind, "email": email }),
            None => json!({ "kind": kind }),
        }
    }
}

/// `ThreadOwner` (`server/bot-visibility.ts:185`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadOwner {
    Bot(String),
    Group(String),
}

impl ThreadOwner {
    /// `{ bot }` or `{ group }`.
    pub fn to_value(&self) -> Value {
        match self {
            Self::Bot(id) => json!({ "bot": id }),
            Self::Group(id) => json!({ "group": id }),
        }
    }
}

/// `ThreadAudiences` (`server/bot-visibility.ts:18-27`): a Team Cloud's audience of each
/// conversation and the viewing person's key. The optional members answer none by default.
pub trait ThreadAudiences {
    fn of(&self, thread_id: &str) -> Option<String>;
    fn person(&self) -> Option<String>;
    /// The person whose private chat a routine lives in (`routine-home.ts`).
    fn routine_home(&self, _routine: &Obj) -> Option<String> {
        None
    }
    /// The two people a conversation shared with one person is read by.
    fn readers(&self, _thread_id: &str) -> Option<Vec<String>> {
        None
    }
}

/// Who owns a conversation, as a caller of [`VisibleSet::new`] answers it.
pub type OwnerOf = Rc<dyn Fn(&str) -> Option<ThreadOwner>>;

fn records_by_id(records: &[Obj]) -> Obj {
    // A `Map` keyed by id: a later record of an id takes the place of the earlier one.
    let mut out = Obj::new();
    for record in records {
        if let Some(id) = get_str(record, "id") {
            out.insert(id.to_owned(), Value::Object(record.clone()));
        }
    }
    out
}

fn member_ids(group: &Obj) -> impl Iterator<Item = &str> {
    get(group, "memberIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn task_threads(record: &Obj) -> impl Iterator<Item = &str> {
    get(record, "tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|task| get_str(task, "threadId"))
}

/// `VisibleSet` (`server/bot-visibility.ts:187-338`) with rooms, an owner lookup and audiences.
///
/// Every bot and room record is taken to have a string `id` (the store's invariant); one without
/// is left out. What it is built from is copied, so it answers for the records as they were.
pub struct VisibleSet {
    everything: bool,
    bots: Obj,
    groups: Obj,
    viewer: Viewer,
    owner_of: Option<OwnerOf>,
    audiences: Option<Rc<dyn ThreadAudiences>>,
    threads: OnceCell<HashMap<String, ThreadOwner>>,
    bot_memo: RefCell<HashMap<String, bool>>,
}

impl VisibleSet {
    /// `new VisibleSet(bots, groups, viewer, ownerOf?, audiences?)`. On a Team Cloud nobody's view
    /// is everything, an admin's included: each conversation has its own audience.
    pub fn new(
        bots: &[Obj],
        groups: &[Obj],
        viewer: Viewer,
        owner_of: Option<OwnerOf>,
        audiences: Option<Rc<dyn ThreadAudiences>>,
    ) -> Self {
        let everything = audiences.is_none()
            && (viewer.is_all()
                || (!bots.iter().any(|bot| is_restricted(bot.get("visibility")))
                    && !groups
                        .iter()
                        .any(|group| is_restricted(group.get("audienceFloor")))));
        let (bots, groups) = if everything {
            (Obj::new(), Obj::new())
        } else {
            (records_by_id(bots), records_by_id(groups))
        };
        Self {
            everything,
            bots,
            groups,
            viewer,
            owner_of,
            audiences,
            threads: OnceCell::new(),
            bot_memo: RefCell::new(HashMap::new()),
        }
    }

    pub fn everything(&self) -> bool {
        self.everything
    }

    /// A non-admin session, even one that can see every bot.
    pub fn member(&self) -> bool {
        matches!(self.viewer, Viewer::Member { .. })
    }

    /// Conversations have audiences of their own (a Team Cloud).
    pub fn filters_threads(&self) -> bool {
        self.audiences.is_some()
    }

    pub fn viewer(&self) -> &Viewer {
        &self.viewer
    }

    fn bot_record(&self, id: &str) -> Option<&Obj> {
        self.bots.get(id).and_then(Value::as_object)
    }

    fn group_record(&self, id: &str) -> Option<&Obj> {
        self.groups.get(id).and_then(Value::as_object)
    }

    /// `level`: an admin edits every bot it sees; off a Team Cloud a member chats with every bot
    /// they see; on one, the bot's sharing decides (`memberLevel`).
    pub fn level(&self, id: &str) -> BotAccessLevel {
        if !self.bot(id) {
            return BotAccessLevel::None;
        }
        if self.viewer.is_all() {
            return BotAccessLevel::Edit;
        }
        let bot = if self.audiences.is_some() {
            self.bot_record(id)
        } else {
            None
        };
        bot.map_or(BotAccessLevel::Chat, |bot| {
            member_level(bot, self.viewer.email())
        })
    }

    /// `bot`.
    pub fn bot(&self, id: &str) -> bool {
        if self.everything {
            return true;
        }
        if let Some(seen) = self.bot_memo.borrow().get(id) {
            return *seen;
        }
        let bot = self.bot_record(id);
        let seen = if bot.is_some_and(|bot| self.someone_elses_own(bot)) {
            false
        } else {
            self.viewer.is_all()
                || bot
                    .is_some_and(|bot| viewer_sees(&self.viewer.personal(), bot.get("visibility")))
        };
        self.bot_memo.borrow_mut().insert(id.to_owned(), seen);
        seen
    }

    /// `someoneElsesOwn`: on a Team Cloud a person's own MausBot is theirs alone, whatever its
    /// stored sharing says; only a viewer without an address (a session-less local service) sees it.
    fn someone_elses_own(&self, bot: &Obj) -> bool {
        let person = if self.audiences.is_some() {
            default_bot_person(bot)
        } else {
            String::new()
        };
        match self.viewer.email() {
            Some(email) => !person.is_empty() && person != trim(email).to_lowercase(),
            None => false,
        }
    }

    /// `group`.
    pub fn group(&self, id: &str) -> bool {
        if self.everything {
            return true;
        }
        if self.viewer.is_all() {
            return !self
                .group_record(id)
                .is_some_and(|group| member_ids(group).any(|member| !self.bot(member)));
        }
        let Some(group) = self.group_record(id) else {
            return false;
        };
        let members: Vec<&str> = member_ids(group)
            .filter(|member| self.bots.contains_key(*member))
            .collect();
        !members.is_empty()
            && members.iter().all(|member| self.bot(member))
            && viewer_sees(&self.viewer.personal(), group.get("audienceFloor"))
    }

    fn owner(&self, thread_id: &str) -> Option<ThreadOwner> {
        match &self.owner_of {
            Some(owner_of) => owner_of(thread_id),
            None => self.indexed_owner(thread_id),
        }
    }

    /// `thread`: an unknown thread is not visible to a member; on a Team Cloud another person's
    /// conversation is visible to nobody, an admin included.
    pub fn thread(&self, thread_id: &str) -> bool {
        if self.everything {
            return true;
        }
        match self.owner(thread_id) {
            None => self.viewer.is_all() && self.audience_shows(thread_id),
            Some(ThreadOwner::Bot(bot)) => self.bot(&bot) && self.audience_shows(thread_id),
            Some(ThreadOwner::Group(group)) => self.group(&group) && self.audience_shows(thread_id),
        }
    }

    /// `hides`: a conversation that is someone else's, there or deleted.
    pub fn hides(&self, thread_id: &str) -> bool {
        if self.everything {
            return false;
        }
        if self.owner(thread_id).is_some() {
            !self.thread(thread_id)
        } else {
            !self.audience_shows(thread_id)
        }
    }

    fn audience_shows(&self, thread_id: &str) -> bool {
        let Some(audiences) = &self.audiences else {
            return true;
        };
        let Some(audience) = audiences.of(thread_id) else {
            return true;
        };
        let person = audiences.person();
        let sees_room = |group_id: &str| self.group(group_id);
        let viewer = AudienceViewer {
            admin: self.viewer.is_all(),
            person: person.as_deref(),
            sees_room: &sees_room,
        };
        audience_includes(&audience, &viewer)
            || person.as_ref().is_some_and(|person| {
                audiences
                    .readers(thread_id)
                    .is_some_and(|readers| readers.contains(person))
            })
    }

    fn indexed_owner(&self, thread_id: &str) -> Option<ThreadOwner> {
        let threads = self.threads.get_or_init(|| {
            let mut threads = HashMap::new();
            for (id, bot) in &self.bots {
                let Some(bot) = bot.as_object() else { continue };
                if let Some(thread) = get_str(bot, "threadId") {
                    threads.insert(thread.to_owned(), ThreadOwner::Bot(id.clone()));
                }
                for thread in task_threads(bot) {
                    threads.insert(thread.to_owned(), ThreadOwner::Bot(id.clone()));
                }
            }
            for (id, group) in &self.groups {
                let Some(group) = group.as_object() else {
                    continue;
                };
                for thread in get_str(group, "threadId")
                    .into_iter()
                    .chain(task_threads(group))
                {
                    threads
                        .entry(thread.to_owned())
                        .or_insert_with(|| ThreadOwner::Group(id.clone()));
                }
            }
            threads
        });
        threads.get(thread_id).cloned()
    }

    /// `sections`: the departments that hold a bot or room this viewer sees.
    pub fn sections(&self, all: &[String]) -> Vec<String> {
        if self.everything || self.viewer.is_all() {
            return all.to_vec();
        }
        let key = |value: Option<&str>| trim(value.unwrap_or("")).to_owned();
        let mut shown = HashSet::new();
        for (id, bot) in &self.bots {
            if self.bot(id) {
                shown.insert(key(bot.as_object().and_then(|bot| get_str(bot, "section"))));
            }
        }
        for (id, group) in &self.groups {
            if self.group(id) {
                shown.insert(key(group
                    .as_object()
                    .and_then(|group| get_str(group, "section"))));
            }
        }
        all.iter()
            .filter(|section| shown.contains(&key(Some(section))))
            .cloned()
            .collect()
    }

    /// `routineShown`: a routine that lives in someone's private chat is theirs alone.
    pub fn routine_shown(&self, routine: &Obj) -> bool {
        let home = self
            .audiences
            .as_ref()
            .and_then(|audiences| audiences.routine_home(routine));
        match home {
            None => true,
            Some(home) => {
                self.audiences
                    .as_ref()
                    .and_then(|audiences| audiences.person())
                    == Some(home)
            }
        }
    }

    /// `attachment`: refused only when everything referencing it is hidden; an unreferenced one
    /// (a member's own upload) is served.
    pub fn attachment(
        &self,
        name: &str,
        threads_referencing: &mut dyn FnMut(&str) -> Vec<String>,
    ) -> bool {
        if self.everything {
            return true;
        }
        let url = format!("/api/attachments/{name}");
        let mut referenced = false;
        for (id, bot) in &self.bots {
            let avatar = bot.as_object().and_then(|bot| get_str(bot, "avatarUrl"));
            if avatar != Some(url.as_str()) {
                continue;
            }
            if self.bot(id) {
                return true;
            }
            referenced = true;
        }
        for thread_id in threads_referencing(name) {
            if self.thread(&thread_id) {
                return true;
            }
            referenced = true;
        }
        !referenced
    }
}

/// `routineVisible` (`server/bot-visibility.ts:653-658`).
pub fn routine_visible(value: &Obj, visible: &VisibleSet) -> bool {
    if visible.everything() {
        return true;
    }
    if !visible.routine_shown(value) {
        return false;
    }
    if let Some(group) = get_str(value, "groupId").filter(|id| !id.is_empty()) {
        return visible.group(group);
    }
    get_str(value, "botId").is_some_and(|bot| visible.bot(bot))
}

/// `routineRunVisible` (`server/bot-visibility.ts:673-676`): a run that went into someone's
/// private chat is theirs alone.
pub fn routine_run_visible(run: &Obj, visible: &VisibleSet) -> bool {
    routine_visible(run, visible)
        && ["threadId", "resultsThreadId", "sourceThreadId"]
            .into_iter()
            .all(|key| {
                get_str(run, key)
                    .filter(|id| !id.is_empty())
                    .is_none_or(|id| !visible.hides(id))
            })
}

/// `PathSubject` (`server/bot-visibility.ts:340-346`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathSubject {
    Bot(String),
    Thread(String),
    Group(String),
    Routine(String),
    RoutineRun(String),
    Attachment(String),
}

impl PathSubject {
    /// The original's object: `{ kind, id }`, or `{ kind: "attachment", name }`.
    pub fn to_value(&self) -> Value {
        match self {
            Self::Bot(id) => json!({ "kind": "bot", "id": id }),
            Self::Thread(id) => json!({ "kind": "thread", "id": id }),
            Self::Group(id) => json!({ "kind": "group", "id": id }),
            Self::Routine(id) => json!({ "kind": "routine", "id": id }),
            Self::RoutineRun(id) => json!({ "kind": "routine-run", "id": id }),
            Self::Attachment(name) => json!({ "kind": "attachment", "name": name }),
        }
    }

    /// Read back from the original's object.
    pub fn from_value(value: &Value) -> Option<Self> {
        let map = value.as_object()?;
        let id = || get_str(map, "id").map(str::to_owned);
        Some(match get_str(map, "kind")? {
            "bot" => Self::Bot(id()?),
            "thread" => Self::Thread(id()?),
            "group" => Self::Group(id()?),
            "routine" => Self::Routine(id()?),
            "routine-run" => Self::RoutineRun(id()?),
            "attachment" => Self::Attachment(get_str(map, "name")?.to_owned()),
            _ => return None,
        })
    }
}

fn path_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// `^<prefix>([\w-]+)` and what follows the id.
fn path_id<'a>(path: &'a str, prefix: &str) -> Option<(&'a str, &'a str)> {
    let rest = path.strip_prefix(prefix)?;
    let end = rest
        .char_indices()
        .find(|(_, c)| !path_id_char(*c))
        .map_or(rest.len(), |(at, _)| at);
    (end > 0).then(|| (&rest[..end], &rest[end..]))
}

/// `^<prefix>([\w-]+)(?:\/|$)`.
fn path_id_then_slash_or_end<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    path_id(path, prefix)
        .filter(|(_, after)| after.is_empty() || after.starts_with('/'))
        .map(|(id, _)| id)
}

/// `pathSubject` (`server/bot-visibility.ts:348-362`): the bot, conversation, room, routine, run
/// or file a request path names.
pub fn path_subject(path: &str) -> Option<PathSubject> {
    if let Some(id) = path_id_then_slash_or_end(path, "/api/bots/").filter(|id| *id != "order") {
        return Some(PathSubject::Bot(id.to_owned()));
    }
    if let Some(id) = path_id_then_slash_or_end(path, "/api/threads/") {
        return Some(PathSubject::Thread(id.to_owned()));
    }
    if let Some(id) = path_id_then_slash_or_end(path, "/api/groups/").filter(|id| *id != "order") {
        return Some(PathSubject::Group(id.to_owned()));
    }
    if let Some(id) = path_id_then_slash_or_end(path, "/api/routines/").filter(|id| *id != "wake") {
        return Some(PathSubject::Routine(id.to_owned()));
    }
    if let Some((id, _)) = path_id(path, "/api/routine-runs/")
        .filter(|(id, after)| after.starts_with('/') && *id != "seen-all")
    {
        return Some(PathSubject::RoutineRun(id.to_owned()));
    }
    if let Some(name) = path
        .strip_prefix("/api/attachments/")
        .filter(|name| !name.is_empty() && name.chars().all(|c| path_id_char(c) || c == '.'))
    {
        return Some(PathSubject::Attachment(name.to_owned()));
    }
    None
}

/// `notFoundFor` (`server/bot-visibility.ts:390-399`): the same "not found" an unknown id gets, so
/// a member cannot tell a restricted bot from a missing one.
pub fn not_found_for(subject: &PathSubject) -> &'static str {
    match subject {
        PathSubject::Bot(_) => "no such bot",
        PathSubject::Thread(_) => "no such conversation",
        PathSubject::Group(_) => "no such channel",
        PathSubject::Routine(_) => "no such routine",
        PathSubject::RoutineRun(_) => "no such active run",
        PathSubject::Attachment(_) => "no such attachment",
    }
}

//! Who sees what on this server (`server/host/visibility-host.ts`): each session's viewer and its
//! [`VisibleSet`] (kept until the next bot, room or conversation change), the one check every
//! request naming a bot, conversation, room, routine or file passes, and the per-conversation
//! filter a list uses. On a Team Cloud an admin is a viewer with a person too: every bot and room,
//! but only their own private chats (`audience.ts`).
//!
//! [`crate::visibility`] and `rust/app` already answer the personal server's share of this
//! (`viewerFor` for a place that is no Team Cloud, `subjectVisible` of a conversation). This module
//! is the host whole, over [`crate::team_visibility::VisibleSet`]: what it needs of the store, the
//! routines and a Team Cloud's audiences it asks through [`VisibilityDeps`], and the clock it reads
//! (`Date.now()`, for the minute a file's conversations are kept) is the deps' too.
//!
//! The host's three caches are the original's, with its limits: who owns a conversation (20,000
//! entries) and each viewer's set (1,000), both dropped by [`VisibilityHost::forget_visibility`],
//! and which conversations name a file (2,000 entries, each kept a minute).
//!
//! Replayed against answers recorded from the original (`scripts/record-k003.mjs`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use auth_rs::{Authority, RequestAuth, Scope};
use serde_json::Value;

use crate::audience::base_bot_id;
use crate::bot_access::visibility_value;
use crate::js::{Obj, get, get_str, trim, truthy};
use crate::team_visibility::{
    OwnerOf, PathSubject, ThreadAudiences, ThreadOwner, Viewer, VisibleSet, audience_equals,
    audience_within, narrowest_audience, room_feeds, routine_run_visible, routine_visible,
};
use crate::visibility::BotVisibility;

const THREAD_OWNERS_MAX: usize = 20_000;
const VISIBLE_SETS_MAX: usize = 1_000;
const ATTACHMENT_THREADS_MAX: usize = 2_000;
const ATTACHMENT_THREADS_MS: i64 = 60_000;

/// What `viewerFor` and `teamCreator` read of a request's `RequestAuth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthView<'a> {
    /// `auth.kind === "loopback"`.
    pub loopback: bool,
    /// `auth.scopes.includes("admin")`.
    pub admin: bool,
    /// `auth.session.email` (a session's only).
    pub email: Option<&'a str>,
    /// `auth.session.membershipAuthority === "team"` (a session's only).
    pub team_member: bool,
}

impl<'a> AuthView<'a> {
    pub fn of(auth: &'a RequestAuth) -> Self {
        match auth {
            RequestAuth::Loopback { scopes, .. } => Self {
                loopback: true,
                admin: scopes.contains(&Scope::Admin),
                email: None,
                team_member: false,
            },
            RequestAuth::Session {
                session, scopes, ..
            } => Self {
                loopback: false,
                admin: scopes.contains(&Scope::Admin),
                email: session.email.as_deref(),
                team_member: session.membership_authority == Some(Authority::Team),
            },
        }
    }
}

/// `viewerFor` (`server/host/visibility-host.ts:26-30`): the owner on this computer, and an admin
/// off a Team Cloud, see everything; a Team Cloud's admin is `all` with their address (`""` when
/// the session has none); anyone else is a member, with their address when they have one.
pub fn viewer_for(auth: &AuthView<'_>, team: bool) -> Viewer {
    if auth.loopback || (auth.admin && !team) {
        return Viewer::sees_everything();
    }
    if auth.admin {
        return Viewer::All {
            email: Some(auth.email.unwrap_or("").to_owned()),
        };
    }
    Viewer::Member {
        email: auth
            .email
            .filter(|email| !email.is_empty())
            .map(str::to_owned),
    }
}

/// What the host asks of the server around it (`VisibilityHostDeps`).
pub trait VisibilityDeps {
    /// `store.bots`: this place's own bots.
    fn bots(&self) -> Vec<Obj>;
    /// `store.groups`.
    fn groups(&self) -> Vec<Obj>;
    /// `store.bot(id)`: an own bot, else a stand-in.
    fn bot(&self, id: &str) -> Option<Obj>;
    /// `store.group(id)`.
    fn group(&self, id: &str) -> Option<Obj>;
    /// `store.botByThread(threadId)`.
    fn bot_by_thread(&self, thread_id: &str) -> Option<Obj>;
    /// `store.groupByThread(threadId)`.
    fn group_by_thread(&self, thread_id: &str) -> Option<Obj>;
    /// `store.patchGroup(id, { audienceFloor })`; `None` is `undefined`: the floor is reset.
    fn patch_group_floor(&self, group_id: &str, audience_floor: Option<Value>);
    /// `routines()?.listRoutines()`; `None` while there are no routines.
    fn list_routines(&self) -> Option<Vec<Obj>>;
    /// `routines()?.listRuns()`.
    fn list_runs(&self) -> Option<Vec<Obj>>;
    /// `audiencesFor(viewer)`: a Team Cloud's audiences as this viewer reads them.
    fn audiences_for(&self, viewer: &Viewer) -> Option<Rc<dyn ThreadAudiences>>;
    /// `threadsReferencing(name)`: the conversations whose messages name this file.
    fn threads_referencing(&self, name: &str) -> Vec<String>;
    /// `Date.now()`.
    fn now(&self) -> i64;
}

struct Inner {
    deps: Rc<dyn VisibilityDeps>,
    team: bool,
    thread_owners: RefCell<HashMap<String, Option<ThreadOwner>>>,
    visible_sets: RefCell<HashMap<String, Rc<VisibleSet>>>,
    attachment_threads: RefCell<HashMap<String, (i64, Vec<String>)>>,
}

impl Inner {
    fn thread_owner(&self, thread_id: &str) -> Option<ThreadOwner> {
        if let Some(owner) = self.thread_owners.borrow().get(thread_id) {
            return owner.clone();
        }
        let owner = match self.deps.bot_by_thread(thread_id) {
            Some(bot) => get_str(&bot, "id").map(|id| ThreadOwner::Bot(id.to_owned())),
            None => self.deps.group_by_thread(thread_id).and_then(|group| {
                get_str(&group, "id").map(|id| ThreadOwner::Group(id.to_owned()))
            }),
        };
        let mut owners = self.thread_owners.borrow_mut();
        if owners.len() >= THREAD_OWNERS_MAX {
            owners.clear();
        }
        owners.insert(thread_id.to_owned(), owner.clone());
        owner
    }

    fn threads_using_attachment(&self, name: &str) -> Vec<String> {
        if let Some((at, threads)) = self.attachment_threads.borrow().get(name)
            && self.deps.now() - at < ATTACHMENT_THREADS_MS
        {
            return threads.clone();
        }
        let threads = self.deps.threads_referencing(name);
        let mut cache = self.attachment_threads.borrow_mut();
        if cache.len() >= ATTACHMENT_THREADS_MAX {
            cache.clear();
        }
        cache.insert(name.to_owned(), (self.deps.now(), threads.clone()));
        threads
    }
}

/// `basename` of `node:path` (POSIX): what follows the last `/`, trailing ones left out.
fn basename(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    path.rfind('/').map_or(path, |at| &path[at + 1..])
}

/// The visibility of each member of a room that is a bot here (`roomMemberAudiences`), read raw:
/// `None` for a bot that has none.
fn member_audiences(deps: &dyn VisibilityDeps, group: &Obj) -> Vec<Option<Value>> {
    get(group, "memberIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|id| deps.bot(id))
        .map(|member| member.get("visibility").cloned())
        .collect()
}

/// The narrowest audience a conversation's readers have: its room's members and floor, or its
/// bot's; none for a conversation no bot or room holds.
fn audience_of(deps: &dyn VisibilityDeps, thread_id: &str) -> Option<BotVisibility> {
    if let Some(group) = deps.group_by_thread(thread_id) {
        let mut values = member_audiences(deps, &group);
        values.push(group.get("audienceFloor").cloned());
        let values: Vec<Option<&Value>> = values.iter().map(Option::as_ref).collect();
        return Some(narrowest_audience(&values));
    }
    let bot = deps.bot_by_thread(thread_id)?;
    Some(narrowest_audience(&[bot.get("visibility")]))
}

/// `createVisibilityHost` (`server/host/visibility-host.ts:23-153`).
pub struct VisibilityHost {
    inner: Rc<Inner>,
}

impl VisibilityHost {
    /// `team`: a Team Cloud, where an admin session is a person too.
    pub fn new(deps: Rc<dyn VisibilityDeps>, team: bool) -> Self {
        Self {
            inner: Rc::new(Inner {
                deps,
                team,
                thread_owners: RefCell::new(HashMap::new()),
                visible_sets: RefCell::new(HashMap::new()),
                attachment_threads: RefCell::new(HashMap::new()),
            }),
        }
    }

    /// `viewerFor`.
    pub fn viewer_for(&self, auth: &AuthView<'_>) -> Viewer {
        viewer_for(auth, self.inner.team)
    }

    /// `threadOwner`: the bot or room a conversation belongs to, kept until
    /// [`Self::forget_visibility`].
    pub fn thread_owner(&self, thread_id: &str) -> Option<ThreadOwner> {
        self.inner.thread_owner(thread_id)
    }

    /// `visibleTo`: one set per viewer (by kind and lowercased address), kept until
    /// [`Self::forget_visibility`].
    pub fn visible_to(&self, viewer: &Viewer) -> Rc<VisibleSet> {
        let key = match viewer {
            Viewer::All { email: None } => "*".to_owned(),
            Viewer::All { email: Some(email) } => format!("admin:{}", trim(email).to_lowercase()),
            Viewer::Member { email } => format!(
                "member:{}",
                email
                    .as_deref()
                    .map(|email| trim(email).to_lowercase())
                    .unwrap_or_default()
            ),
        };
        if let Some(set) = self.inner.visible_sets.borrow().get(&key) {
            return Rc::clone(set);
        }
        let weak: Weak<Inner> = Rc::downgrade(&self.inner);
        let owner_of: OwnerOf = Rc::new(move |thread_id: &str| {
            weak.upgrade()
                .and_then(|inner| inner.thread_owner(thread_id))
        });
        let deps = &self.inner.deps;
        let set = Rc::new(VisibleSet::new(
            &deps.bots(),
            &deps.groups(),
            viewer.clone(),
            Some(owner_of),
            deps.audiences_for(viewer),
        ));
        let mut sets = self.inner.visible_sets.borrow_mut();
        if sets.len() >= VISIBLE_SETS_MAX {
            sets.clear();
        }
        sets.insert(key, Rc::clone(&set));
        set
    }

    /// `forgetVisibility`: after any bot, room or thread change (`store.onChange`).
    pub fn forget_visibility(&self) {
        self.inner.thread_owners.borrow_mut().clear();
        self.inner.visible_sets.borrow_mut().clear();
    }

    /// `threadShown`: whether a list row about this conversation may go to this session; on a
    /// Team Cloud someone else's private chat never.
    pub fn thread_shown(&self, auth: &AuthView<'_>) -> impl Fn(&str) -> bool + use<> {
        let visible = self.visible_to(&self.viewer_for(auth));
        move |thread_id: &str| !visible.hides(thread_id)
    }

    /// `routineFileShown`: on a Team Cloud a file a routine carries is refused when only routines
    /// hidden from the viewer use it and no conversation they read does.
    fn routine_file_shown(&self, name: &str, visible: &VisibleSet) -> bool {
        if !visible.filters_threads() {
            return true;
        }
        let users: Vec<Obj> = self
            .inner
            .deps
            .list_routines()
            .unwrap_or_default()
            .into_iter()
            .filter(|routine| {
                get(routine, "attachments")
                    .and_then(Value::as_array)
                    .is_some_and(|files| {
                        files.iter().any(|file| {
                            file.as_object()
                                .and_then(|file| get_str(file, "path"))
                                .is_some_and(|path| basename(path) == name)
                        })
                    })
            })
            .collect();
        users.is_empty()
            || users
                .iter()
                .any(|routine| routine_visible(routine, visible))
            || self
                .inner
                .threads_using_attachment(name)
                .iter()
                .any(|thread_id| visible.thread(thread_id))
    }

    /// `subjectVisible`: the one check every request naming a subject passes through.
    ///
    /// Security invariant: on a Team Cloud a bot hidden from the viewer and an id no bot has are
    /// refused here alike.
    pub fn subject_visible(&self, subject: &PathSubject, visible: &VisibleSet) -> bool {
        let deps = &self.inner.deps;
        match subject {
            PathSubject::Bot(id) => {
                let bot = deps.bot(id).or_else(|| {
                    if self.inner.team {
                        deps.bot(base_bot_id(id))
                    } else {
                        None
                    }
                });
                match bot {
                    Some(bot) => visible.bot(get_str(&bot, "id").unwrap_or("")),
                    None => !self.inner.team,
                }
            }
            PathSubject::Thread(id) => self.inner.thread_owner(id).is_none() || visible.thread(id),
            PathSubject::Group(id) => deps.group(id).is_none() || visible.group(id),
            PathSubject::Routine(id) => deps
                .list_routines()
                .and_then(|routines| {
                    routines
                        .into_iter()
                        .find(|routine| get_str(routine, "id") == Some(id.as_str()))
                })
                .is_none_or(|routine| routine_visible(&routine, visible)),
            PathSubject::RoutineRun(id) => deps
                .list_runs()
                .and_then(|runs| {
                    runs.into_iter()
                        .find(|run| get_str(run, "id") == Some(id.as_str()))
                })
                .is_none_or(|run| routine_run_visible(&run, visible)),
            PathSubject::Attachment(name) => {
                let inner = &self.inner;
                visible.attachment(name, &mut |name| inner.threads_using_attachment(name))
                    && self.routine_file_shown(name, visible)
            }
        }
    }

    /// `hiddenRoutineTarget`: a member may schedule a routine only for a bot or room they can see.
    pub fn hidden_routine_target(
        &self,
        body: &Value,
        visible: &VisibleSet,
    ) -> Option<&'static str> {
        if visible.everything() {
            return None;
        }
        let body = body.as_object()?;
        let deps = &self.inner.deps;
        if let Some(bot) = get_str(body, "botId")
            && deps.bot(bot).is_some()
            && !visible.bot(bot)
        {
            return Some("no such bot");
        }
        if let Some(group) = get_str(body, "groupId")
            && deps.group(group).is_some()
            && !visible.group(group)
        {
            return Some("no such channel");
        }
        None
    }

    /// `roomMemberAudiences`: each member's visibility, raw (`None` where a member has none).
    pub fn room_member_audiences(&self, group: &Obj) -> Vec<Option<Value>> {
        member_audiences(self.inner.deps.as_ref(), group)
    }

    /// `roomFeedsBot`: whether what is said in this room may reach this bot's turns.
    pub fn room_feeds_bot(&self, group: &Obj, bot: &Obj) -> bool {
        let mut values = self.room_member_audiences(group);
        values.push(group.get("audienceFloor").cloned());
        let values: Vec<Option<&Value>> = values.iter().map(Option::as_ref).collect();
        room_feeds(&values, bot.get("visibility"))
    }

    /// `readableByThreadAudience`: of the conversations `can_read` allows, those whose readers
    /// include everyone who reads `thread_id`. The audience of `thread_id` is read now; each other
    /// conversation's when it is asked about.
    pub fn readable_by_thread_audience<F: Fn(&str) -> bool + 'static>(
        &self,
        thread_id: &str,
        can_read: F,
    ) -> impl Fn(&str) -> bool + use<F> {
        let deps = Rc::clone(&self.inner.deps);
        let audience = audience_of(deps.as_ref(), thread_id).map(|vis| visibility_value(&vis));
        move |other: &str| {
            let Some(audience) = &audience else {
                return false;
            };
            if !can_read(other) {
                return false;
            }
            audience_of(deps.as_ref(), other).is_some_and(|source| {
                audience_within(Some(audience), Some(&visibility_value(&source)))
            })
        }
    }

    /// `settleRoomFloor`: a room's floor stays at the narrowest audience it ever had, set before a
    /// restricted bot can leave; only an admin's explicit reset widens it.
    pub fn settle_room_floor(&self, group: &Obj) {
        if truthy(get(group, "dm")) {
            return;
        }
        let mut values = vec![group.get("audienceFloor").cloned()];
        values.extend(self.room_member_audiences(group));
        let values: Vec<Option<&Value>> = values.iter().map(Option::as_ref).collect();
        let next = narrowest_audience(&values);
        let next_value = visibility_value(&next);
        if audience_equals(Some(&next_value), group.get("audienceFloor")) {
            return;
        }
        let floor = (next != BotVisibility::Everyone).then_some(next_value);
        self.inner
            .deps
            .patch_group_floor(get_str(group, "id").unwrap_or(""), floor);
    }
}

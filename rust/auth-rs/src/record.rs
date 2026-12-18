//! What a session is, as `sessions.json` holds it (`sessionSchema`) and as a screen may see it
//! (`PublicSession`).
//!
//! The original keeps a session as a JavaScript object, whose keys are written in the order they were
//! set: the order a pairing, a sign-in or a move-in sets them, the schema's order once the file has
//! been read back, and at the end for a key set later. A record here remembers that order, so the file
//! Rust writes is the file the original would write.

use serde_json::{Map, Value};

use crate::js;

/// What a session may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    Admin,
    Client,
}

/// `SCOPES`: what a pairing opens when it names none.
pub const SCOPES: [Scope; 2] = [Scope::Admin, Scope::Client];

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Client => "client",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "admin" => Some(Self::Admin),
            "client" => Some(Self::Client),
            _ => None,
        }
    }
}

/// A Team Cloud session's role in the team.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TeamRole {
    Owner,
    Admin,
    Member,
}

impl TeamRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Admin => "admin",
            Self::Member => "member",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "owner" => Some(Self::Owner),
            "admin" => Some(Self::Admin),
            "member" => Some(Self::Member),
            _ => None,
        }
    }
}

/// Who vouches for a session's address: the verified portal, or a Team Cloud Admin's signed claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Authority {
    Portal,
    Team,
}

impl Authority {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Portal => "portal",
            Self::Team => "team",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "portal" => Some(Self::Portal),
            "team" => Some(Self::Team),
            _ => None,
        }
    }
}

/// `TeamMember`: the Admin's signed member claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeamMember {
    pub email: String,
    pub role: TeamRole,
}

/// The keys a session may lack, in the schema's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    UserId,
    Email,
    MembershipAuthority,
    TeamRole,
    MemberCheckedAt,
    VouchedAt,
    CookieOnly,
    Owner,
    MoveIn,
    Token,
}

/// `SessionRecord`. The registry is its only writer; what it hands out is a copy.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionRecord {
    pub id: String,
    /// sha256 of the token, in hex: the token itself is never kept.
    pub token_hash: String,
    pub label: String,
    pub scopes: Vec<Scope>,
    pub created_at: f64,
    pub last_seen_at: f64,
    pub expires_at: f64,
    pub user_id: Option<String>,
    pub email: Option<String>,
    pub membership_authority: Option<Authority>,
    pub team_role: Option<TeamRole>,
    /// A team session opened with a code its member made (their phone): when the Admin last vouched.
    pub member_checked_at: Option<f64>,
    /// When the Admin's roster check last found this session's member in the team.
    pub vouched_at: Option<f64>,
    /// A browser sign-in: accepted only as its browser's cookie, never as a bearer token.
    pub cookie_only: bool,
    pub owner: Option<String>,
    /// A Team Cloud's sign-in for moving one bot in.
    pub move_in: Option<String>,
    /// An access token for a script: it ends at `expires_at` and never renews.
    pub token: bool,
    /// The optional keys this record has, in the order the original's object has them.
    order: Vec<Field>,
}

impl SessionRecord {
    pub(crate) fn new(
        id: String,
        token_hash: String,
        label: String,
        scopes: Vec<Scope>,
        now: f64,
        expires_at: f64,
    ) -> Self {
        Self {
            id,
            token_hash,
            label,
            scopes,
            created_at: now,
            last_seen_at: now,
            expires_at,
            user_id: None,
            email: None,
            membership_authority: None,
            team_role: None,
            member_checked_at: None,
            vouched_at: None,
            cookie_only: false,
            owner: None,
            move_in: None,
            token: false,
            order: Vec::new(),
        }
    }

    fn set(&mut self, field: Field) {
        if !self.order.contains(&field) {
            self.order.push(field);
        }
    }

    pub(crate) fn set_user_id(&mut self, value: String) {
        self.user_id = Some(value);
        self.set(Field::UserId);
    }

    pub(crate) fn set_email(&mut self, value: String) {
        self.email = Some(value);
        self.set(Field::Email);
    }

    pub(crate) fn set_membership_authority(&mut self, value: Authority) {
        self.membership_authority = Some(value);
        self.set(Field::MembershipAuthority);
    }

    pub(crate) fn set_team_role(&mut self, value: TeamRole) {
        self.team_role = Some(value);
        self.set(Field::TeamRole);
    }

    pub(crate) fn set_member_checked_at(&mut self, value: f64) {
        self.member_checked_at = Some(value);
        self.set(Field::MemberCheckedAt);
    }

    pub(crate) fn set_vouched_at(&mut self, value: f64) {
        self.vouched_at = Some(value);
        self.set(Field::VouchedAt);
    }

    pub(crate) fn set_cookie_only(&mut self) {
        self.cookie_only = true;
        self.set(Field::CookieOnly);
    }

    pub(crate) fn set_owner(&mut self, value: String) {
        self.owner = Some(value);
        self.set(Field::Owner);
    }

    pub(crate) fn set_move_in(&mut self, value: String) {
        self.move_in = Some(value);
        self.set(Field::MoveIn);
    }

    pub(crate) fn set_token(&mut self) {
        self.token = true;
        self.set(Field::Token);
    }

    /// The record as the original's `JSON.stringify` writes it.
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("id".to_owned(), Value::from(self.id.clone()));
        out.insert("tokenHash".to_owned(), Value::from(self.token_hash.clone()));
        out.insert("label".to_owned(), Value::from(self.label.clone()));
        out.insert("scopes".to_owned(), scopes_value(&self.scopes));
        out.insert("createdAt".to_owned(), js::number(self.created_at));
        out.insert("lastSeenAt".to_owned(), js::number(self.last_seen_at));
        out.insert("expiresAt".to_owned(), js::number(self.expires_at));
        let text = |value: &Option<String>| value.clone().map(Value::from);
        for field in &self.order {
            let (key, value) = match field {
                Field::UserId => ("userId", text(&self.user_id)),
                Field::Email => ("email", text(&self.email)),
                Field::MembershipAuthority => (
                    "membershipAuthority",
                    self.membership_authority
                        .map(|authority| Value::from(authority.as_str())),
                ),
                Field::TeamRole => (
                    "teamRole",
                    self.team_role.map(|role| Value::from(role.as_str())),
                ),
                Field::MemberCheckedAt => {
                    ("memberCheckedAt", self.member_checked_at.map(js::number))
                }
                Field::VouchedAt => ("vouchedAt", self.vouched_at.map(js::number)),
                Field::CookieOnly => ("cookieOnly", self.cookie_only.then_some(Value::Bool(true))),
                Field::Owner => ("owner", text(&self.owner)),
                Field::MoveIn => ("moveIn", text(&self.move_in)),
                Field::Token => ("token", self.token.then_some(Value::Bool(true))),
            };
            if let Some(value) = value {
                out.insert(key.to_owned(), value);
            }
        }
        Value::Object(out)
    }

    /// `sessionSchema.parse`: the record when every key is what the schema allows, with the keys the
    /// schema does not know dropped and the rest in the schema's order.
    fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let string = |key: &str| object.get(key)?.as_str();
        let number = |key: &str| object.get(key)?.as_f64();
        let id = string("id").filter(|id| !id.is_empty())?;
        let token_hash = string("tokenHash").filter(|hash| js::utf16_len(hash) == 64)?;
        let label = string("label").filter(|label| js::utf16_len(label) <= 80)?;
        let scopes = object
            .get("scopes")?
            .as_array()?
            .iter()
            .map(|scope| scope.as_str().and_then(Scope::parse))
            .collect::<Option<Vec<Scope>>>()
            .filter(|scopes| !scopes.is_empty())?;
        let mut record = Self::new(
            id.to_owned(),
            token_hash.to_owned(),
            label.to_owned(),
            scopes,
            number("createdAt")?,
            number("expiresAt")?,
        );
        record.last_seen_at = number("lastSeenAt")?;
        // A key that is there must be what the schema says; `null` is not "absent".
        let text = |key: &str, max: usize| -> Option<Option<String>> {
            match object.get(key) {
                None => Some(None),
                Some(Value::String(text)) if js::utf16_len(text) <= max => Some(Some(text.clone())),
                Some(_) => None,
            }
        };
        let instant = |key: &str| -> Option<Option<f64>> {
            match object.get(key) {
                None => Some(None),
                Some(Value::Number(number)) => Some(number.as_f64()),
                Some(_) => None,
            }
        };
        let flag = |key: &str| -> Option<bool> {
            match object.get(key) {
                None => Some(false),
                Some(Value::Bool(true)) => Some(true),
                Some(_) => None,
            }
        };
        if let Some(user_id) = text("userId", 256)? {
            record.set_user_id(user_id);
        }
        if let Some(email) = text("email", 320)? {
            record.set_email(email);
        }
        match object.get("membershipAuthority") {
            None => {}
            Some(value) => {
                record.set_membership_authority(value.as_str().and_then(Authority::parse)?);
            }
        }
        match object.get("teamRole") {
            None => {}
            Some(value) => record.set_team_role(value.as_str().and_then(TeamRole::parse)?),
        }
        if let Some(at) = instant("memberCheckedAt")? {
            record.set_member_checked_at(at);
        }
        if let Some(at) = instant("vouchedAt")? {
            record.set_vouched_at(at);
        }
        if flag("cookieOnly")? {
            record.set_cookie_only();
        }
        if let Some(owner) = text("owner", 254)? {
            record.set_owner(owner);
        }
        if let Some(bot) = text("moveIn", usize::MAX)? {
            if !is_move_in(&bot) {
                return None;
            }
            record.set_move_in(bot);
        }
        if flag("token")? {
            record.set_token();
        }
        Some(record)
    }
}

/// `/^[\w-]{1,128}$/`.
fn is_move_in(text: &str) -> bool {
    (1..=128).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

pub(crate) fn scopes_value(scopes: &[Scope]) -> Value {
    Value::Array(
        scopes
            .iter()
            .map(|scope| Value::from(scope.as_str()))
            .collect(),
    )
}

/// `fileSchema.safeParse(JSON.parse(text))`: every session of the file, or nothing when the text is
/// not JSON or any one part of it is not what the schema allows.
pub(crate) fn read_file(text: &str) -> Option<Vec<SessionRecord>> {
    let raw: Value = serde_json::from_str(&js::without_lone_surrogates(text)).ok()?;
    let file = raw.as_object()?;
    if file.get("version")?.as_f64()? != 1.0 {
        return None;
    }
    file.get("sessions")?
        .as_array()?
        .iter()
        .map(SessionRecord::from_value)
        .collect()
}

/// `JSON.stringify({ version: 1, sessions }, null, 2) + "\n"`.
pub(crate) fn write_file(sessions: &[SessionRecord]) -> String {
    let mut file = Map::new();
    file.insert("version".to_owned(), Value::from(1));
    file.insert(
        "sessions".to_owned(),
        Value::Array(sessions.iter().map(SessionRecord::to_value).collect()),
    );
    let mut text = js::stringify_pretty(&Value::Object(file));
    text.push('\n');
    text
}

/// `PublicSession`: what a screen may see, never the digest.
#[derive(Clone, Debug, PartialEq)]
pub struct PublicSession {
    pub id: String,
    pub label: String,
    pub scopes: Vec<Scope>,
    pub created_at: f64,
    pub last_seen_at: f64,
    pub expires_at: f64,
    pub email: Option<String>,
    pub owner: Option<String>,
    pub team_role: Option<TeamRole>,
    pub token: bool,
    /// Who this device belongs to, when the server can tell and it is not just the device's own label.
    pub person: Option<String>,
}

impl PublicSession {
    /// `publicSession(record, personName)`.
    pub(crate) fn of(
        record: &SessionRecord,
        person_name: Option<&dyn Fn(&SessionRecord) -> String>,
    ) -> Self {
        let filled = |value: &Option<String>| value.clone().filter(|text| !text.is_empty());
        let person = person_name
            .map(|name| js::trim(&name(record)).to_owned())
            .filter(|person| !person.is_empty() && *person != record.label);
        Self {
            id: record.id.clone(),
            label: record.label.clone(),
            scopes: record.scopes.clone(),
            created_at: record.created_at,
            last_seen_at: record.last_seen_at,
            expires_at: record.expires_at,
            email: filled(&record.email),
            owner: filled(&record.owner),
            team_role: record.team_role,
            token: record.token,
            person,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("id".to_owned(), Value::from(self.id.clone()));
        out.insert("label".to_owned(), Value::from(self.label.clone()));
        out.insert("scopes".to_owned(), scopes_value(&self.scopes));
        out.insert("createdAt".to_owned(), js::number(self.created_at));
        out.insert("lastSeenAt".to_owned(), js::number(self.last_seen_at));
        out.insert("expiresAt".to_owned(), js::number(self.expires_at));
        if let Some(email) = &self.email {
            out.insert("email".to_owned(), Value::from(email.clone()));
        }
        if let Some(owner) = &self.owner {
            out.insert("owner".to_owned(), Value::from(owner.clone()));
        }
        if let Some(role) = self.team_role {
            out.insert("teamRole".to_owned(), Value::from(role.as_str()));
        }
        if self.token {
            out.insert("token".to_owned(), Value::Bool(true));
        }
        if let Some(person) = &self.person {
            out.insert("person".to_owned(), Value::from(person.clone()));
        }
        Value::Object(out)
    }
}

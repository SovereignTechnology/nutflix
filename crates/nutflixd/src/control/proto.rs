//! Protocol 1 of the control socket (`docs/nfx/control.md`): its messages, limits and
//! framing.
//!
//! This file depends on serde and serde_json only, and does no I/O. The manager includes
//! it by path, so both ends are built from the same types; `vectors.json` beside it holds
//! every shape, and the tests at the end of this file run in both crates.
//!
//! The node is strict about what it receives: an unknown method, an unknown field or a
//! value of the wrong type is refused. A client is lenient about what it is sent: it
//! ignores reply fields it does not know and reads an unknown state as
//! [`State::Unknown`], which is what lets an older client manage a newer node.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The protocol's version. A change of meaning bumps it; additions do not (§5).
pub const PROTO: u32 = 1;
/// The largest frame body, in bytes. Both ends refuse a longer one before reading it.
pub const MAX_FRAME: usize = 256 * 1024;
/// Connections a node takes at once. One a client left while the node was at its request
/// counts until that is done: a window that leaves a `publish` to the node has two, and there
/// is room for another client beside it.
pub const MAX_CONNECTIONS: usize = 4;
/// A connection with no request for this long is closed.
pub const IDLE_SECS: u64 = 30;
/// A frame must arrive whole within this long.
pub const FRAME_SECS: u64 = 10;
/// Requests a connection may make in one second.
pub const MAX_PER_SEC: u32 = 20;
/// The least time between two `settings.set`.
pub const SETTINGS_EVERY_SECS: u64 = 10;
/// How long a node looks for an added video's manifest and hash list before it answers
/// `unavailable` (§4.7). A client waits longer than this for the reply to an `add`: one that
/// did not would take a video nobody seeds for a lost connection.
pub const ADD_SECS: u64 = 60;
/// Videos `list` reports in all, over its pages.
pub const MAX_LISTED: usize = 1000;
/// Videos one `list` page reports at most. A node sends fewer when one more would take the
/// reply past [`MAX_FRAME`].
pub const LIST_PAGE: usize = 100;
/// Videos every `list` page but the last holds at least: the length limits keep one video's
/// entry under 6 KiB, so this many always fit a frame.
pub const LIST_PAGE_MIN: usize = 40;
/// Pages a client reads in one pass of `list`, whatever a node sends: enough for
/// [`MAX_LISTED`] videos in pages of [`LIST_PAGE_MIN`].
pub const MAX_LIST_PAGES: usize = MAX_LISTED / LIST_PAGE_MIN;
/// Videos one `lookup` page reports.
pub const LOOKUP_PAGE: usize = 100;
/// Creator keys a node holds.
pub const MAX_KEYS: usize = 16;
/// A `publish` attempt is 16 random bytes, written as this many lowercase hex characters.
pub const ATTEMPT_HEX: usize = 32;
/// `publish` outcomes a node keeps for `publish.status`: those of its latest attempts.
pub const KEPT_ATTEMPTS: usize = 16;

/// Length limits, in characters unless said otherwise.
pub mod limit {
    pub const CLIENT: usize = 64;
    /// A video address, in bytes: `38504:<64 hex>:<namespace>:<video-id>`.
    pub const ADDRESS: usize = 512;
    /// An npub, exactly: `npub1` and 58 more characters.
    pub const NPUB: usize = 63;
    pub const NAMESPACE: usize = 64;
    pub const CURSOR: usize = 256;
    pub const URL: usize = 255;
    pub const RELAYS: usize = 16;
    pub const IROH_RELAYS: usize = 8;
    /// A filesystem path, in bytes.
    pub const PATH: usize = 4096;
    pub const TITLE: usize = 200;
    pub const DESCRIPTION: usize = 10_000;
    pub const ALT: usize = 1000;
    pub const TAGS: usize = 16;
    pub const TAG: usize = 64;
    pub const DETAIL: usize = 200;
    pub const CAP_MIN: u64 = 1 << 30;
    pub const CAP_MAX: u64 = 1 << 50;
}

/// What a node offers, as `hello` lists it. A client uses a method only when its
/// capability is listed.
pub mod cap {
    pub const LIBRARY: &str = "library";
    pub const LOOKUP: &str = "lookup";
    pub const PUBLISH: &str = "publish";
    pub const SETTINGS: &str = "settings";
    pub const SHUTDOWN: &str = "shutdown";
    /// Reserved (§6): no node offers it yet.
    pub const WALLET: &str = "wallet";
}

/// The names of the settings, as `pinned` and an `invalid` or `pinned` error use them.
pub mod setting {
    pub const RELAYS: &str = "relays";
    pub const IROH_RELAYS: &str = "iroh_relays";
    pub const CAP_BYTES: &str = "cap_bytes";
    pub const SEEDING: &str = "seeding";
}

/// Every text a `list` video's `detail` may carry (§4.3), one per cause. A node sends no
/// other: the cause in full, which may name a path, a relay or a peer, goes to its stderr.
pub mod detail {
    /// `unannounced`: the library's videos are not started while sharing is off.
    pub const SHARING_OFF: &str = "sharing is off";
    /// `unannounced`: the node runs nothing for it (kept in part, or not started yet).
    pub const NOT_STARTED: &str = "not started";
    /// `unannounced`: its beacon was not taken by a relay it was due on.
    pub const NO_BEACON: &str = "no relay took its beacon";
    /// `awaiting_relay`: no iroh relay is reached yet, so its beacons would name none.
    pub const AWAITING_RELAY: &str = "waiting for an iroh relay";
    /// `failed`: the node's stderr says why.
    pub const FAILED: &str = "failed; the node's log says why";
    /// All of them.
    pub const ALL: &[&str] = &[SHARING_OFF, NOT_STARTED, NO_BEACON, AWAITING_RELAY, FAILED];
}

/// Every name an error's `field` may carry (§3): the parameters of the methods, and the
/// settings. A node sends no other.
pub const FIELDS: &[&str] = &[
    "proto",
    "client",
    "rev",
    "cursor",
    "a",
    "delete_files",
    "npub",
    "namespace",
    "settings",
    "attempt",
    "package",
    "key",
    "title",
    "description",
    "alt",
    "tags",
    setting::RELAYS,
    setting::IROH_RELAYS,
    setting::CAP_BYTES,
    setting::SEEDING,
];

// ---------------------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------------------

/// Why a frame was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// A length of zero.
    Empty,
    /// A length over [`MAX_FRAME`].
    TooLarge,
    /// The body is not the JSON this end expected.
    Json,
}

impl core::fmt::Display for FrameError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Empty => "an empty frame",
            Self::TooLarge => "a frame over the limit",
            Self::Json => "a frame that is not a valid message",
        })
    }
}

impl std::error::Error for FrameError {}

/// The body length a frame's 4-byte header announces, checked against the limits.
pub fn frame_len(header: [u8; 4]) -> Result<usize, FrameError> {
    match u32::from_be_bytes(header) as usize {
        0 => Err(FrameError::Empty),
        n if n > MAX_FRAME => Err(FrameError::TooLarge),
        n => Ok(n),
    }
}

/// `msg` as one frame: the header, then its JSON. Only what [`decode`] takes is framed: one
/// object that names no member twice, at any depth.
pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, FrameError> {
    let body = serde_json::to_vec(msg).map_err(|_| FrameError::Json)?;
    if body.is_empty() {
        return Err(FrameError::Empty);
    }
    if body.len() > MAX_FRAME {
        return Err(FrameError::TooLarge);
    }
    // A `Serialize` impl can write a member twice; read the bytes back as the far end will.
    match serde_json::from_slice(&body) {
        Ok(Strict(Value::Object(_))) => {}
        _ => return Err(FrameError::Json),
    }
    let len = u32::try_from(body.len()).map_err(|_| FrameError::TooLarge)?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// A frame's body as a message: one JSON object that names no member twice, at any depth.
/// Its shape is checked before `T` reads it, whatever `T` is.
pub fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, FrameError> {
    if body.is_empty() {
        return Err(FrameError::Empty);
    }
    if body.len() > MAX_FRAME {
        return Err(FrameError::TooLarge);
    }
    let Strict(value) = serde_json::from_slice(body).map_err(|_| FrameError::Json)?;
    if !value.is_object() {
        return Err(FrameError::Json);
    }
    serde_json::from_value(value).map_err(|_| FrameError::Json)
}

/// A JSON value read with every member name checked: serde_json keeps the last of two
/// members of one name, so `{"id": 1, "id": 2}` would otherwise read as `{"id": 2}`, and
/// two readers of one frame could each take another value.
struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(StrictVisitor).map(Strict)
    }
}

struct StrictVisitor;

impl<'de> serde::de::Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E>(self, b: bool) -> Result<Value, E> {
        Ok(Value::Bool(b))
    }

    fn visit_i64<E>(self, n: i64) -> Result<Value, E> {
        Ok(Value::Number(n.into()))
    }

    fn visit_u64<E>(self, n: u64) -> Result<Value, E> {
        Ok(Value::Number(n.into()))
    }

    fn visit_f64<E: serde::de::Error>(self, n: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(n)
            .map(Value::Number)
            .ok_or_else(|| E::custom("not a JSON number"))
    }

    fn visit_str<E>(self, s: &str) -> Result<Value, E> {
        Ok(Value::String(s.to_owned()))
    }

    fn visit_string<E>(self, s: String) -> Result<Value, E> {
        Ok(Value::String(s))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(Strict(v)) = seq.next_element()? {
            items.push(v);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut members = serde_json::Map::new();
        while let Some(name) = map.next_key::<String>()? {
            if members.contains_key(&name) {
                return Err(serde::de::Error::custom("a member named twice"));
            }
            let Strict(v) = map.next_value()?;
            members.insert(name, v);
        }
        Ok(Value::Object(members))
    }
}

// ---------------------------------------------------------------------------------------
// Envelopes
// ---------------------------------------------------------------------------------------

/// A request as it travels: `{"id": 7, "method": "list", "params": {...}}`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Request {
    pub id: u32,
    pub method: String,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

impl<'de> Deserialize<'de> for Request {
    /// Only from an object: `[7, "list"]` is not a request.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            id: u32,
            method: String,
            // Only a missing `params` reads as `{}`; an explicit `null` stays null and is
            // refused by [`params_of`].
            #[serde(default = "empty_params")]
            params: Value,
        }
        let Wire { id, method, params } = object(d)?;
        Ok(Self { id, method, params })
    }
}

fn empty_params() -> Value {
    Value::Object(serde_json::Map::new())
}

/// Read a struct from a JSON object and nothing else, one that names no member twice at
/// any depth. serde's derived impls also read a list as the fields in order; the wire has
/// no such form, and a strict reader takes one spelling of each message.
fn object<'de, D: serde::Deserializer<'de>, T: DeserializeOwned>(d: D) -> Result<T, D::Error> {
    let Strict(value) = Strict::deserialize(d)?;
    typed(value).map_err(serde::de::Error::custom)
}

/// A list of structs, each read as by [`object`].
fn objects<'de, D: serde::Deserializer<'de>, T: DeserializeOwned>(
    d: D,
) -> Result<Vec<T>, D::Error> {
    let Strict(Value::Array(items)) = Strict::deserialize(d)? else {
        return Err(serde::de::Error::custom("not a list"));
    };
    items
        .into_iter()
        .map(|v| typed(v).map_err(serde::de::Error::custom))
        .collect()
}

/// [`objects`] for a list a reply may leave out.
fn some_objects<'de, D: serde::Deserializer<'de>, T: DeserializeOwned>(
    d: D,
) -> Result<Option<Vec<T>>, D::Error> {
    objects(d).map(Some)
}

/// `value` as a struct, if it is an object.
fn typed<T: DeserializeOwned>(value: Value) -> Result<T, &'static str> {
    if !value.is_object() {
        return Err("not an object");
    }
    serde_json::from_value(value).map_err(|_| "not this record")
}

/// An optional field, in a request or a reply: left out it is `None`, and given it must be
/// a value of its type. serde would read `null` as left out too; the wire has one spelling
/// of "not given".
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

impl Request {
    /// The request that makes `call`.
    pub fn new(id: u32, call: &Call) -> Self {
        Self {
            id,
            method: call.method().to_owned(),
            params: call.params(),
        }
    }
}

/// A reply as it travels: exactly one of `result` and `error`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reply {
    pub id: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

impl<'de> Deserialize<'de> for Reply {
    /// Only from an object that names no member twice, as [`decode`] reads a frame.
    /// `result` and `error` are each an object or left out: `null` or a list is not this
    /// protocol, so `{"result": {}, "error": null}` is refused, not read as a result. Other
    /// members a newer node adds are skipped.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let Strict(Value::Object(mut map)) = Strict::deserialize(d)? else {
            return Err(D::Error::custom("a reply is an object"));
        };
        let id = map
            .remove("id")
            .ok_or_else(|| D::Error::missing_field("id"))?;
        let id = u32::deserialize(id).map_err(D::Error::custom)?;
        let result = match map.remove("result") {
            Some(r @ Value::Object(_)) => Some(r),
            Some(_) => return Err(D::Error::custom("a result is an object")),
            None => None,
        };
        let error = match map.remove("error") {
            Some(e) => Some(typed::<ErrorBody>(e).map_err(D::Error::custom)?),
            None => None,
        };
        Ok(Self { id, result, error })
    }
}

impl Reply {
    /// A reply carrying `result`. A result that does not write as an object, or that names
    /// a member twice at any depth, is never sent (the far end refuses it): the reply is
    /// [`ErrorCode::Internal`] instead. The written bytes are read back strictly, since
    /// turning a result straight into a [`Value`] would keep only the last of two members.
    pub fn ok<T: Serialize>(id: u32, result: &T) -> Self {
        let written = serde_json::to_vec(result)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Strict>(&bytes).ok());
        match written {
            Some(Strict(v @ Value::Object(_))) => Self {
                id,
                result: Some(v),
                error: None,
            },
            _ => Self::err(id, ErrorCode::Internal),
        }
    }

    /// A reply carrying `code` and its fixed text.
    pub fn err(id: u32, code: ErrorCode) -> Self {
        Self::err_with(id, ErrorBody::new(code))
    }

    /// A reply carrying `error`.
    pub fn err_with(id: u32, error: ErrorBody) -> Self {
        Self {
            id,
            result: None,
            error: Some(error),
        }
    }

    /// What the reply carries, as the type the caller expects. A reply with both parts or
    /// neither, or a result of another shape, is [`ErrorCode::Internal`]: the far end is
    /// not speaking this protocol.
    pub fn into_result<T: DeserializeOwned>(self) -> Result<T, ErrorBody> {
        match (self.result, self.error) {
            (Some(v), None) => typed(v).map_err(|_| ErrorBody::new(ErrorCode::Internal)),
            (None, Some(e)) => Err(e),
            _ => Err(ErrorBody::new(ErrorCode::Internal)),
        }
    }
}

/// `Serialize` and `Deserialize` for a wire enum of names, derived with
/// `#[serde(remote = "Self")]` (so the derived code is the type's own `serialize` and
/// `deserialize` functions): written as its name, and read from a JSON string only. serde's
/// derived reader alone also takes `{"<name>": null}` for a name; the wire has one spelling.
/// A name this end does not know still reads as the enum's `#[serde(other)]` variant.
macro_rules! by_name {
    ($t:ty) => {
        impl Serialize for $t {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                <$t>::serialize(self, s)
            }
        }

        impl<'de> Deserialize<'de> for $t {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let name: serde::de::value::StringDeserializer<D::Error> =
                    serde::de::IntoDeserializer::into_deserializer(String::deserialize(d)?);
                <$t>::deserialize(name)
            }
        }
    };
}

/// Why a request failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    UnknownMethod,
    UnsupportedVersion,
    NotFound,
    Conflict,
    Invalid,
    Pinned,
    OverCap,
    RateLimited,
    TooLarge,
    Unavailable,
    Denied,
    Internal,
    /// A code a newer node sent that this client does not know.
    #[serde(other)]
    Unknown,
}

by_name!(ErrorCode);

impl ErrorCode {
    /// The fixed text of a code. No text of an error ever repeats what the client sent.
    pub fn text(self) -> &'static str {
        match self {
            Self::BadRequest => "not a valid request",
            Self::UnknownMethod => "no such method",
            Self::UnsupportedVersion => "protocol version not supported",
            Self::NotFound => "not found",
            Self::Conflict => "already so",
            Self::Invalid => "a value was refused",
            Self::Pinned => "fixed by the node's command line",
            Self::OverCap => "over the storage cap",
            Self::RateLimited => "too many requests",
            Self::TooLarge => "the frame is over the limit",
            Self::Unavailable => "not available now",
            Self::Denied => "the node will not do that",
            Self::Internal => "the node failed",
            Self::Unknown => "an error this client does not know",
        }
    }
}

/// The `error` part of a reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    #[serde(default)]
    pub message: String,
    /// The field or setting the error is about, where there is one. A name, never a value.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub field: Option<String>,
    /// With `unsupported_version`: the version the node speaks.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub proto: Option<u32>,
}

impl ErrorBody {
    /// `code` with its fixed text.
    pub fn new(code: ErrorCode) -> Self {
        Self {
            code,
            message: code.text().to_owned(),
            field: None,
            proto: None,
        }
    }

    /// `code`, naming the field it is about.
    pub fn about(code: ErrorCode, field: &'static str) -> Self {
        Self {
            field: Some(field.to_owned()),
            ..Self::new(code)
        }
    }
}

impl From<ErrorCode> for ErrorBody {
    fn from(code: ErrorCode) -> Self {
        Self::new(code)
    }
}

// ---------------------------------------------------------------------------------------
// Methods
// ---------------------------------------------------------------------------------------

/// What a request may do (§4): read changes nothing, change alters what the node does,
/// destructive can lose data or stop the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Read,
    Change,
    Destructive,
}

/// A request, by method.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    Hello(Hello),
    Status,
    List(List),
    Sources(VideoRef),
    Routes(VideoRef),
    SettingsGet,
    SettingsSet(SettingsSet),
    Lookup(Lookup),
    Add(VideoRef),
    Pause(VideoRef),
    Resume(VideoRef),
    Remove(Remove),
    Keys,
    KeyCreate,
    Publish(Publish),
    PublishStatus(PublishStatus),
    Shutdown,
}

/// A method that takes no parameters accepts `{}` and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NoParams {}

fn params_of<T: DeserializeOwned>(params: Value) -> Result<T, ErrorBody> {
    // No `params` at all was read as `{}` (see [`Request`]); anything else, `null` among
    // them, must be an object (see [`object`]).
    typed(params).map_err(|_| ErrorBody::new(ErrorCode::BadRequest))
}

fn value_of<T: Serialize>(params: &T) -> Value {
    serde_json::to_value(params).unwrap_or(Value::Null)
}

impl Call {
    /// The method's name on the wire.
    pub fn method(&self) -> &'static str {
        match self {
            Self::Hello(_) => "hello",
            Self::Status => "status",
            Self::List(_) => "list",
            Self::Sources(_) => "sources",
            Self::Routes(_) => "routes",
            Self::SettingsGet => "settings.get",
            Self::SettingsSet(_) => "settings.set",
            Self::Lookup(_) => "lookup",
            Self::Add(_) => "add",
            Self::Pause(_) => "pause",
            Self::Resume(_) => "resume",
            Self::Remove(_) => "remove",
            Self::Keys => "keys",
            Self::KeyCreate => "key.create",
            Self::Publish(_) => "publish",
            Self::PublishStatus(_) => "publish.status",
            Self::Shutdown => "shutdown",
        }
    }

    /// The method's class.
    pub fn class(&self) -> Class {
        match self {
            Self::Hello(_)
            | Self::Status
            | Self::List(_)
            | Self::Sources(_)
            | Self::Routes(_)
            | Self::SettingsGet
            | Self::Lookup(_)
            | Self::Keys
            | Self::PublishStatus(_) => Class::Read,
            Self::SettingsSet(_)
            | Self::Add(_)
            | Self::Pause(_)
            | Self::Resume(_)
            | Self::KeyCreate
            | Self::Publish(_) => Class::Change,
            Self::Remove(_) | Self::Shutdown => Class::Destructive,
        }
    }

    /// The capability a node must list for this method; `hello` needs none.
    pub fn cap(&self) -> Option<&'static str> {
        match self {
            Self::Hello(_) => None,
            Self::Status
            | Self::List(_)
            | Self::Sources(_)
            | Self::Routes(_)
            | Self::Add(_)
            | Self::Pause(_)
            | Self::Resume(_)
            | Self::Remove(_) => Some(cap::LIBRARY),
            Self::Lookup(_) => Some(cap::LOOKUP),
            Self::Keys | Self::KeyCreate | Self::Publish(_) | Self::PublishStatus(_) => {
                Some(cap::PUBLISH)
            }
            Self::SettingsGet | Self::SettingsSet(_) => Some(cap::SETTINGS),
            Self::Shutdown => Some(cap::SHUTDOWN),
        }
    }

    /// The parameters as they travel.
    pub fn params(&self) -> Value {
        match self {
            Self::Hello(p) => value_of(p),
            Self::List(p) => value_of(p),
            Self::Sources(p)
            | Self::Routes(p)
            | Self::Add(p)
            | Self::Pause(p)
            | Self::Resume(p) => value_of(p),
            Self::SettingsSet(p) => value_of(p),
            Self::Lookup(p) => value_of(p),
            Self::Remove(p) => value_of(p),
            Self::Publish(p) => value_of(p),
            Self::PublishStatus(p) => value_of(p),
            Self::Status | Self::SettingsGet | Self::Keys | Self::KeyCreate | Self::Shutdown => {
                value_of(&NoParams {})
            }
        }
    }

    /// The call a request makes, as the node reads it: strict about the method, the
    /// fields and their types, and about every length in [`limit`].
    pub fn parse(request: Request) -> Result<Self, ErrorBody> {
        let p = request.params;
        let call = match request.method.as_str() {
            "hello" => Self::Hello(params_of(p)?),
            "status" => Self::no_params(p, Self::Status)?,
            "list" => Self::List(params_of(p)?),
            "sources" => Self::Sources(params_of(p)?),
            "routes" => Self::Routes(params_of(p)?),
            "settings.get" => Self::no_params(p, Self::SettingsGet)?,
            "settings.set" => Self::SettingsSet(params_of(p)?),
            "lookup" => Self::Lookup(params_of(p)?),
            "add" => Self::Add(params_of(p)?),
            "pause" => Self::Pause(params_of(p)?),
            "resume" => Self::Resume(params_of(p)?),
            "remove" => Self::Remove(params_of(p)?),
            "keys" => Self::no_params(p, Self::Keys)?,
            "key.create" => Self::no_params(p, Self::KeyCreate)?,
            "publish" => Self::Publish(params_of(p)?),
            "publish.status" => Self::PublishStatus(params_of(p)?),
            "shutdown" => Self::no_params(p, Self::Shutdown)?,
            _ => return Err(ErrorBody::new(ErrorCode::UnknownMethod)),
        };
        call.check()?;
        Ok(call)
    }

    fn no_params(params: Value, call: Self) -> Result<Self, ErrorBody> {
        params_of::<NoParams>(params).map(|_| call)
    }

    /// The length limits of [`limit`], no nsec in any field, and no key in a `hello`'s
    /// client name. A client may run this before it sends.
    ///
    /// ADR 0113: an nsec in any field is refused, and the refusal never repeats it. So a
    /// string anywhere in the parameters (in a list, or a setting) that holds `nsec1`, in
    /// any case, is `invalid`, with `field` the parameter it is in. Only `client` is also
    /// refused for 64 hex digits: elsewhere hex names things (a creator, an attempt).
    pub fn check(&self) -> Result<(), ErrorBody> {
        self.check_limits()?;
        if let Value::Object(params) = self.params()
            && let Some((name, _)) = params.iter().find(|(_, value)| holds_nsec(value))
        {
            return Err(
                match FIELDS.iter().copied().find(|field| *field == name.as_str()) {
                    Some(field) => ErrorBody::about(ErrorCode::Invalid, field),
                    None => ErrorBody::new(ErrorCode::Invalid),
                },
            );
        }
        Ok(())
    }

    /// [`Call::check`] but for an nsec outside `client`.
    fn check_limits(&self) -> Result<(), ErrorBody> {
        match self {
            Self::Hello(p) => {
                chars("client", &p.client, 0, limit::CLIENT)?;
                if holds_key(&p.client) {
                    return Err(ErrorBody::about(ErrorCode::Invalid, "client"));
                }
                Ok(())
            }
            Self::Sources(p)
            | Self::Routes(p)
            | Self::Add(p)
            | Self::Pause(p)
            | Self::Resume(p) => p.check(),
            Self::Remove(p) => bytes("a", &p.a, limit::ADDRESS),
            Self::Lookup(p) => {
                npub("npub", &p.npub)?;
                chars("namespace", &p.namespace, 1, limit::NAMESPACE)?;
                match &p.cursor {
                    Some(c) => chars("cursor", c, 1, limit::CURSOR),
                    None => Ok(()),
                }
            }
            Self::List(p) => match &p.cursor {
                Some(c) => chars("cursor", c, 1, limit::CURSOR),
                None => Ok(()),
            },
            Self::SettingsSet(p) => p.settings.check(),
            Self::Publish(p) => p.check(),
            Self::PublishStatus(p) => attempt(&p.attempt),
            Self::Status | Self::SettingsGet | Self::Keys | Self::KeyCreate | Self::Shutdown => {
                Ok(())
            }
        }
    }
}

/// Whether `s` holds what may be a secret key: an nsec, or 64 hex digits in a row, as a key
/// file holds one. A `hello`'s client name that does is refused, and the node logs no part
/// of an address that does, so a key pasted there never reaches a log.
pub fn holds_key(s: &str) -> bool {
    let run = s.bytes().fold((0usize, 0usize), |(longest, now), b| {
        let now = if b.is_ascii_hexdigit() { now + 1 } else { 0 };
        (longest.max(now), now)
    });
    holds_nsec_text(s) || run.0 >= 64
}

/// Whether a parameter's value holds an nsec: a string that does, or one in a list or an
/// object inside it.
fn holds_nsec(value: &Value) -> bool {
    match value {
        Value::String(s) => holds_nsec_text(s),
        Value::Array(items) => items.iter().any(holds_nsec),
        Value::Object(members) => members.values().any(holds_nsec),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// Whether `s` holds the text `nsec1`, in any case: how a secret key in bech32 begins. An
/// npub never does: past its own `npub1`, the bech32 alphabet has no `1`. A node refuses a
/// value that does, and a client never sends one.
pub fn holds_nsec_text(s: &str) -> bool {
    s.as_bytes()
        .windows(5)
        .any(|w| w.eq_ignore_ascii_case(b"nsec1"))
}

/// A `publish` attempt: 16 bytes in lowercase hex, one spelling of each.
fn attempt(a: &str) -> Result<(), ErrorBody> {
    if a.len() != ATTEMPT_HEX || !a.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(ErrorBody::about(ErrorCode::Invalid, "attempt"));
    }
    Ok(())
}

/// An npub as a node writes one: `npub1`, then 58 characters of the bech32 alphabet. Hex is
/// refused: a secret key in hex looks the same as a public one, and `lookup` sends its key
/// to relays as a filter. An nsec is refused by its prefix. The node checks the checksum
/// when it decodes the key.
fn npub(field: &'static str, s: &str) -> Result<(), ErrorBody> {
    const BECH32: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    match s.strip_prefix("npub1") {
        Some(rest) if s.len() == limit::NPUB && rest.bytes().all(|b| BECH32.contains(&b)) => Ok(()),
        _ => Err(ErrorBody::about(ErrorCode::Invalid, field)),
    }
}

fn chars(field: &'static str, s: &str, min: usize, max: usize) -> Result<(), ErrorBody> {
    // A string longer in bytes than four times the limit is over it whatever it holds, so
    // a huge value is never walked character by character.
    if s.len() > max.saturating_mul(4) {
        return Err(ErrorBody::about(ErrorCode::Invalid, field));
    }
    let n = s.chars().count();
    if n < min || n > max {
        return Err(ErrorBody::about(ErrorCode::Invalid, field));
    }
    Ok(())
}

fn bytes(field: &'static str, s: &str, max: usize) -> Result<(), ErrorBody> {
    if s.is_empty() || s.len() > max {
        return Err(ErrorBody::about(ErrorCode::Invalid, field));
    }
    Ok(())
}

/// `hello`: the first request on a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub proto: u32,
    /// Who is asking, for the node's log only.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client: String,
}

/// What `hello` answers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HelloOk {
    pub proto: u32,
    /// The node's version.
    #[serde(default)]
    pub version: String,
    /// The node's public key in hex, the one its beacons are signed with. Absent on a node
    /// started without a key.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub node: Option<String>,
    /// What the node offers ([`cap`]).
    #[serde(default)]
    pub caps: Vec<String>,
    /// The settings its command line fixed ([`setting`]).
    #[serde(default)]
    pub pinned: Vec<String>,
    /// The namespaces of the videos it holds, most used first.
    #[serde(default)]
    pub namespaces: Vec<String>,
}

impl HelloOk {
    /// Whether the node offers `cap`.
    pub fn has(&self, cap: &str) -> bool {
        self.caps.iter().any(|c| c == cap)
    }
}

/// What `status` answers: numbers only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StatusOk {
    #[serde(default)]
    pub downloading: u32,
    #[serde(default)]
    pub seeding: u32,
    #[serde(default)]
    pub paused: u32,
    #[serde(default)]
    pub failed: u32,
    #[serde(default)]
    pub held_bytes: u64,
    #[serde(default)]
    pub cap_bytes: u64,
    #[serde(default)]
    pub relays: u32,
    #[serde(default)]
    pub relays_connected: u32,
    #[serde(default)]
    pub seeding_on: bool,
}

/// `list`: with the revision the client holds, an unchanged list costs one small reply.
/// With `cursor`, a page's `next`, the page after that one.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub rev: Option<u64>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub cursor: Option<String>,
}

/// What `list` answers. With `unchanged` nothing else is set.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListOk {
    pub rev: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub unchanged: bool,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub held_bytes: Option<u64>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub cap_bytes: Option<u64>,
    #[serde(
        default,
        deserialize_with = "some_objects",
        skip_serializing_if = "Option::is_none"
    )]
    pub videos: Option<Vec<Video>>,
    /// The cursor of the next page; absent on the last.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub next: Option<String>,
    /// The node holds more than [`MAX_LISTED`] videos and reported the newest (on the last
    /// page).
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

// serde passes the field by reference.
fn is_false(b: &bool) -> bool {
    !*b
}

/// One video a node holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Video {
    /// Its address, `38504:<creator>:<namespace>:<video-id>`.
    pub a: String,
    /// Its title, capped by the node. Text from the network: a client still cleans it.
    #[serde(default)]
    pub title: String,
    pub state: State,
    /// Why, for a state that has a reason. Capped by the node.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub detail: Option<String>,
    /// Paused by the user; `state` is then the last one it had.
    #[serde(default)]
    pub paused: bool,
    /// Why the node keeps it (NFX-18).
    #[serde(default)]
    pub reasons: Vec<Reason>,
    /// Bytes of the renditions the node keeps; 0 while not known.
    #[serde(default)]
    pub size: u64,
    /// How many of those bytes are in the store.
    #[serde(default)]
    pub held: u64,
    /// Bytes this node fetched from peers since it started.
    #[serde(default)]
    pub received: u64,
    /// Bytes this node sent of it to other nodes since it started. A node from before this
    /// was counted leaves it out.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub sent: Option<u64>,
    /// Seeders the node knows for it, itself not counted.
    #[serde(default)]
    pub seeders: u32,
    /// When it was added, in Unix seconds.
    #[serde(default)]
    pub added_at: u64,
}

/// What the node is doing with a video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "snake_case")]
pub enum State {
    Resolving,
    Fetching,
    Seeding,
    Unannounced,
    AwaitingRelay,
    Serving,
    Deleted,
    Failed,
    /// A state a newer node sent that this client does not know.
    #[serde(other)]
    Unknown,
}

by_name!(State);

/// Why a node keeps a video (NFX-18 §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "snake_case")]
pub enum Reason {
    Watched,
    Downloaded,
    Published,
    #[serde(other)]
    Unknown,
}

by_name!(Reason);

/// The one parameter of the methods that name a video.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoRef {
    pub a: String,
}

impl VideoRef {
    fn check(&self) -> Result<(), ErrorBody> {
        bytes("a", &self.a, limit::ADDRESS)
    }
}

/// What `add` answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddOk {
    pub state: State,
}

/// What a method with nothing to report answers: `{}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Done {}

/// What `sources` answers: who the bytes came from.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SourcesOk {
    #[serde(default, deserialize_with = "objects")]
    pub peers: Vec<Peer>,
}

/// One peer a video's bytes came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    /// The first 8 hex characters of its id.
    pub peer: String,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub blobs: u64,
    #[serde(default)]
    pub open: bool,
}

/// What `routes` answers. It carries IP addresses: a client asks only while its user has
/// the addresses switch on, never keeps the answer and never logs it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RoutesOk {
    #[serde(default, deserialize_with = "objects")]
    pub routes: Vec<Route>,
}

/// How one peer is reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
    pub peer: String,
    pub path: PathKind,
    /// `ip:port` for a direct path, a host name for a relay.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub addr: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub rtt_ms: Option<u32>,
}

/// The kind of path to a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "snake_case")]
pub enum PathKind {
    Direct,
    Relay,
    #[serde(other)]
    Unknown,
}

by_name!(PathKind);

/// The settings the socket reports.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub relays: Vec<String>,
    #[serde(default)]
    pub iroh_relays: Vec<String>,
    #[serde(default)]
    pub cap_bytes: u64,
    #[serde(default)]
    pub seeding: bool,
}

/// What `settings.get` answers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SettingsGetOk {
    #[serde(deserialize_with = "object")]
    pub settings: Settings,
    #[serde(default)]
    pub pinned: Vec<String>,
}

/// `settings.set`: any of the four; a field left out keeps its value.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsSet {
    #[serde(deserialize_with = "object")]
    pub settings: SettingsPatch,
}

/// The fields `settings.set` may carry. One given as `null` is refused, not left out.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub relays: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub iroh_relays: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub cap_bytes: Option<u64>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub seeding: Option<bool>,
}

impl SettingsPatch {
    /// Whether it changes nothing.
    pub fn is_empty(&self) -> bool {
        self.relays.is_none()
            && self.iroh_relays.is_none()
            && self.cap_bytes.is_none()
            && self.seeding.is_none()
    }

    /// Counts and lengths only. What a URL may be is the node's to decide.
    fn check(&self) -> Result<(), ErrorBody> {
        if let Some(relays) = &self.relays {
            if relays.is_empty() || relays.len() > limit::RELAYS {
                return Err(ErrorBody::about(ErrorCode::Invalid, setting::RELAYS));
            }
            for url in relays {
                chars(setting::RELAYS, url, 1, limit::URL)?;
            }
        }
        if let Some(relays) = &self.iroh_relays {
            if relays.len() > limit::IROH_RELAYS {
                return Err(ErrorBody::about(ErrorCode::Invalid, setting::IROH_RELAYS));
            }
            for url in relays {
                chars(setting::IROH_RELAYS, url, 1, limit::URL)?;
            }
        }
        if let Some(cap) = self.cap_bytes
            && !(limit::CAP_MIN..=limit::CAP_MAX).contains(&cap)
        {
            return Err(ErrorBody::about(ErrorCode::Invalid, setting::CAP_BYTES));
        }
        Ok(())
    }
}

/// What `settings.set` answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SettingsSetOk {
    #[serde(default)]
    pub restarted: bool,
}

/// `lookup`: a creator's videos in one namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lookup {
    pub npub: String,
    pub namespace: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub cursor: Option<String>,
}

/// What `lookup` answers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LookupOk {
    #[serde(default, deserialize_with = "objects")]
    pub videos: Vec<Found>,
    /// The cursor of the next page; absent on the last.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub next: Option<String>,
    /// The node stopped reading the creator's manifests at its limit: the creator may have
    /// more videos than the pages show (on every page of such a lookup).
    #[serde(default, skip_serializing_if = "is_false")]
    pub incomplete: bool,
}

/// One video a lookup found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    pub a: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub published_at: u64,
    /// Whether the node already holds it.
    #[serde(default)]
    pub held: bool,
}

/// `remove`: forget one video; its files stay unless `delete_files`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remove {
    pub a: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub delete_files: bool,
}

/// What `remove` answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RemoveOk {
    /// Bytes deleted; 0 when the files stayed.
    #[serde(default)]
    pub deleted_bytes: u64,
}

/// What `keys` answers: the creator keys the node holds, as npubs.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct KeysOk {
    #[serde(default)]
    pub keys: Vec<String>,
}

/// What `key.create` answers: the new key's npub, and nothing else of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyCreateOk {
    pub npub: String,
}

/// `publish`: a package made by `nutflix-package`, under a creator key the node holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publish {
    /// 16 bytes the client drew at random for this publish, in hex ([`ATTEMPT_HEX`]): the
    /// name `publish.status` reads its outcome by.
    pub attempt: String,
    /// The package directory's absolute path.
    pub package: String,
    /// The creator key, by npub.
    pub key: String,
    pub title: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub alt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

impl Publish {
    fn check(&self) -> Result<(), ErrorBody> {
        attempt(&self.attempt)?;
        bytes("package", &self.package, limit::PATH)?;
        npub("key", &self.key)?;
        chars("title", &self.title, 1, limit::TITLE)?;
        if let Some(d) = &self.description {
            chars("description", d, 0, limit::DESCRIPTION)?;
        }
        if let Some(alt) = &self.alt {
            chars("alt", alt, 0, limit::ALT)?;
        }
        if self.tags.len() > limit::TAGS {
            return Err(ErrorBody::about(ErrorCode::Invalid, "tags"));
        }
        for tag in &self.tags {
            chars("tags", tag, 1, limit::TAG)?;
        }
        Ok(())
    }
}

/// What `publish` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishOk {
    /// The new video's address.
    pub a: String,
    /// How many relays took the manifest. Always given: a count left out is not read as 0.
    pub relays: u32,
}

/// `publish.status`: the outcome of the `publish` sent with this attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishStatus {
    pub attempt: String,
}

/// What `publish.status` answers, in one of three forms: still running (nothing else), or
/// what that `publish` answered, its result (`a` and `relays`) or its error (`error`, and
/// `field` where there is one). Any other mix is neither written nor read: a client could
/// not tell a success from a failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct PublishStatusOk {
    pub running: bool,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub a: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub relays: Option<u32>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<ErrorCode>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub field: Option<String>,
}

impl PublishStatusOk {
    /// Whether this is one of the three forms.
    fn form(&self) -> Result<(), &'static str> {
        let outcome = (
            self.a.is_some(),
            self.relays.is_some(),
            self.error.is_some(),
        );
        let running = self.running && outcome == (false, false, false);
        let published = !self.running && outcome == (true, true, false);
        let refused = !self.running && outcome == (false, false, true);
        if !(running || published || refused) || (self.field.is_some() && !refused) {
            return Err("not a publish status");
        }
        Ok(())
    }
}

impl Serialize for PublishStatusOk {
    /// Only one of the three forms: any other fails to write, so [`Reply::ok`] answers
    /// [`ErrorCode::Internal`] rather than send what the far end refuses.
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.form().map_err(serde::ser::Error::custom)?;
        Self::serialize(self, s)
    }
}

impl<'de> Deserialize<'de> for PublishStatusOk {
    /// From an object only, as [`object`] reads one, and only in one of the three forms.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let Strict(value) = Strict::deserialize(d)?;
        if !value.is_object() {
            return Err(D::Error::custom("not an object"));
        }
        let status = Self::deserialize(value).map_err(D::Error::custom)?;
        status.form().map_err(D::Error::custom)?;
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A public key of 32 bytes of one value, as an npub: test material, not a key.
    const NPUB: &str = "npub14w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w4scf6zts";

    /// The largest entry the length limits allow: every string at its limit, in a character
    /// JSON writes as six bytes.
    fn largest_video() -> Video {
        let six = |n: usize| "\u{1}".repeat(n);
        Video {
            a: six(limit::ADDRESS),
            title: six(limit::TITLE),
            state: State::AwaitingRelay,
            detail: Some(six(limit::DETAIL)),
            paused: true,
            reasons: vec![Reason::Watched, Reason::Downloaded, Reason::Published],
            size: u64::MAX,
            held: u64::MAX,
            received: u64::MAX,
            sent: Some(u64::MAX),
            seeders: u32::MAX,
            added_at: u64::MAX,
        }
    }

    #[test]
    fn a_list_page_of_the_least_size_always_fits_a_frame() {
        let one = serde_json::to_vec(&largest_video()).unwrap().len();
        assert!(one < 6 * 1024, "{one} bytes");
        let page = ListOk {
            rev: u64::MAX,
            held_bytes: Some(u64::MAX),
            cap_bytes: Some(u64::MAX),
            videos: Some(vec![largest_video(); LIST_PAGE_MIN]),
            next: Some("\u{1}".repeat(limit::CURSOR)),
            truncated: true,
            ..ListOk::default()
        };
        assert!(encode(&Reply::ok(u32::MAX, &page)).is_ok());
        const { assert!(LIST_PAGE_MIN <= LIST_PAGE) };
        const { assert!(MAX_LIST_PAGES * LIST_PAGE_MIN >= MAX_LISTED) };
    }

    /// Every shape of the protocol, shared by the node and the manager.
    const VECTORS: &str = include_str!("vectors.json");

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Vectors {
        requests: Vec<RequestVector>,
        replies: Vec<ReplyVector>,
        refused: Vec<RefusedVector>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RequestVector {
        name: String,
        class: String,
        cap: Option<String>,
        json: Value,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ReplyVector {
        name: String,
        /// The method whose reply this is, or `error`.
        of: String,
        json: Value,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RefusedVector {
        name: String,
        code: ErrorCode,
        field: Option<String>,
        json: Value,
    }

    fn vectors() -> Vectors {
        serde_json::from_str(VECTORS).expect("vectors.json parses")
    }

    fn class_name(c: Class) -> &'static str {
        match c {
            Class::Read => "read",
            Class::Change => "change",
            Class::Destructive => "destructive",
        }
    }

    #[test]
    fn every_request_vector_parses_and_writes_back_the_same() {
        let v = vectors();
        let mut seen = std::collections::BTreeSet::new();
        for r in v.requests {
            let request: Request = serde_json::from_value(r.json.clone())
                .unwrap_or_else(|e| panic!("{}: {e}", r.name));
            let id = request.id;
            let call = Call::parse(request).unwrap_or_else(|e| panic!("{}: {e:?}", r.name));
            assert_eq!(class_name(call.class()), r.class, "{}", r.name);
            assert_eq!(call.cap(), r.cap.as_deref(), "{}", r.name);
            seen.insert(call.method());
            let back = serde_json::to_value(Request::new(id, &call)).unwrap();
            // A method without parameters may be sent with no `params`; it is written with `{}`.
            let mut want = r.json;
            if want.get("params").is_none() {
                want["params"] = serde_json::json!({});
            }
            assert_eq!(back, want, "{}", r.name);
        }
        // Every method has at least one vector.
        let all = [
            "hello",
            "status",
            "list",
            "sources",
            "routes",
            "settings.get",
            "settings.set",
            "lookup",
            "add",
            "pause",
            "resume",
            "remove",
            "keys",
            "key.create",
            "publish",
            "publish.status",
            "shutdown",
        ];
        for m in all {
            assert!(seen.contains(m), "no request vector for {m}");
        }
        assert_eq!(seen.len(), all.len());
    }

    fn round_trip<T: DeserializeOwned + Serialize>(name: &str, result: Value) {
        let typed: T =
            serde_json::from_value(result.clone()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(serde_json::to_value(&typed).unwrap(), result, "{name}");
    }

    #[test]
    fn every_reply_vector_reads_as_its_type_and_writes_back_the_same() {
        let mut seen = std::collections::BTreeSet::new();
        for r in vectors().replies {
            let reply: Reply = serde_json::from_value(r.json.clone())
                .unwrap_or_else(|e| panic!("{}: {e}", r.name));
            assert_eq!(serde_json::to_value(&reply).unwrap(), r.json, "{}", r.name);
            seen.insert(r.of.clone());
            if r.of == "error" {
                assert!(reply.result.is_none(), "{}", r.name);
                let e = reply.error.expect("an error vector has an error");
                assert_ne!(e.code, ErrorCode::Unknown, "{}", r.name);
                assert_eq!(e.message, e.code.text(), "{}", r.name);
                continue;
            }
            let result = reply.result.expect("a result vector has a result");
            let n = &r.name;
            match r.of.as_str() {
                "hello" => round_trip::<HelloOk>(n, result),
                "status" => round_trip::<StatusOk>(n, result),
                "list" => {
                    // A page with more after it holds at least LIST_PAGE_MIN videos.
                    if result.get("next").is_some() {
                        let videos = result["videos"].as_array().map_or(0, Vec::len);
                        assert!(
                            (LIST_PAGE_MIN..=LIST_PAGE).contains(&videos),
                            "{n}: {videos}"
                        );
                    }
                    round_trip::<ListOk>(n, result)
                }
                "sources" => round_trip::<SourcesOk>(n, result),
                "routes" => round_trip::<RoutesOk>(n, result),
                "settings.get" => round_trip::<SettingsGetOk>(n, result),
                "settings.set" => round_trip::<SettingsSetOk>(n, result),
                "lookup" => round_trip::<LookupOk>(n, result),
                "add" => round_trip::<AddOk>(n, result),
                "pause" | "resume" | "shutdown" => round_trip::<Done>(n, result),
                "remove" => round_trip::<RemoveOk>(n, result),
                "keys" => round_trip::<KeysOk>(n, result),
                "key.create" => round_trip::<KeyCreateOk>(n, result),
                "publish" => round_trip::<PublishOk>(n, result),
                "publish.status" => round_trip::<PublishStatusOk>(n, result),
                other => panic!("{n}: a reply vector of unknown method {other}"),
            }
        }
        for m in [
            "hello",
            "status",
            "list",
            "sources",
            "routes",
            "settings.get",
            "settings.set",
            "lookup",
            "add",
            "pause",
            "resume",
            "remove",
            "keys",
            "key.create",
            "publish",
            "publish.status",
            "shutdown",
            "error",
        ] {
            assert!(seen.contains(m), "no reply vector for {m}");
        }
    }

    #[test]
    fn every_refused_vector_is_refused_with_its_code() {
        for r in vectors().refused {
            let got = match serde_json::from_value::<Request>(r.json) {
                Ok(request) => Call::parse(request).map(|_| ()),
                // A frame that is not a request at all is a bad request.
                Err(_) => Err(ErrorBody::new(ErrorCode::BadRequest)),
            };
            let e = got.expect_err(&r.name);
            assert_eq!(e.code, r.code, "{}", r.name);
            assert_eq!(e.field, r.field, "{}", r.name);
            assert_eq!(e.message, r.code.text(), "{}", r.name);
        }
    }

    #[test]
    fn fields_are_the_parameters_and_settings_the_requests_carry() {
        let v = vectors();
        let mut names = std::collections::BTreeSet::new();
        for r in &v.requests {
            let Some(Value::Object(params)) = r.json.get("params") else {
                continue;
            };
            for (name, value) in params {
                names.insert(name.as_str());
                // The settings `settings.set` carries are named as fields too.
                if name == "settings"
                    && let Value::Object(settings) = value
                {
                    names.extend(settings.keys().map(String::as_str));
                }
            }
        }
        let fields: std::collections::BTreeSet<&str> = FIELDS.iter().copied().collect();
        assert_eq!(names, fields);
        for r in &v.refused {
            if let Some(field) = &r.field {
                assert!(FIELDS.contains(&field.as_str()), "{}: {field}", r.name);
            }
        }
    }

    #[test]
    fn a_client_name_that_holds_a_key_is_refused() {
        let hello = |client: String| {
            Call::Hello(Hello {
                proto: PROTO,
                client,
            })
        };
        for client in [
            format!("nsec1{}", "q".repeat(58)),
            format!("NSEC1{}", "Q".repeat(58)),
            format!("x {}", "7F".repeat(32)),
            "ab".repeat(32),
        ] {
            let e = hello(client.clone()).check().expect_err(&client);
            assert_eq!(
                (e.code, e.field.as_deref()),
                (ErrorCode::Invalid, Some("client"))
            );
        }
        for client in [
            String::new(),
            "nutflix-manager/0.1.0".to_owned(),
            "ab".repeat(31) + "a",
            format!("{} {}", "ab".repeat(15), "ab".repeat(16)),
        ] {
            assert!(hello(client.clone()).check().is_ok(), "{client}");
        }
        // A whole key in hex, as a request the far end parses: made here, so that
        // `vectors.json` holds no key-shaped literal.
        let request: Request = serde_json::from_value(serde_json::json!({
            "id": 1,
            "method": "hello",
            "params": {"proto": PROTO, "client": "7f".repeat(32)},
        }))
        .unwrap();
        let e = Call::parse(request).unwrap_err();
        assert_eq!(
            (e.code, e.field.as_deref(), e.message.as_str()),
            (
                ErrorCode::Invalid,
                Some("client"),
                ErrorCode::Invalid.text()
            )
        );
    }

    #[test]
    fn an_nsec_in_any_field_is_refused_by_its_field_and_never_repeated() {
        // An nsec as a user could paste one: `nsec1` and 58 characters of the bech32
        // alphabet. Made here, so that no key-shaped text is in this file.
        let nsec = format!("nsec1{}", "q".repeat(58));
        let upper = nsec.to_ascii_uppercase();
        let publish = |change: &dyn Fn(&mut Publish)| {
            let mut p = Publish {
                attempt: "0".repeat(ATTEMPT_HEX),
                package: "/home/me/videos/bunny.pkg".into(),
                key: NPUB.into(),
                title: "Big Buck Bunny".into(),
                description: None,
                alt: None,
                tags: vec![],
            };
            change(&mut p);
            Call::Publish(p)
        };
        let set = |relays: Vec<String>, iroh_relays: Option<Vec<String>>| {
            Call::SettingsSet(SettingsSet {
                settings: SettingsPatch {
                    relays: Some(relays),
                    iroh_relays,
                    ..SettingsPatch::default()
                },
            })
        };
        let refused = [
            (publish(&|p| p.title = format!("my key: {nsec}")), "title"),
            (
                publish(&|p| p.description = Some(format!("{upper} is mine"))),
                "description",
            ),
            (publish(&|p| p.alt = Some(nsec.clone())), "alt"),
            (
                publish(&|p| p.tags = vec!["film".into(), nsec.clone()]),
                "tags",
            ),
            (
                publish(&|p| p.package = format!("/home/me/{nsec}")),
                "package",
            ),
            (Call::Add(VideoRef { a: nsec.clone() }), "a"),
            (
                Call::Remove(Remove {
                    a: format!("38504:{upper}"),
                    delete_files: false,
                }),
                "a",
            ),
            (
                Call::List(List {
                    rev: None,
                    cursor: Some(nsec.clone()),
                }),
                "cursor",
            ),
            (
                Call::Lookup(Lookup {
                    npub: NPUB.into(),
                    namespace: "nfx:testnet:1".into(),
                    cursor: Some(upper.clone()),
                }),
                "cursor",
            ),
            // A relay inside the settings is named by the parameter it is in.
            (
                set(
                    vec![
                        "wss://relay.example.org".into(),
                        format!("wss://{nsec}.example.org"),
                    ],
                    None,
                ),
                "settings",
            ),
            (
                set(
                    vec!["wss://relay.example.org".into()],
                    Some(vec![format!("https://iroh.example.org/{upper}")]),
                ),
                "settings",
            ),
            (
                Call::Hello(Hello {
                    proto: PROTO,
                    client: nsec.clone(),
                }),
                "client",
            ),
        ];
        for (call, field) in refused {
            let e = call.check().expect_err(field);
            assert_eq!(
                (e.code, e.field.as_deref(), e.message.as_str()),
                (ErrorCode::Invalid, Some(field), ErrorCode::Invalid.text())
            );
            // The node reads it the same way from the request as it travels, and its reply
            // never repeats it.
            let sent = serde_json::to_value(Request::new(1, &call)).unwrap();
            let request: Request = serde_json::from_value(sent).unwrap();
            let read = Call::parse(request).unwrap_err();
            assert_eq!(read, e, "{field}");
            let reply = serde_json::to_string(&Reply::err_with(1, read)).unwrap();
            assert!(!reply.to_ascii_lowercase().contains("nsec1"), "{reply}");
        }
        // What is not one still passes: the word alone, an npub, and hex where the protocol
        // has it (a creator, an attempt).
        let creator = "7f".repeat(32);
        for call in [
            publish(&|p| p.title = "nsec 1, nsec-1, nsec".into()),
            Call::Add(VideoRef {
                a: format!("38504:{creator}:nfx:testnet:1:big-buck-bunny"),
            }),
            Call::Lookup(Lookup {
                npub: NPUB.into(),
                namespace: "nfx:testnet:1".into(),
                cursor: None,
            }),
        ] {
            assert_eq!(call.check(), Ok(()), "{call:?}");
        }
    }

    #[test]
    fn a_client_reads_what_it_does_not_know() {
        // A newer node: an unknown state, reason, path, error code and reply fields.
        let video: Video = serde_json::from_value(serde_json::json!({
            "a": "38504:x:nfx:testnet:1:v", "state": "verifying", "reasons": ["pinned", "watched"],
            "earned": 12, "added_at": 1
        }))
        .unwrap();
        assert_eq!(video.state, State::Unknown);
        assert_eq!(video.reasons, [Reason::Unknown, Reason::Watched]);
        let route: Route =
            serde_json::from_value(serde_json::json!({"peer": "9f2c41aa", "path": "hop"})).unwrap();
        assert_eq!(route.path, PathKind::Unknown);
        let reply: Reply = serde_json::from_value(serde_json::json!({
            "id": 3, "error": {"code": "wallet_locked", "message": "x", "retry_after": 5}, "trace": 1
        }))
        .unwrap();
        assert_eq!(
            reply.into_result::<Done>().unwrap_err().code,
            ErrorCode::Unknown
        );
        let hello: HelloOk = serde_json::from_value(serde_json::json!({
            "proto": 1, "caps": ["library", "teleport"], "motd": "hi"
        }))
        .unwrap();
        assert!(hello.has(cap::LIBRARY));
        assert!(!hello.has(cap::WALLET));
    }

    #[test]
    fn a_reply_with_both_parts_or_neither_is_not_this_protocol() {
        for json in [
            serde_json::json!({"id": 1}),
            serde_json::json!({"id": 1, "result": {}, "error": {"code": "internal"}}),
        ] {
            let reply: Reply = serde_json::from_value(json).unwrap();
            assert_eq!(
                reply.into_result::<Done>().unwrap_err().code,
                ErrorCode::Internal
            );
        }
        // A member given as `null` is not this protocol either, whatever type would read it.
        for json in [
            serde_json::json!({"id": 1, "result": {}, "error": null}),
            serde_json::json!({"id": 1, "error": null}),
            serde_json::json!({"id": 1, "result": null}),
            serde_json::json!({"id": 1, "result": null, "error": {"code": "internal"}}),
        ] {
            assert!(serde_json::from_value::<Reply>(json).is_err());
        }
        // Nor is a reply naming a member twice, read by serde_json without `decode`.
        for text in [
            r#"{"id":1,"id":2,"result":{}}"#,
            r#"{"id":1,"result":{"keys":[],"keys":["npub1x"]}}"#,
        ] {
            assert!(serde_json::from_str::<Reply>(text).is_err(), "{text}");
            assert_eq!(decode::<Reply>(text.as_bytes()), Err(FrameError::Json));
        }
        assert_eq!(
            Reply::ok(1, &()).error.map(|e| e.code),
            Some(ErrorCode::Internal)
        );
        let reply: Reply = serde_json::from_str(r#"{"id":1,"result":{},"trace":1}"#).unwrap();
        assert_eq!(reply.into_result::<Done>(), Ok(Done {}));
        // A result of another shape too.
        let reply = Reply::ok(1, &serde_json::json!({"keys": 7}));
        assert_eq!(
            reply.into_result::<KeysOk>().unwrap_err().code,
            ErrorCode::Internal
        );
    }

    #[test]
    fn a_record_is_only_ever_read_from_an_object() {
        // serde reads a list as a struct's fields in order; this protocol has no such form.
        for text in [
            r#"{"id":1,"result":["resolving"]}"#,
            r#"{"id":1,"result":[]}"#,
            r#"{"id":1,"result":7}"#,
            r#"{"id":1,"error":["not_found","x"]}"#,
            r#"{"id":1,"error":"not_found"}"#,
        ] {
            assert!(serde_json::from_str::<Reply>(text).is_err(), "{text}");
        }
        // Nor inside a result: each record in it is an object too.
        let read = |result: Value| Reply::ok(1, &result).into_result::<Value>().map(|_| ());
        assert!(read(serde_json::json!({"rev": 1})).is_ok());
        let list = |videos: Value| {
            Reply::ok(1, &serde_json::json!({"rev": 1, "videos": videos})).into_result::<ListOk>()
        };
        assert!(list(serde_json::json!([{"a": "x", "state": "seeding"}])).is_ok());
        assert!(list(serde_json::json!([["x", "", "seeding"]])).is_err());
        assert!(list(Value::Null).is_err());
        for (result, of) in [
            (serde_json::json!({"peers": [["9f2c41aa", 1]]}), "sources"),
            (
                serde_json::json!({"routes": [["9f2c41aa", "direct"]]}),
                "routes",
            ),
            (serde_json::json!({"videos": [["x"]]}), "lookup"),
            (
                serde_json::json!({"settings": [[], [], 1, true]}),
                "settings.get",
            ),
        ] {
            let reply = Reply::ok(1, &result);
            let got = match of {
                "sources" => reply.into_result::<SourcesOk>().map(|_| ()),
                "routes" => reply.into_result::<RoutesOk>().map(|_| ()),
                "lookup" => reply.into_result::<LookupOk>().map(|_| ()),
                _ => reply.into_result::<SettingsGetOk>().map(|_| ()),
            };
            assert_eq!(got.unwrap_err().code, ErrorCode::Internal, "{of}");
        }
        // A result that does not write as an object is never sent.
        assert_eq!(
            Reply::ok(1, &vec![1]).error.map(|e| e.code),
            Some(ErrorCode::Internal)
        );
        // A request read without `decode`: one object, no member named twice, at any depth.
        for text in [
            r#"{"id":1,"id":2,"method":"status"}"#,
            r#"{"id":1,"method":"add","params":{"a":"x","a":"y"}}"#,
            r#"[1,"status"]"#,
        ] {
            assert!(serde_json::from_str::<Request>(text).is_err(), "{text}");
        }
        assert!(serde_json::from_str::<Request>(r#"{"id":1,"method":"status"}"#).is_ok());
    }

    #[test]
    fn encode_frames_only_what_decode_takes() {
        // A `Serialize` impl that writes one member twice.
        struct Twice;
        impl Serialize for Twice {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeMap as _;
                let mut m = s.serialize_map(Some(2))?;
                m.serialize_entry("a", &1)?;
                m.serialize_entry("a", &2)?;
                m.end()
            }
        }
        #[derive(Serialize)]
        struct Outer {
            x: Twice,
        }
        assert_eq!(encode(&Twice), Err(FrameError::Json));
        assert_eq!(encode(&Outer { x: Twice }), Err(FrameError::Json));
        assert!(encode(&serde_json::json!({"a": 1, "b": {"a": 2}})).is_ok());
        // A result is checked as written, before a `Value` keeps only the last `a`.
        for reply in [Reply::ok(1, &Twice), Reply::ok(1, &Outer { x: Twice })] {
            assert_eq!(reply.error.map(|e| e.code), Some(ErrorCode::Internal));
        }
        let fine = Reply::ok(1, &serde_json::json!({"a": 1, "b": {"a": 2}}));
        assert!(fine.result.is_some() && fine.error.is_none());
    }

    #[test]
    fn a_reply_field_is_given_or_left_out_and_never_null() {
        fn refused<T: DeserializeOwned>(v: Value) -> bool {
            serde_json::from_value::<T>(v).is_err()
        }
        assert!(refused::<LookupOk>(
            serde_json::json!({"videos": [], "next": null})
        ));
        assert!(refused::<ListOk>(
            serde_json::json!({"rev": 1, "held_bytes": null})
        ));
        assert!(refused::<ListOk>(
            serde_json::json!({"rev": 1, "cap_bytes": null})
        ));
        assert!(refused::<ListOk>(
            serde_json::json!({"rev": 1, "videos": [], "next": null})
        ));
        assert!(refused::<HelloOk>(
            serde_json::json!({"proto": 1, "node": null})
        ));
        assert!(refused::<RoutesOk>(
            serde_json::json!({"routes": [{"peer": "p", "path": "direct", "addr": null}]})
        ));
        assert!(refused::<ErrorBody>(
            serde_json::json!({"code": "invalid", "field": null})
        ));
        // Left out, each is `None`, as before: the same records without the `null` are read.
        let page: LookupOk = serde_json::from_value(serde_json::json!({"videos": []})).unwrap();
        assert_eq!(page.next, None);
        let list: ListOk = serde_json::from_value(serde_json::json!({"rev": 1})).unwrap();
        assert_eq!(
            (list.held_bytes, list.cap_bytes, list.next),
            (None, None, None)
        );
        assert!(!refused::<HelloOk>(serde_json::json!({"proto": 1})));
        assert!(!refused::<RoutesOk>(
            serde_json::json!({"routes": [{"peer": "p", "path": "direct"}]})
        ));
        assert!(!refused::<ErrorBody>(
            serde_json::json!({"code": "invalid"})
        ));

        // A publish result always says how many relays took it.
        let no_count = Reply {
            id: 1,
            result: Some(serde_json::json!({"a": "38504:x"})),
            error: None,
        };
        let e = no_count.into_result::<PublishOk>().unwrap_err();
        assert_eq!(e.code, ErrorCode::Internal);

        // A name is a JSON string and nothing else; an unknown one still reads as unknown.
        assert!(refused::<ErrorCode>(serde_json::json!({"invalid": null})));
        assert!(refused::<State>(serde_json::json!({"seeding": null})));
        assert!(refused::<Reason>(serde_json::json!({"watched": null})));
        assert!(refused::<PathKind>(serde_json::json!({"direct": null})));
        assert!(refused::<ErrorCode>(serde_json::json!(["invalid"])));
        let code: ErrorCode = serde_json::from_value(serde_json::json!("invalid")).unwrap();
        assert_eq!(code, ErrorCode::Invalid);
        let later: ErrorCode = serde_json::from_value(serde_json::json!("later")).unwrap();
        assert_eq!(later, ErrorCode::Unknown);
        assert_eq!(serde_json::to_value(State::Seeding).unwrap(), "seeding");
        assert!(refused::<PublishStatusOk>(
            serde_json::json!({"running": false, "error": {"invalid": null}})
        ));
    }

    #[test]
    fn a_key_is_named_by_npub_and_nothing_else() {
        let lookup = |npub: &str| {
            Call::Lookup(Lookup {
                npub: npub.into(),
                namespace: "nfx:testnet:1".into(),
                cursor: None,
            })
            .check()
        };
        assert!(lookup(NPUB).is_ok());
        // Hex is refused, whatever key it is: it may be a secret key pasted by mistake.
        for bad in [
            "ab".repeat(32),
            String::new(),
            "npub1".into(),
            "npub1x".into(),
            NPUB.to_uppercase(),
            format!("{NPUB}q"),
            format!("nostr:{NPUB}"),
            NPUB.replace('4', "b"),
        ] {
            let e = lookup(&bad).unwrap_err();
            assert_eq!(
                (e.code, e.field.as_deref()),
                (ErrorCode::Invalid, Some("npub")),
                "{bad}"
            );
        }
        let publish = Call::Publish(Publish {
            attempt: "0".repeat(ATTEMPT_HEX),
            package: "/p".into(),
            key: "ab".repeat(32),
            title: "t".into(),
            description: None,
            alt: None,
            tags: vec![],
        });
        assert_eq!(publish.check().unwrap_err().field.as_deref(), Some("key"));
    }

    #[test]
    fn a_publish_status_is_one_of_its_three_forms() {
        let read = |v: Value| serde_json::from_value::<PublishStatusOk>(v);
        for good in [
            serde_json::json!({"running": true}),
            serde_json::json!({"running": false, "a": "38504:x", "relays": 3}),
            serde_json::json!({"running": false, "error": "invalid", "field": "package"}),
            serde_json::json!({"running": false, "error": "unavailable"}),
            // A newer node's extra member is skipped, as in every reply.
            serde_json::json!({"running": true, "eta": 4}),
        ] {
            assert!(read(good.clone()).is_ok(), "{good}");
        }
        for bad in [
            serde_json::json!({"running": false}),
            serde_json::json!({"running": false, "a": "38504:x"}),
            serde_json::json!({"running": false, "relays": 3}),
            serde_json::json!({"running": false, "a": "38504:x", "relays": 3, "error": "invalid"}),
            serde_json::json!({"running": false, "a": "38504:x", "relays": 3, "field": "package"}),
            serde_json::json!({"running": false, "field": "package"}),
            serde_json::json!({"running": true, "a": "38504:x", "relays": 3}),
            serde_json::json!({"running": true, "error": "invalid"}),
            serde_json::json!({"running": false, "error": null}),
            serde_json::json!({"a": "38504:x", "relays": 3}),
            // Read directly, a list is still not a record.
            serde_json::json!([true]),
            serde_json::json!([false, "38504:x", 3]),
        ] {
            assert!(read(bad.clone()).is_err(), "{bad}");
        }

        // Nor is any other mix written: the node answers `internal` instead.
        let status =
            |running, a: Option<&str>, relays, error, field: Option<&str>| PublishStatusOk {
                running,
                a: a.map(Into::into),
                relays,
                error,
                field: field.map(Into::into),
            };
        for good in [
            status(true, None, None, None, None),
            status(false, Some("38504:x"), Some(3), None, None),
            status(false, None, None, Some(ErrorCode::Invalid), Some("package")),
        ] {
            let reply = Reply::ok(1, &good);
            assert_eq!(reply.into_result::<PublishStatusOk>(), Ok(good));
        }
        for bad in [
            status(false, None, None, None, None),
            status(true, Some("38504:x"), Some(3), None, None),
            status(false, Some("38504:x"), None, None, None),
            status(false, Some("38504:x"), Some(3), None, Some("package")),
        ] {
            let reply = Reply::ok(1, &bad);
            assert_eq!(
                reply.error.map(|e| e.code),
                Some(ErrorCode::Internal),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn frames_are_bounded_before_the_body_is_read() {
        assert_eq!(frame_len([0, 0, 0, 0]), Err(FrameError::Empty));
        assert_eq!(frame_len([0, 0, 0, 1]), Ok(1));
        assert_eq!(frame_len([0, 4, 0, 0]), Ok(MAX_FRAME));
        assert_eq!(frame_len([0, 4, 0, 1]), Err(FrameError::TooLarge));
        assert_eq!(frame_len([0xff; 4]), Err(FrameError::TooLarge));

        let frame = encode(&Request::new(9, &Call::Status)).unwrap();
        let n = frame_len(frame[..4].try_into().unwrap()).unwrap();
        assert_eq!(n, frame.len() - 4);
        let back: Request = decode(&frame[4..]).unwrap();
        assert_eq!(Call::parse(back).unwrap(), Call::Status);

        // A message whose JSON passes the limit is never framed.
        let huge = Reply::ok(1, &serde_json::json!({"x": "x".repeat(MAX_FRAME)}));
        assert_eq!(encode(&huge), Err(FrameError::TooLarge));
        assert_eq!(decode::<Request>(b""), Err(FrameError::Empty));
        assert_eq!(decode::<Request>(b"[1,2]"), Err(FrameError::Json));
        assert_eq!(decode::<Request>(b"[1,\"status\"]"), Err(FrameError::Json));
        assert_eq!(decode::<Request>(b"{\"id\":1}"), Err(FrameError::Json));
        // Only an object is a message, whatever type reads it.
        for body in [&b"[]"[..], b"7", b"\"x\"", b"null"] {
            assert_eq!(decode::<Value>(body), Err(FrameError::Json));
        }
        assert_eq!(decode::<Value>(b" \n{}"), Ok(serde_json::json!({})));
        for msg in [
            serde_json::json!([]),
            serde_json::json!(7),
            serde_json::json!("x"),
            Value::Null,
        ] {
            assert_eq!(encode(&msg), Err(FrameError::Json));
        }
        // A member named twice is refused at any depth, not read as the last one.
        for body in [
            &br#"{"id":"wrong","id":7,"method":"status"}"#[..],
            br#"{"id":7,"method":"add","params":{"a":"x","a":"y"}}"#,
            br#"{"id":7,"method":"settings.set","params":{"settings":{"seeding":true,"seeding":false}}}"#,
            br#"{"id":7,"method":"add","params":{"a":"x","list":[{"k":1,"k":2}]}}"#,
        ] {
            assert_eq!(decode::<Request>(body), Err(FrameError::Json));
            assert_eq!(decode::<Value>(body), Err(FrameError::Json));
        }
        let strict: Request = decode(br#"{"id":7,"method":"add","params":{"a":"x"}}"#).unwrap();
        assert_eq!(
            Call::parse(strict).unwrap(),
            Call::Add(VideoRef { a: "x".into() })
        );
        assert_eq!(
            decode::<Request>(&vec![b' '; MAX_FRAME + 1]),
            Err(FrameError::TooLarge)
        );
    }

    #[test]
    fn lengths_count_characters_and_never_walk_a_huge_value() {
        let title = |s: String| {
            Call::Publish(Publish {
                attempt: "0".repeat(ATTEMPT_HEX),
                package: "/p".into(),
                key: NPUB.into(),
                title: s,
                description: None,
                alt: None,
                tags: vec![],
            })
            .check()
        };
        // 200 characters of four bytes each are within the limit; 201 are not.
        assert!(title("\u{1F600}".repeat(limit::TITLE)).is_ok());
        assert_eq!(
            title("\u{1F600}".repeat(limit::TITLE + 1))
                .unwrap_err()
                .field
                .as_deref(),
            Some("title")
        );
        assert!(title(String::new()).is_err());
        assert!(title("x".repeat(limit::TITLE * 4 + 1)).is_err());
    }

    #[test]
    fn an_error_never_carries_what_was_sent() {
        // A secret key as a client could paste one: 32 bytes of one value in hex, test key
        // material, not a key.
        let secret = "09".repeat(32);
        let secret = secret.as_str();
        let cases = [
            serde_json::json!({"id": 1, "method": secret}),
            serde_json::json!({"id": 1, "method": "add", "params": {"a": secret, "x": secret}}),
            serde_json::json!({"id": 1, "method": "lookup",
                "params": {"npub": secret.repeat(40), "namespace": "nfx:testnet:1"}}),
            serde_json::json!({"id": 1, "method": "publish", "params": {"attempt": "0".repeat(ATTEMPT_HEX),
                "package": "/p", "key": NPUB, "title": secret.repeat(40)}}),
            serde_json::json!({"id": 1, "method": "publish", "params": {"attempt": secret,
                "package": "/p", "key": NPUB, "title": "t"}}),
            serde_json::json!({"id": 1, "method": "publish.status", "params": {"attempt": secret}}),
        ];
        for json in cases {
            let request: Request = serde_json::from_value(json).unwrap();
            let e = Call::parse(request).unwrap_err();
            let text = serde_json::to_string(&Reply::err_with(1, e)).unwrap();
            assert!(!text.contains(secret), "{text}");
        }
    }
}

//! Activities: the apps that run inside Discord (Wordle, Chess in the Park,
//! Watch Together…). An app starts one in a channel (its "Play now!" button
//! answered with `LAUNCH_ACTIVITY`, or its Entry Point command); Discord then
//! counts this session among the activity's participants and says so with
//! `EMBEDDED_ACTIVITY_UPDATE_V2`. The activity itself is the app's web page,
//! served by Discord at `https://<app id>.discordsays.com`, which Discord's
//! client shows in an iframe and answers over `postMessage` with the Embedded
//! App SDK's RPC protocol. This module is RustCord's side of that protocol:
//! what Discord's client answers, and what needs the network or you first.

use discord::model::{Id, User};
use serde_json::{json, Value};
use std::collections::HashSet;

/// The SDK's opcodes: messages are `[opcode, payload]`.
const HANDSHAKE: u64 = 0;
const FRAME: u64 = 1;
const CLOSE: u64 = 2;

/// RPC error codes (Discord's RPC documentation).
const INVALID_PAYLOAD: u64 = 4000;
const INVALID_COMMAND: u64 = 4002;
const INVALID_CHANNEL: u64 = 4005;
const INVALID_TOKEN: u64 = 4009;
pub const OAUTH2_ERROR: u64 = 5000;
/// The close code for a handshake from the wrong app or frame.
const INVALID_CLIENTID: u64 = 4000;

/// What a DM lets you do, for `GET_CHANNEL_PERMISSIONS` there (no roles):
/// add reactions, view, send, embed links, attach files, read history,
/// external emoji, connect, speak, video, use commands, start activities.
pub const DM_PERMISSIONS: u64 = (1 << 6) | (1 << 10) | (1 << 11) | (1 << 14) | (1 << 15) | (1 << 16) | (1 << 18) | (1 << 20) | (1 << 21) | (1 << 9) | (1 << 31) | (1 << 39);

/// One running activity: where it runs and who is in it.
#[derive(Clone, Debug, PartialEq)]
pub struct Instance {
    pub app: Id,
    /// `i-<instance>-<kind>-[<guild>-]<channel>`, the SDK's `instanceId`.
    pub composite: String,
    pub instance_id: String,
    pub launch_id: String,
    /// `<kind>-[<guild>-]<channel>`.
    pub location_id: String,
    pub channel: Id,
    pub guild: Option<Id>,
    /// Everyone in it: (user, their gateway session).
    pub participants: Vec<(Id, String)>,
}

/// A snowflake sent as a string or a number.
fn snowflake(v: &Value) -> Option<String> {
    Id::from_value(v).map(|id| id.to_string())
}

impl Instance {
    /// An embedded activity instance object (`EMBEDDED_ACTIVITY_UPDATE_V2`).
    pub fn from_value(d: &Value) -> Option<Self> {
        let loc = &d["location"];
        let instance_id = snowflake(&d["instance_id"])?;
        let location_id = loc["id"].as_str()?.to_string();
        Some(Self {
            app: Id::from_value(&d["application_id"])?,
            composite: d["composite_instance_id"].as_str().map_or_else(|| format!("i-{instance_id}-{location_id}"), String::from),
            launch_id: snowflake(&d["launch_id"]).unwrap_or_else(|| instance_id.clone()),
            instance_id,
            location_id,
            channel: Id::from_value(&loc["channel_id"])?,
            guild: Id::from_value(&loc["guild_id"]),
            participants: d["participants"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| Some((Id::from_value(&p["user_id"])?, p["session_id"].as_str()?.to_string())))
                .collect(),
        })
    }

    pub fn has_session(&self, session: &str) -> bool {
        self.participants.iter().any(|(_, s)| s == session)
    }

    /// The people in it, each once (someone may be in it from two devices).
    pub fn users(&self) -> Vec<Id> {
        let mut seen = HashSet::new();
        self.participants.iter().map(|(u, _)| *u).filter(|u| seen.insert(*u)).collect()
    }

    /// Where the app's page is served; messages from anywhere else are ignored.
    pub fn origin(&self) -> String {
        format!("https://{}.discordsays.com", self.app)
    }

    /// The page's address with the query the SDK reads at start.
    pub fn url(&self, frame_id: &str) -> String {
        let mut u = url::Url::parse(&format!("{}/", self.origin())).expect("an app ID makes a valid host");
        {
            let mut q = u.query_pairs_mut();
            q.append_pair("instance_id", &self.composite);
            q.append_pair("location_id", &self.location_id);
            q.append_pair("launch_id", &self.launch_id);
            q.append_pair("channel_id", &self.channel.to_string());
            if let Some(g) = self.guild {
                q.append_pair("guild_id", &g.to_string());
            }
            q.append_pair("frame_id", frame_id);
            q.append_pair("platform", "desktop");
        }
        u.into()
    }
}

/// A random UUID (v4), as the iframe's `frame_id`.
pub fn new_frame_id() -> String {
    let b: [u8; 16] = rand::random();
    let h: String = b
        .iter()
        .enumerate()
        .map(|(i, x)| match i {
            6 => format!("{:02x}", (x & 0x0f) | 0x40),
            8 => format!("{:02x}", (x & 0x3f) | 0x80),
            _ => format!("{x:02x}"),
        })
        .collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// A user as RPC sends them.
pub fn rpc_user(u: &User) -> Value {
    json!({
        "id": u.id.to_string(),
        "username": u.username,
        "discriminator": u.discriminator.as_deref().unwrap_or("0"),
        "global_name": u.global_name,
        "avatar": u.avatar,
        "avatar_decoration_data": u.avatar_decoration_data.as_ref().map(|d| json!({ "asset": d.asset, "sku_id": d.sku_id.map(|s| s.to_string()) })),
        "bot": u.bot,
        "flags": u.public_flags,
        "public_flags": u.public_flags,
        "premium_type": u.premium_type.unwrap_or(0),
    })
}

/// What the answers need from the rest of RustCord.
pub struct Env {
    /// You, as an RPC user.
    pub user: Value,
    pub locale: String,
    /// The activity's channel, as an RPC channel.
    pub channel: Value,
    pub permissions: u64,
    /// Everyone in the activity, as RPC participants.
    pub participants: Value,
    /// Your RPC guild member there (null in a DM).
    pub member: Value,
}

/// What a message from the activity calls for.
#[derive(Debug, PartialEq)]
pub enum Out {
    /// Send this `[opcode, payload]` to the activity.
    Send(Value),
    /// `AUTHORIZE`: an OAuth2 code for these arguments (after asking you,
    /// if the app isn't allowed yet).
    Authorize { nonce: String, args: Value },
    /// `AUTHENTICATE`: who this access token belongs to.
    Authenticate { nonce: String, token: String },
    /// `OPEN_EXTERNAL_LINK`: open it in the browser, then answer.
    OpenLink { nonce: String, url: String },
    /// `SET_ACTIVITY`: your Rich Presence while in it (`None` clears it).
    Presence(Option<Value>),
    /// The activity closed itself.
    Close(String),
}

/// An answer to command `cmd`.
pub fn reply(cmd: &str, nonce: &str, data: Value) -> Value {
    json!([FRAME, { "cmd": cmd, "data": data, "evt": null, "nonce": nonce }])
}

/// A command that failed.
pub fn error(cmd: &str, nonce: &str, code: u64, message: &str) -> Value {
    json!([FRAME, { "cmd": cmd, "data": { "code": code, "message": message }, "evt": "ERROR", "nonce": nonce }])
}

fn dispatch(evt: &str, data: Value) -> Value {
    json!([FRAME, { "cmd": "DISPATCH", "data": data, "evt": evt, "nonce": null }])
}

/// The RPC connection with one activity's page.
pub struct Rpc {
    app: Id,
    frame_id: String,
    /// The handshake was made (commands are taken from then on).
    connected: bool,
    subscribed: HashSet<String>,
}

impl Rpc {
    pub fn new(app: Id, frame_id: String) -> Self {
        Self { app, frame_id, connected: false, subscribed: HashSet::new() }
    }

    /// A message from the page. `env` is only asked for by the commands
    /// that need it.
    pub fn handle(&mut self, msg: &Value, env: impl FnOnce() -> Env) -> Vec<Out> {
        let p = &msg[1];
        match msg[0].as_u64() {
            Some(HANDSHAKE) => {
                if p["frame_id"].as_str() != Some(self.frame_id.as_str()) || p["client_id"].as_str() != Some(self.app.to_string().as_str()) {
                    log::warn!("activity {}: handshake from another app or frame", self.app);
                    return vec![Out::Send(json!([CLOSE, { "code": INVALID_CLIENTID, "message": "Invalid client ID" }]))];
                }
                log::info!("activity {}: connected (SDK {})", self.app, p["sdk_version"].as_str().unwrap_or("?"));
                self.connected = true;
                let config = json!({ "cdn_host": "cdn.discordapp.com", "api_endpoint": "//discord.com/api", "environment": "production" });
                vec![Out::Send(dispatch("READY", json!({ "v": 1, "config": config })))]
            }
            Some(CLOSE) => vec![Out::Close(p["message"].as_str().unwrap_or_default().to_string())],
            Some(FRAME) if self.connected => self.command(p, env),
            _ => Vec::new(),
        }
    }

    fn command(&mut self, p: &Value, env: impl FnOnce() -> Env) -> Vec<Out> {
        let cmd = p["cmd"].as_str().unwrap_or_default();
        let nonce = p["nonce"].as_str().unwrap_or_default().to_string();
        let args = &p["args"];
        let ok = |data: Value| vec![Out::Send(reply(cmd, &nonce, data))];
        let fail = |code: u64, message: &str| vec![Out::Send(error(cmd, &nonce, code, message))];
        match cmd {
            // Every event may be subscribed to; the ones RustCord has no
            // news of (voice, orientation…) just never come.
            "SUBSCRIBE" | "UNSUBSCRIBE" => {
                let evt = p["evt"].as_str().unwrap_or_default().to_string();
                if cmd == "SUBSCRIBE" {
                    self.subscribed.insert(evt.clone());
                } else {
                    self.subscribed.remove(&evt);
                }
                ok(json!({ "evt": evt }))
            }
            "AUTHORIZE" => vec![Out::Authorize { nonce, args: args.clone() }],
            "AUTHENTICATE" => match args["access_token"].as_str() {
                Some(token) => vec![Out::Authenticate { nonce, token: token.to_string() }],
                None => fail(INVALID_TOKEN, "No access token"),
            },
            "GET_ACTIVITY_INSTANCE_CONNECTED_PARTICIPANTS" => ok(json!({ "participants": env().participants })),
            "GET_CHANNEL" => {
                let env = env();
                if args["channel_id"].as_str().is_some_and(|c| env.channel["id"].as_str() == Some(c)) {
                    ok(env.channel)
                } else {
                    fail(INVALID_CHANNEL, "Invalid channel id")
                }
            }
            "GET_CHANNEL_PERMISSIONS" => ok(json!({ "permissions": env().permissions.to_string() })),
            "GET_CURRENT_USER" => ok(env().user),
            "GET_CURRENT_USER_GUILD_MEMBER" => ok(env().member),
            "USER_SETTINGS_GET_LOCALE" => ok(json!({ "locale": env().locale })),
            "GET_PLATFORM_BEHAVIORS" => ok(json!({ "iosKeyboardResizesView": false })),
            "ENCOURAGE_HW_ACCELERATION" => ok(json!({ "enabled": true })),
            "GET_ENTITLEMENTS_EMBEDDED" => ok(json!({ "entitlements": [] })),
            "GET_SKUS_EMBEDDED" => ok(json!({ "skus": [] })),
            "SET_CONFIG" => ok(json!({ "use_interactive_pip": args["use_interactive_pip"].as_bool().unwrap_or(false) })),
            // A phone's orientation, and Discord's own launch analytics.
            "SET_ORIENTATION_LOCK_STATE" | "SEND_ANALYTICS_EVENT" => ok(Value::Null),
            "CAPTURE_LOG" => {
                let text: String = args["message"].as_str().unwrap_or_default().chars().take(300).collect();
                log::debug!("activity {} console.{}: {text}", self.app, args["level"].as_str().unwrap_or("log"));
                ok(Value::Null)
            }
            "SET_ACTIVITY" => {
                let activity = Some(args["activity"].clone()).filter(Value::is_object);
                vec![Out::Presence(activity), Out::Send(reply(cmd, &nonce, Value::Null))]
            }
            "OPEN_EXTERNAL_LINK" => match args["url"].as_str().filter(|u| crate::embed_view::is_web(u)) {
                Some(url) => vec![Out::OpenLink { nonce, url: url.to_string() }],
                None => fail(INVALID_PAYLOAD, "Not a web address"),
            },
            _ => {
                log::info!("activity {}: {cmd} isn't supported", self.app);
                fail(INVALID_COMMAND, &format!("{cmd} isn't supported by RustCord"))
            }
        }
    }

    /// The participants changed: their event, if the page listens for it.
    pub fn participants_update(&self, participants: Value) -> Option<Value> {
        self.subscribed.contains("ACTIVITY_INSTANCE_PARTICIPANTS_UPDATE").then(|| dispatch("ACTIVITY_INSTANCE_PARTICIPANTS_UPDATE", json!({ "participants": participants })))
    }
}

/// The scopes an `AUTHORIZE` asks for (`scope` as the SDK sends it, a list
/// or a space-separated string; `scopes` as Discord's RPC documents it).
pub fn scopes(args: &Value) -> Vec<String> {
    let raw = if args["scope"].is_null() { &args["scopes"] } else { &args["scope"] };
    match raw {
        Value::Array(a) => a.iter().filter_map(Value::as_str).map(String::from).collect(),
        Value::String(s) => s.split_whitespace().map(String::from).collect(),
        _ => Vec::new(),
    }
}

/// The `/oauth2/authorize` address for an `AUTHORIZE` from `app`.
pub fn authorize_path(app: Id, args: &Value) -> String {
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    q.append_pair("client_id", &app.to_string());
    q.append_pair("response_type", "code");
    q.append_pair("scope", &scopes(args).join(" "));
    for key in ["state", "nonce", "code_challenge", "code_challenge_method"] {
        if let Some(v) = args[key].as_str().filter(|v| !v.is_empty()) {
            q.append_pair(key, v);
        }
    }
    // Commands for you to use anywhere: a user install (a server install
    // would need a server picked).
    if scopes(args).iter().any(|s| s == "applications.commands") {
        q.append_pair("integration_type", "1");
    }
    format!("/oauth2/authorize?{}", q.finish())
}

/// The body that grants an authorization.
pub fn authorize_body(args: &Value, channel: Id, channel_type: u8, guild: Option<Id>) -> Value {
    let mut body = json!({
        "authorize": true,
        "permissions": "0",
        "location_context": { "channel_id": channel.to_string(), "channel_type": channel_type },
    });
    if let Some(g) = guild {
        body["location_context"]["guild_id"] = json!(g.to_string());
    }
    if scopes(args).iter().any(|s| s == "applications.commands") {
        body["integration_type"] = json!(1);
    }
    body
}

/// The code in Discord's answer to a granted authorization (the address it
/// would send a browser to), or why there is none.
pub fn code_from(answer: &Value) -> Result<String, String> {
    let location = answer["location"].as_str().or(answer["url"].as_str()).ok_or("Discord sent no authorization")?;
    let u = url::Url::parse(location).map_err(|e| e.to_string())?;
    let mut error = None;
    for (k, v) in u.query_pairs() {
        match &*k {
            "code" => return Ok(v.into_owned()),
            "error_description" => error = Some(v.into_owned()),
            "error" if error.is_none() => error = Some(v.into_owned()),
            _ => {}
        }
    }
    Err(error.unwrap_or_else(|| "Discord sent no code".into()))
}

/// What an `INTERACTION_FAILURE` reason means when it is about starting an
/// activity (Discord's reasons 3–20).
pub fn launch_failure(reason: u64) -> Option<&'static str> {
    Some(match reason {
        3..=5 | 17 | 19 => "Couldn't start the activity.",
        8 | 9 => "This activity can't be started in this channel.",
        6 | 15 | 16 => "This activity isn't available on desktop.",
        7 | 10 => "This activity isn't available to you yet.",
        11 => "This activity is age-restricted.",
        12 => "You don't meet this server's verification level.",
        13 | 18 => "You don't have permission to start this activity here.",
        14 => "This app has no activity.",
        20 => "This activity isn't available in your region.",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wordle() -> Instance {
        Instance::from_value(&json!({
            "application_id": "1211781489931452447",
            "composite_instance_id": "i-1420621242070732950-pc-1386091138305359984",
            "instance_id": "1420621242070732950",
            "launch_id": "1420621242070732951",
            "location": { "channel_id": "1386091138305359984", "id": "pc-1386091138305359984", "kind": "pc" },
            "participants": [
                { "nonce": null, "session_id": "mine", "user_id": "852892297661906993" },
                { "nonce": null, "session_id": "phone", "user_id": "852892297661906993" },
                { "nonce": null, "session_id": "theirs", "user_id": "7" }
            ]
        }))
        .expect("a valid instance")
    }

    fn env() -> Env {
        Env {
            user: json!({ "id": "1" }),
            locale: "fr".into(),
            channel: json!({ "id": "1386091138305359984", "type": 1 }),
            permissions: 3072,
            participants: json!([{ "id": "1" }]),
            member: Value::Null,
        }
    }

    fn connected() -> Rpc {
        let mut rpc = Rpc::new(Id(1211781489931452447), "frame".into());
        rpc.handle(&json!([0, { "v": 1, "encoding": "json", "client_id": "1211781489931452447", "frame_id": "frame" }]), env);
        rpc
    }

    fn sent(out: Vec<Out>) -> Value {
        match out.as_slice() {
            [Out::Send(v)] => v.clone(),
            other => panic!("expected one message, got {other:?}"),
        }
    }

    #[test]
    fn instance_reads_the_gateway_object() {
        let i = wordle();
        assert_eq!(i.app, Id(1211781489931452447));
        assert_eq!(i.channel, Id(1386091138305359984));
        assert_eq!(i.guild, None);
        assert!(i.has_session("mine") && !i.has_session("other"));
        assert_eq!(i.users(), vec![Id(852892297661906993), Id(7)]);
        let fallback = Instance::from_value(&json!({ "application_id": "5", "instance_id": "9", "location": { "id": "gc-2-3", "channel_id": "3", "guild_id": "2" } })).expect("valid");
        assert_eq!((fallback.composite.as_str(), fallback.launch_id.as_str(), fallback.guild), ("i-9-gc-2-3", "9", Some(Id(2))));
    }

    #[test]
    fn url_carries_what_the_sdk_requires() {
        let u = url::Url::parse(&wordle().url("abc")).expect("a URL");
        assert_eq!(u.host_str(), Some("1211781489931452447.discordsays.com"));
        let q: std::collections::HashMap<_, _> = u.query_pairs().into_owned().collect();
        assert_eq!(q["instance_id"], "i-1420621242070732950-pc-1386091138305359984");
        assert_eq!(q["frame_id"], "abc");
        assert_eq!(q["platform"], "desktop");
        assert_eq!(q["channel_id"], "1386091138305359984");
        assert!(!q.contains_key("guild_id"));
    }

    #[test]
    fn frame_ids_are_v4_uuids() {
        let id = new_frame_id();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert!(matches!(&id[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(id, new_frame_id());
    }

    #[test]
    fn handshake_from_the_right_frame_gets_ready() {
        let mut rpc = Rpc::new(Id(5), "frame".into());
        // Commands before the handshake are ignored.
        assert!(rpc.handle(&json!([1, { "cmd": "GET_CHANNEL", "nonce": "n", "args": {} }]), env).is_empty());
        let close = sent(rpc.handle(&json!([0, { "client_id": "6", "frame_id": "frame" }]), env));
        assert_eq!(close[0], 2);
        let ready = sent(rpc.handle(&json!([0, { "client_id": "5", "frame_id": "frame" }]), env));
        assert_eq!((ready[0].as_u64(), ready[1]["cmd"].as_str(), ready[1]["evt"].as_str()), (Some(1), Some("DISPATCH"), Some("READY")));
        assert_eq!(ready[1]["data"]["config"]["api_endpoint"], "//discord.com/api");
    }

    #[test]
    fn commands_are_answered_with_their_nonce() {
        let mut rpc = connected();
        let locale = sent(rpc.handle(&json!([1, { "cmd": "USER_SETTINGS_GET_LOCALE", "nonce": "n1", "args": {} }]), env));
        assert_eq!(locale[1], json!({ "cmd": "USER_SETTINGS_GET_LOCALE", "data": { "locale": "fr" }, "evt": null, "nonce": "n1" }));
        let channel = sent(rpc.handle(&json!([1, { "cmd": "GET_CHANNEL", "nonce": "n2", "args": { "channel_id": "1386091138305359984" } }]), env));
        assert_eq!(channel[1]["data"]["type"], 1);
        let other = sent(rpc.handle(&json!([1, { "cmd": "GET_CHANNEL", "nonce": "n3", "args": { "channel_id": "4" } }]), env));
        assert_eq!((other[1]["evt"].as_str(), other[1]["data"]["code"].as_u64()), (Some("ERROR"), Some(INVALID_CHANNEL)));
        let perms = sent(rpc.handle(&json!([1, { "cmd": "GET_CHANNEL_PERMISSIONS", "nonce": "n4", "args": {} }]), env));
        assert_eq!(perms[1]["data"]["permissions"], "3072");
        let unknown = sent(rpc.handle(&json!([1, { "cmd": "START_PURCHASE", "nonce": "n5", "args": {} }]), env));
        assert_eq!((unknown[1]["data"]["code"].as_u64(), unknown[1]["nonce"].as_str()), (Some(INVALID_COMMAND), Some("n5")));
    }

    #[test]
    fn network_commands_are_handed_on() {
        let mut rpc = connected();
        let auth = rpc.handle(&json!([1, { "cmd": "AUTHORIZE", "nonce": "a", "args": { "client_id": "1", "scope": ["identify"] } }]), env);
        assert!(matches!(auth.as_slice(), [Out::Authorize { nonce, .. }] if nonce == "a"));
        let token = rpc.handle(&json!([1, { "cmd": "AUTHENTICATE", "nonce": "b", "args": { "access_token": "t" } }]), env);
        assert_eq!(token, vec![Out::Authenticate { nonce: "b".into(), token: "t".into() }]);
        let link = rpc.handle(&json!([1, { "cmd": "OPEN_EXTERNAL_LINK", "nonce": "c", "args": { "url": "file:///etc/passwd" } }]), env);
        assert_eq!(sent(link)[1]["data"]["code"], INVALID_PAYLOAD);
        let presence = rpc.handle(&json!([1, { "cmd": "SET_ACTIVITY", "nonce": "d", "args": { "activity": { "details": "Playing" } } }]), env);
        assert!(matches!(presence.as_slice(), [Out::Presence(Some(a)), Out::Send(_)] if a["details"] == "Playing"));
    }

    #[test]
    fn participant_updates_only_go_to_subscribers() {
        let mut rpc = connected();
        assert_eq!(rpc.participants_update(json!([])), None);
        let sub = sent(rpc.handle(&json!([1, { "cmd": "SUBSCRIBE", "evt": "ACTIVITY_INSTANCE_PARTICIPANTS_UPDATE", "nonce": "s", "args": {} }]), env));
        assert_eq!(sub[1]["data"]["evt"], "ACTIVITY_INSTANCE_PARTICIPANTS_UPDATE");
        let update = rpc.participants_update(json!([{ "id": "1" }])).expect("subscribed");
        assert_eq!((update[1]["evt"].as_str(), update[1]["nonce"].is_null()), (Some("ACTIVITY_INSTANCE_PARTICIPANTS_UPDATE"), true));
    }

    #[test]
    fn authorization_request_and_answer() {
        let args = json!({ "client_id": "5", "response_type": "code", "state": "s t", "prompt": "none", "scope": ["identify", "applications.commands"] });
        let path = authorize_path(Id(5), &args);
        assert_eq!(path, "/oauth2/authorize?client_id=5&response_type=code&scope=identify+applications.commands&state=s+t&integration_type=1");
        assert_eq!(authorize_body(&args, Id(3), 1, None)["integration_type"], 1);
        assert_eq!(scopes(&json!({ "scopes": "a b" })), ["a", "b"]);
        assert_eq!(code_from(&json!({ "location": "http://127.0.0.1?code=abc&state=s" })), Ok("abc".into()));
        assert_eq!(code_from(&json!({ "location": "https://discord.com/?error=access_denied" })), Err("access_denied".into()));
        assert!(code_from(&json!({})).is_err());
    }
}

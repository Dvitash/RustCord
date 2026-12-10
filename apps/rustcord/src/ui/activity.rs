//! The activity panel: an app's activity (see `crate::activity`) playing
//! over the window, with the app's name and a button to leave it, and the
//! authorization the app may ask you for first.

use crate::activity::{self, Env, Instance, Out, Rpc};
use crate::activity_view::{ActivityView, Event};
use crate::app::RustCord;
use crate::backend::Command;
use crate::style::{icon, icon_font, medium};
use eframe::egui::{self, pos2, vec2, Align2, Color32, CursorIcon, FontId, Order, Rect, Sense, Stroke};
use serde_json::{json, Value};
use std::collections::HashMap;

/// Where `rpc_activities` keeps the activity's Rich Presence (games' are
/// under their RPC socket numbers).
const PRESENCE_KEY: u64 = u64::MAX;
const BRAND: Color32 = Color32::from_rgb(0x58, 0x65, 0xf2);
const HEADER: f32 = 48.0;

pub struct ActivityPanel {
    pub instance: Instance,
    rpc: Rpc,
    frame_id: String,
    /// Made on the first frame (it needs the window).
    view: Option<ActivityView>,
    /// Why there is no webview.
    failed: Option<String>,
    /// The app's name and icon, once fetched.
    name: Option<String>,
    icon: Option<String>,
    /// `AUTHORIZE` commands being answered: nonce → their arguments.
    authorizing: HashMap<String, Value>,
    /// One waiting for you to allow it: (nonce, scopes).
    consent: Option<(String, Vec<String>)>,
}

/// What a scope lets the app do, the way Discord's authorization screen says it.
fn scope_text(scope: &str) -> String {
    match scope {
        "identify" => crate::i18n::tr("Access your username, avatar, and banner").into(),
        "email" => crate::i18n::tr("Access your email address").into(),
        "guilds" => crate::i18n::tr("Know what servers you're in").into(),
        "guilds.members.read" => crate::i18n::tr("Read your member info (nickname, avatar, roles) in servers you belong to").into(),
        "rpc.activities.write" => crate::i18n::tr("Update your activity").into(),
        "applications.commands" => crate::i18n::tr("Use application commands").into(),
        "relationships.read" => crate::i18n::tr("Know who your friends are").into(),
        "connections" => crate::i18n::tr("Access your third-party connections").into(),
        other => other.to_string(),
    }
}

impl RustCord {
    /// `EMBEDDED_ACTIVITY_UPDATE_V2`: an activity started, changed or ended.
    /// One this session was put in (a "Play now!" you clicked) opens.
    pub fn activity_update(&mut self, d: &Value) {
        let Some(instance) = Instance::from_value(d) else { return };
        let Some(session) = self.store.session_id.clone() else { return };
        let ours = instance.has_session(&session);
        let same = self.activity.as_ref().is_some_and(|p| p.instance.composite == instance.composite);
        if same && !ours {
            log::info!("activity {}: this session is no longer in it", instance.app);
            return self.close_activity(false);
        }
        if same {
            let participants = self.activity_participants(&instance);
            if let Some(p) = &mut self.activity {
                let changed = p.instance.participants != instance.participants;
                p.instance = instance;
                if let (true, Some(msg), Some(v)) = (changed, p.rpc.participants_update(participants), &p.view) {
                    v.send(&msg);
                }
            }
        } else if ours {
            self.open_activity(instance);
        }
    }

    fn open_activity(&mut self, instance: Instance) {
        if self.activity.is_some() {
            self.close_activity(true);
        }
        log::info!("activity {}: opening in channel {}", instance.app, instance.channel);
        let frame_id = activity::new_frame_id();
        self.api(&format!("activity:app:{}", instance.app), reqwest::Method::GET, format!("/oauth2/applications/{}/rpc", instance.app), None);
        self.activity = Some(ActivityPanel {
            rpc: Rpc::new(instance.app, frame_id.clone()),
            instance,
            frame_id,
            view: None,
            failed: None,
            name: None,
            icon: None,
            authorizing: HashMap::new(),
            consent: None,
        });
    }

    /// Close the panel; `leave`: tell Discord you left (otherwise it
    /// already knows: the activity ended, or you left it elsewhere).
    pub fn close_activity(&mut self, leave: bool) {
        let Some(p) = self.activity.take() else { return };
        if let (true, Some(session)) = (leave, self.store.session_id.clone()) {
            let i = &p.instance;
            let path = format!("/applications/{}/activities/{}/instances/{}/leave", i.app, i.location_id, i.instance_id);
            self.api("activity:leave", reqwest::Method::POST, path, Some(json!({ "session_id": session })));
        }
        if self.rpc_activities.remove(&PRESENCE_KEY).is_some() {
            self.sync_rpc_presence();
        }
    }

    /// Everyone in the activity, as RPC participants.
    fn activity_participants(&self, instance: &Instance) -> Value {
        let me = self.store.me.as_ref();
        instance
            .users()
            .into_iter()
            .map(|id| {
                let mut u = match self.store.users.get(&id).or(me.filter(|m| m.id == id)) {
                    Some(user) => activity::rpc_user(user),
                    None => json!({ "id": id.to_string(), "username": "", "discriminator": "0", "global_name": null, "avatar": null, "bot": false, "flags": 0 }),
                };
                if let Some(nick) = self.store.nick_in(instance.guild, Some(instance.channel), id) {
                    u["nickname"] = json!(nick);
                }
                u
            })
            .collect()
    }

    /// What the activity's commands are answered from.
    fn activity_env(&self, instance: &Instance) -> Env {
        let me = self.store.me.as_ref();
        let ch = self.store.channels.get(&instance.channel);
        let channel = json!({
            "id": instance.channel.to_string(),
            "type": ch.map_or(1, |c| c.kind),
            "guild_id": instance.guild.map(|g| g.to_string()),
            "name": ch.and_then(|c| c.name.clone()),
            "topic": ch.and_then(|c| c.topic.clone()),
            "bitrate": ch.and_then(|c| c.bitrate),
            "user_limit": ch.map(|c| c.user_limit),
            "position": ch.map(|c| c.position),
            "voice_states": [],
            "messages": [],
        });
        let permissions = match (instance.guild, ch) {
            (Some(_), Some(c)) => self.store.channel_perms(c).unwrap_or(0),
            _ => activity::DM_PERMISSIONS,
        };
        let member = match (instance.guild, me) {
            (Some(g), Some(u)) => json!({
                "user_id": u.id.to_string(),
                "guild_id": g.to_string(),
                "nick": self.store.nick_in(Some(g), Some(instance.channel), u.id),
                "avatar": null,
                "avatar_decoration_data": null,
                "color_string": null,
            }),
            _ => Value::Null,
        };
        Env {
            user: me.map_or(Value::Null, activity::rpc_user),
            locale: crate::i18n::locale().to_string(),
            channel,
            permissions,
            participants: self.activity_participants(instance),
            member,
        }
    }

    fn activity_send(&self, msg: &Value) {
        if let Some(v) = self.activity.as_ref().and_then(|p| p.view.as_ref()) {
            v.send(msg);
        }
    }

    /// Grant the app the authorization it asked for under `nonce`.
    fn activity_grant(&mut self, nonce: &str) {
        let Some(p) = &self.activity else { return };
        let Some(args) = p.authorizing.get(nonce) else { return };
        let i = &p.instance;
        let kind = self.store.channels.get(&i.channel).map_or(1, |c| c.kind);
        let (path, body) = (activity::authorize_path(i.app, args), activity::authorize_body(args, i.channel, kind, i.guild));
        self.api(&format!("activity:authorize:{nonce}"), reqwest::Method::POST, path, Some(body));
    }

    /// The `AUTHORIZE` under `nonce` won't get a code.
    fn activity_refuse(&mut self, nonce: &str, why: &str) {
        if let Some(p) = &mut self.activity {
            p.authorizing.remove(nonce);
        }
        self.activity_send(&activity::error("AUTHORIZE", nonce, activity::OAUTH2_ERROR, why));
    }

    /// A REST answer for the activity (tags `activity:<kind>:<nonce>`).
    pub fn activity_api(&mut self, tag: &str, result: Result<Value, String>) {
        let rest = tag.strip_prefix("activity:").unwrap_or(tag);
        let (kind, key) = rest.split_once(':').unwrap_or((rest, ""));
        match kind {
            "leave" => {
                if let Err(e) = result {
                    log::warn!("activity: couldn't leave ({e})");
                }
            }
            "app" => {
                let Some(p) = self.activity.as_mut().filter(|p| p.instance.app.to_string() == key) else { return };
                match result {
                    Ok(v) => {
                        p.name = v["name"].as_str().map(String::from);
                        p.icon = v["icon"].as_str().map(|h| format!("https://cdn.discordapp.com/app-icons/{key}/{h}.png?size=64"));
                    }
                    Err(e) => log::warn!("activity {key}: no app info ({e})"),
                }
            }
            "preview" => {
                let Some(p) = self.activity.as_mut() else { return };
                let Some(args) = p.authorizing.get(key) else { return };
                match result {
                    Ok(v) if v["authorized"].as_bool() == Some(true) => self.activity_grant(key),
                    Ok(_) => p.consent = Some((key.to_string(), activity::scopes(args))),
                    Err(e) => {
                        log::warn!("activity: authorization preview failed ({e})");
                        self.activity_refuse(key, &e);
                    }
                }
            }
            "authorize" => match result.and_then(|v| activity::code_from(&v)) {
                Ok(code) => {
                    if let Some(p) = &mut self.activity {
                        p.authorizing.remove(key);
                    }
                    log::info!("activity: authorized");
                    self.activity_send(&activity::reply("AUTHORIZE", key, json!({ "code": code })));
                }
                Err(e) => {
                    log::warn!("activity: authorization failed ({e})");
                    self.activity_refuse(key, &e);
                }
            },
            "auth" => match result {
                Ok(v) => self.activity_send(&activity::reply("AUTHENTICATE", key, v)),
                Err(e) => {
                    log::warn!("activity: the app's token was refused ({e})");
                    self.activity_send(&activity::error("AUTHENTICATE", key, 4009, &e));
                }
            },
            _ => {}
        }
    }

    /// Each frame: the webview, its messages, and the panel around it.
    pub fn manage_activity(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let Some(mut p) = self.activity.take() else { return };
        if p.view.is_none() && p.failed.is_none() {
            let wake = ctx.clone();
            match ActivityView::open(frame, &p.instance, &p.frame_id, Color32::BLACK, move || wake.request_repaint()) {
                Ok(v) => p.view = Some(v),
                Err(e) => {
                    log::warn!("activity: {e}");
                    p.failed = Some(e);
                }
            }
        }
        let mut outs = Vec::new();
        for e in p.view.as_ref().map(ActivityView::poll).unwrap_or_default() {
            match e {
                Event::Message(text) => match serde_json::from_str::<Value>(&text) {
                    Ok(msg) => outs.extend(p.rpc.handle(&msg, || self.activity_env(&p.instance))),
                    Err(e) => log::warn!("activity: unreadable message ({e})"),
                },
                Event::Open(url) => ctx.open_url(egui::OpenUrl::new_tab(url)),
            }
        }
        let mut close = false;
        for out in outs {
            match out {
                Out::Send(msg) => {
                    if let Some(v) = &p.view {
                        v.send(&msg);
                    }
                }
                Out::Authorize { nonce, args } => {
                    self.api(&format!("activity:preview:{nonce}"), reqwest::Method::GET, activity::authorize_path(p.instance.app, &args), None);
                    p.authorizing.insert(nonce, args);
                }
                Out::Authenticate { nonce, token } => {
                    let tag = format!("activity:auth:{nonce}");
                    self.api_pending.insert(tag.clone());
                    self.backend.send(Command::ActivityAuthenticate { tag, token });
                }
                Out::OpenLink { nonce, url } => {
                    ctx.open_url(egui::OpenUrl::new_tab(url));
                    if let Some(v) = &p.view {
                        v.send(&activity::reply("OPEN_EXTERNAL_LINK", &nonce, json!({ "opened": true })));
                    }
                }
                Out::Presence(a) => {
                    match a {
                        Some(a) => self.rpc_activities.insert(PRESENCE_KEY, (p.instance.app.to_string(), a)),
                        None => self.rpc_activities.remove(&PRESENCE_KEY),
                    };
                    self.sync_rpc_presence();
                }
                Out::Close(why) => {
                    log::info!("activity {}: closed itself ({why})", p.instance.app);
                    close = true;
                }
            }
        }
        let (leave, consent) = self.activity_panel_ui(ctx, &mut p);
        self.activity = Some(p);
        if let Some(allow) = consent {
            let nonce = self.activity.as_mut().and_then(|p| p.consent.take()).map(|(n, _)| n).unwrap_or_default();
            if allow {
                self.activity_grant(&nonce);
            } else {
                self.activity_refuse(&nonce, "The user cancelled the authorization");
            }
        }
        if leave || close {
            self.close_activity(true);
        }
    }

    /// The panel: the app's name, leave, and the webview's place (or the
    /// authorization to allow first). Returns (leave clicked, the
    /// authorization's answer).
    fn activity_panel_ui(&mut self, ctx: &egui::Context, p: &mut ActivityPanel) -> (bool, Option<bool>) {
        let t = self.theme.clone();
        let screen = ctx.screen_rect();
        let margin = vec2((screen.width() * 0.06).clamp(12.0, 80.0), (screen.height() * 0.06).clamp(12.0, 56.0));
        let outer = screen.shrink2(margin);
        let body = Rect::from_min_max(pos2(outer.left() + 1.0, outer.top() + HEADER), outer.max - vec2(1.0, 1.0));
        let (mut leave, mut answer) = (false, None);
        egui::Area::new(egui::Id::new("activity_dim")).order(Order::Foreground).fixed_pos(screen.min).show(ctx, |ui| {
            ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter().rect_filled(screen, 0.0, Color32::from_black_alpha(178));
        });
        egui::Area::new(egui::Id::new("activity_panel")).order(Order::Foreground).fixed_pos(outer.min).show(ctx, |ui| {
            ui.ctx().move_to_top(ui.layer_id());
            ui.allocate_exact_size(outer.size(), Sense::hover());
            let painter = ui.painter().clone();
            painter.rect(outer, 12.0, t.bg_secondary, Stroke::new(1.0_f32, t.border_subtle));
            painter.rect_filled(body, egui::Rounding { nw: 0.0, ne: 0.0, sw: 11.0, se: 11.0 }, Color32::BLACK);
            // Header: the app's icon and name, then leave.
            let mut x = outer.left() + 16.0;
            let cy = outer.top() + HEADER / 2.0;
            if let Some(url) = &p.icon {
                egui::Image::new(url.as_str()).rounding(6.0).paint_at(ui, Rect::from_center_size(pos2(x + 12.0, cy), vec2(24.0, 24.0)));
                x += 36.0;
            }
            let name = p.name.as_deref().unwrap_or(crate::i18n::tr("Activity"));
            painter.text(pos2(x, cy), Align2::LEFT_CENTER, name, medium(16.0), t.header_primary);
            let xr = Rect::from_center_size(pos2(outer.right() - 28.0, cy), vec2(32.0, 32.0));
            let xb = ui.interact(xr, egui::Id::new("activity_leave"), Sense::click()).on_hover_text(crate::i18n::tr("Leave Activity"));
            if xb.hovered() {
                painter.rect_filled(xr, 8.0, t.bg_hover);
            }
            painter.text(xr.center(), Align2::CENTER_CENTER, icon::CLOSE, icon_font(16.0), if xb.hovered() { t.header_primary } else { t.interactive_normal });
            leave = xb.on_hover_cursor(CursorIcon::PointingHand).clicked();
            if let Some(e) = &p.failed {
                painter.text(body.center(), Align2::CENTER_CENTER, e, FontId::proportional(15.0), t.text_muted);
            } else if let Some((_, scopes)) = &p.consent {
                answer = consent_ui(ui, &t, body, name, scopes);
            }
        });
        // The webview is a window of its own over RustCord's: out of the way
        // while something must show where it is.
        if let Some(v) = &mut p.view {
            if p.consent.is_some() || self.leaving.is_some() {
                v.hide();
            } else {
                v.place(body.shrink(1.0), ctx.pixels_per_point());
            }
        }
        (leave, answer)
    }
}

/// "<App> wants to access your Discord account": what it may do, Cancel or
/// Authorize. `Some(allowed)` once answered.
fn consent_ui(ui: &mut egui::Ui, t: &crate::style::Theme, body: Rect, app: &str, scopes: &[String]) -> Option<bool> {
    let w = 440.0_f32.min(body.width() - 32.0);
    let painter = ui.painter().clone();
    let title = crate::i18n::trf("{app} wants to access your Discord account", &[("app", &app)]);
    let title = painter.layout(title, medium(16.0), t.header_primary, w - 32.0);
    // Each scope wraps beside its bullet.
    let lines: Vec<_> = scopes.iter().map(|s| painter.layout(scope_text(s), FontId::proportional(14.0), t.text_normal, w - 52.0)).collect();
    let h = 16.0 + title.size().y + 16.0 + lines.iter().map(|g| g.size().y + 10.0).sum::<f32>() + 66.0;
    let card = Rect::from_center_size(body.center(), vec2(w, h));
    painter.rect(card, 8.0, t.bg_floating, Stroke::new(1.0_f32, t.border_subtle));
    let mut y = card.top() + 32.0 + title.size().y;
    painter.galley(pos2(card.left() + 16.0, card.top() + 16.0), title, t.header_primary);
    for g in lines {
        painter.text(pos2(card.left() + 18.0, y), Align2::LEFT_TOP, "•", FontId::proportional(14.0), t.text_normal);
        let gh = g.size().y;
        painter.galley(pos2(card.left() + 36.0, y), g, t.text_normal);
        y += gh + 10.0;
    }
    let bw = (w - 40.0) / 2.0;
    let row = card.bottom() - 52.0;
    let cancel = Rect::from_min_size(pos2(card.left() + 16.0, row), vec2(bw, 36.0));
    let allow = Rect::from_min_size(pos2(cancel.right() + 8.0, row), vec2(bw, 36.0));
    let c = ui.interact(cancel, egui::Id::new("activity_consent_cancel"), Sense::click());
    let a = ui.interact(allow, egui::Id::new("activity_consent_allow"), Sense::click());
    painter.rect_filled(cancel, 8.0, crate::style::rgba(151, 151, 159, if c.hovered() { 51 } else { 31 }));
    painter.text(cancel.center(), Align2::CENTER_CENTER, crate::i18n::tr("Cancel"), medium(14.0), t.header_primary);
    painter.rect_filled(allow, 8.0, if a.hovered() { Color32::from_rgb(0x47, 0x52, 0xc4) } else { BRAND });
    painter.text(allow.center(), Align2::CENTER_CENTER, crate::i18n::tr("Authorize"), medium(14.0), Color32::WHITE);
    if c.on_hover_cursor(CursorIcon::PointingHand).clicked() {
        Some(false)
    } else if a.on_hover_cursor(CursorIcon::PointingHand).clicked() {
        Some(true)
    } else {
        None
    }
}

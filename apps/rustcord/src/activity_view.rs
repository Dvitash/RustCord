//! The webview an activity plays in: a child webview over the activity
//! panel, showing a small host page with the app's page in an iframe (the
//! sandbox Discord's client gives it). The host page passes the SDK's
//! `postMessage` traffic between the iframe and RustCord (see `activity`).
//!
//! The SDK only listens to a parent page on one of Discord's origins (or an
//! opaque one): on Linux the host page is loaded with `https://discord.com`
//! as its address, elsewhere from memory, which gives it an opaque origin.

use crate::activity::Instance;
use eframe::egui;
use std::sync::mpsc::{channel, Receiver};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::raw_window_handle::HasWindowHandle;
use wry::{WebContext, WebView, WebViewBuilder};

/// What the page sent since last frame.
pub enum Event {
    /// A message from the activity (JSON text).
    Message(String),
    /// A link it opened in a new window: it goes to the browser.
    Open(String),
}

pub struct ActivityView {
    view: WebView,
    /// The webview's profile, kept alive as long as the webview.
    _context: Box<WebContext>,
    events: Receiver<Event>,
    /// Where it was put last (physical pixels), and whether it shows.
    placed: Option<[i32; 4]>,
    visible: bool,
}

/// The host page: the app's page filling it, and the message relay.
fn page(instance: &Instance, frame_id: &str, bg: egui::Color32) -> String {
    let origin = serde_json::to_string(&instance.origin()).unwrap_or_default();
    format!(
        concat!(
            r#"<!doctype html><html><head><meta charset="utf-8"><style>html,body{{margin:0;height:100%;overflow:hidden;background:#{:02x}{:02x}{:02x}}}iframe{{border:0;width:100%;height:100%;display:block}}</style></head><body>"#,
            r#"<iframe id="f" src="{}" allow="autoplay; encrypted-media; fullscreen; clipboard-write; gamepad" allowfullscreen sandbox="allow-scripts allow-same-origin allow-forms allow-modals allow-popups allow-popups-to-escape-sandbox allow-pointer-lock"></iframe>"#,
            r#"<script>const f=document.getElementById('f'),o={};"#,
            r#"window.addEventListener('message',e=>{{if(e.source!==f.contentWindow||e.origin!==o)return;let s;try{{s=JSON.stringify(e.data)}}catch(_){{return}}window.ipc.postMessage(s)}});"#,
            r#"window.__rustcord=m=>f.contentWindow.postMessage(m,o);</script></body></html>"#
        ),
        bg.r(),
        bg.g(),
        bg.b(),
        crate::embed_view::esc(&instance.url(frame_id)),
        origin,
    )
}

fn bounds(b: [i32; 4]) -> wry::Rect {
    wry::Rect { position: PhysicalPosition::new(b[0], b[1]).into(), size: PhysicalSize::new(b[2].max(1) as u32, b[3].max(1) as u32).into() }
}

impl ActivityView {
    /// A hidden webview playing `instance`; `wake` redraws RustCord when the
    /// page sends something.
    pub fn open(parent: &impl HasWindowHandle, instance: &Instance, frame_id: &str, bg: egui::Color32, wake: impl Fn() + 'static) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        crate::linux::web_pages_available()?;
        let (send, events) = channel();
        let send_popup = send.clone();
        // Its own profile: an app keeps its sign-ins and saved games apart
        // from the players' and the login page's.
        let dir = crate::paths::cache_dir().map(|d| d.join("activities"));
        let mut context = Box::new(WebContext::new(dir));
        let html = page(instance, frame_id, bg);
        let builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_autoplay(true)
            .with_devtools(false)
            .with_visible(false)
            .with_background_color((bg.r(), bg.g(), bg.b(), 255))
            .with_new_window_req_handler(move |url, _| {
                if crate::embed_view::is_web(&url) {
                    let _ = send_popup.send(Event::Open(url));
                }
                wry::NewWindowResponse::Deny
            })
            .with_download_started_handler(|_, _| false)
            .with_ipc_handler(move |request| {
                let _ = send.send(Event::Message(request.into_body()));
                wake();
            })
            .with_bounds(bounds([0, 0, 1, 1]));
        // The iframe's sandbox has no `allow-top-navigation`: the host page
        // stays the top-level document.
        #[cfg(not(target_os = "linux"))]
        let builder = builder.with_html(html.clone());
        let view = builder.build_as_child(parent).map_err(|e| crate::i18n::trf("Couldn't open the activity: {e}", &[("e", &e)]))?;
        #[cfg(target_os = "linux")]
        {
            use webkit2gtk::WebViewExt;
            use wry::WebViewExtUnix;
            view.webview().load_html(&html, Some(&format!("https://discord.com/activities/{}", instance.app)));
        }
        #[cfg(not(target_os = "linux"))]
        drop(html);
        Ok(Self { view, _context: context, events, placed: None, visible: false })
    }

    /// What the page sent since last frame.
    pub fn poll(&self) -> Vec<Event> {
        self.events.try_iter().collect()
    }

    /// Send the activity one RPC message.
    pub fn send(&self, msg: &serde_json::Value) {
        if let Err(e) = self.view.evaluate_script(&format!("window.__rustcord({msg})")) {
            log::warn!("activity: couldn't pass a message on ({e})");
        }
    }

    /// Show it over `rect` (points), and give it the keyboard the first time.
    pub fn place(&mut self, rect: egui::Rect, ppp: f32) {
        let b = [(rect.left() * ppp).round() as i32, (rect.top() * ppp).round() as i32, (rect.width() * ppp).round() as i32, (rect.height() * ppp).round() as i32];
        let moved = self.placed != Some(b);
        if moved {
            let _ = self.view.set_bounds(bounds(b));
            self.placed = Some(b);
        }
        if !self.visible {
            self.visible = true;
            let _ = self.view.set_visible(true);
            // A hidden GTK window drops the size it is given: size it again
            // now it shows.
            let _ = self.view.set_bounds(bounds(b));
            let _ = self.view.focus();
        }
    }

    pub fn hide(&mut self) {
        if self.visible {
            self.visible = false;
            let _ = self.view.set_visible(false);
            let _ = self.view.focus_parent();
        }
    }
}

impl Drop for ActivityView {
    fn drop(&mut self) {
        // The keyboard goes back to the chat.
        let _ = self.view.focus_parent();
    }
}

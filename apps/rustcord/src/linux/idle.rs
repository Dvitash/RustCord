//! Wayland reports quiet periods and resumes without exposing individual input events.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_registry, wl_seat::WlSeat};
use wayland_client::{delegate_noop, Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::{ext_idle_notification_v1 as notification, ext_idle_notifier_v1::ExtIdleNotifierV1};

// Shorter than Discord's inactive timeout. One subscription covers both AFK
// and Idle, even when the user changes their notification settings.
const QUIET_MS: u32 = 5_000;
// Zero without a monitor, MAX while active, otherwise the last input time.
static LAST_INPUT: AtomicU64 = AtomicU64::new(0);

pub fn last_input(now: u64) -> u64 {
    LAST_INPUT.load(Relaxed).min(now)
}

fn socket_path() -> Option<PathBuf> {
    // prefer_x11 removes WAYLAND_DISPLAY for the window and WebKitGTK only.
    let display = super::DESKTOP_ENV.get()?.iter().find(|(key, _)| *key == "WAYLAND_DISPLAY")
        .and_then(|(_, value)| value.clone()).or_else(|| std::env::var_os("WAYLAND_DISPLAY"))?;
    let path = PathBuf::from(display);
    if path.is_absolute() {
        return Some(path);
    }
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    runtime.is_absolute().then(|| runtime.join(path))
}

pub fn start() {
    let Some(path) = socket_path() else { return };
    let thread = std::thread::Builder::new().name("desktop-idle".into()).spawn(move || {
        if let Err(e) = monitor(&path) {
            LAST_INPUT.store(0, Relaxed);
            log::info!("presence: using RustCord activity only, Wayland idle monitor unavailable: {e}");
        }
    });
    if let Err(e) = thread {
        log::warn!("presence: could not start desktop idle monitor: {e}");
    }
}

struct Monitor;

fn monitor(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let conn = Connection::from_socket(UnixStream::connect(path)?)?;
    let (globals, mut queue) = registry_queue_init::<Monitor>(&conn)?;
    let qh = queue.handle();
    let seat: WlSeat = globals.bind(&qh, 1..=1, ())?;
    let notifier: ExtIdleNotifierV1 = globals.bind(&qh, 1..=2, ())?;
    // Version 2 ignores idle inhibitors, so a playing video isn't input.
    let _notification = if notifier.version() >= 2 {
        notifier.get_input_idle_notification(QUIET_MS, &seat, &qh, ())
    } else {
        notifier.get_idle_notification(QUIET_MS, &seat, &qh, ())
    };
    conn.flush()?;
    LAST_INPUT.store(u64::MAX, Relaxed);
    log::info!("presence: tracking desktop activity with Wayland idle-notify v{}", notifier.version());
    loop {
        queue.blocking_dispatch(&mut Monitor)?;
    }
}

delegate_noop!(Monitor: ignore WlSeat);
delegate_noop!(Monitor: ExtIdleNotifierV1);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Monitor {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<notification::ExtIdleNotificationV1, ()> for Monitor {
    fn event(_: &mut Self, _: &notification::ExtIdleNotificationV1, event: notification::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            notification::Event::Idled => LAST_INPUT.store(crate::app::now_ms().saturating_sub(QUIET_MS.into()), Relaxed),
            notification::Event::Resumed => {
                LAST_INPUT.store(u64::MAX, Relaxed);
                crate::presence::active();
            }
            _ => {}
        }
    }
}

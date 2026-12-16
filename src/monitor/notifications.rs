//! Optional, viewer-only desktop notices. Never send camera names, source
//! details or images to the notification daemon, even for click-to-review.
use super::{history::Boundary, schedule::Controls};
use crate::widgets::*;
use gtk::{gio, prelude::*, Button, CheckButton, ComboBoxText, Label};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::HashMap,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const INTERVALS: [(u64, &str); 4] = [
    (30, "30 sec"),
    (60, "1 min"),
    (300, "5 min"),
    (900, "15 min"),
];
const NOTE: &str = "Uses the cameras and hours in Recorder. Pop-ups hide names and video.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(from = "toml::Value")]
pub(crate) struct Notifications {
    enabled: bool,
    sound: bool,
    repeat_seconds: u64,
}

// A return to the initial value is still an explicit choice while
// startup preferences are loading.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct NotificationEdits {
    pub enabled: bool,
    pub sound: bool,
    pub repeat: bool,
}

impl Default for Notifications {
    fn default() -> Self {
        Self {
            enabled: false,
            sound: false,
            repeat_seconds: 60,
        }
    }
}

impl Notifications {
    pub(crate) fn preserve_changes(&mut self, before: Self, now: Self, edits: NotificationEdits) {
        if edits.enabled || before.enabled != now.enabled {
            self.enabled = now.enabled;
        }
        if edits.sound || before.sound != now.sound {
            self.sound = now.sound;
        }
        if edits.repeat || before.repeat_seconds != now.repeat_seconds {
            self.repeat_seconds = now.repeat_seconds;
        }
    }

    pub(crate) fn unchanged(&self) -> bool {
        *self == Self::default()
    }
}

impl From<toml::Value> for Notifications {
    fn from(value: toml::Value) -> Self {
        // A broken optional preference must never enable notifications or
        // prevent the rest of the wall layout from loading.
        if let (Some(enabled), Some(sound), Some(seconds)) = (
            value.get("enabled").and_then(toml::Value::as_bool),
            value.get("sound").and_then(toml::Value::as_bool),
            value
                .get("repeat_seconds")
                .and_then(toml::Value::as_integer),
        ) {
            if let Some(&(repeat_seconds, _)) =
                INTERVALS.iter().find(|&&(s, _)| s as i64 == seconds)
            {
                return Self {
                    enabled,
                    sound,
                    repeat_seconds,
                };
            }
        }
        Self::default()
    }
}

// Motion uses wall-clock timestamps. The repeat limit uses elapsed time so
// an NTP correction or a clock change cannot flood the desktop.
#[derive(Clone, Copy, Default)]
struct Delivery {
    pending: bool,
    last: Option<Instant>,
    failed: Option<Instant>,
}

impl Delivery {
    fn due(&self, clock: Instant, seconds: u64) -> bool {
        self.last.is_none_or(|last| {
            clock.saturating_duration_since(last) >= Duration::from_secs(seconds)
        })
    }

    fn reserve(&mut self, clock: Instant, seconds: u64) -> bool {
        // Pending work and a short service retry delay must never erase
        // the last delivery when the operator increases the interval.
        if self.pending
            || !self.due(clock, seconds)
            || self
                .failed
                .is_some_and(|last| clock.saturating_duration_since(last) < Duration::from_secs(3))
        {
            return false;
        }
        self.pending = true;
        true
    }

    fn finish(&mut self, clock: Instant, dispatched: bool) {
        self.pending = false;
        self.failed = (!dispatched).then_some(clock);
        if dispatched {
            self.last = Some(clock);
        }
    }
}

enum Outcome {
    Sent,
    Suppressed,
}

struct Motion {
    camera: usize,
    at: u64,
    tick: Option<u64>,
    selected: glib::WeakRef<CheckButton>,
    review: Box<dyn Fn()>,
}

impl Motion {
    fn selected(&self) -> bool {
        self.selected.upgrade().is_some_and(|b| b.is_active())
    }
}

pub(super) struct Desktop {
    enabled: CheckButton,
    sound: CheckButton,
    repeat: ComboBoxText,
    test: Button,
    note: Label,
    edits: Cell<NotificationEdits>,
    quiet: Cell<bool>,
    schedule: OnceCell<Weak<Controls>>,
    since: Cell<Option<Boundary>>,
    testing: Cell<bool>,
    delivery: RefCell<Vec<Delivery>>,
}

impl Desktop {
    pub fn new(view: &gtk::Box, cameras: usize) -> Rc<Self> {
        let line = row(10);
        class(&line, "status-row");
        let enabled = CheckButton::with_label("Desktop notifications");
        let sound = CheckButton::with_label("Sound");
        sound.set_tooltip_text(Some("Ask the desktop to play its message sound"));
        let repeat = ComboBoxText::new();
        for (_, text) in INTERVALS {
            repeat.append_text(text);
        }
        repeat.set_tooltip_text(Some("Minimum time between notifications for each camera"));
        let test = button(
            "bell",
            "Test",
            "Send a sample desktop notification during active hours",
        );
        test.set_can_focus(true);
        class(&test, "outline");
        line.add(&enabled);
        line.add(&sound);
        spacer(&line);
        line.add(&label("Per camera", "dim"));
        line.add(&repeat);
        line.add(&test);
        view.add(&line);
        let note = label(NOTE, "dim");
        note.set_xalign(0.);
        view.add(&note);
        let panel = Rc::new(Self {
            enabled,
            sound,
            repeat,
            test,
            note,
            since: Cell::new(None),
            edits: Cell::default(),
            quiet: Cell::new(true),
            schedule: OnceCell::new(),
            testing: Cell::new(false),
            delivery: RefCell::new(vec![Delivery::default(); cameras]),
        });
        let weak = Rc::downgrade(&panel);
        panel.enabled.connect_toggled(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel
                    .edits
                    .update(|e| NotificationEdits { enabled: true, ..e });
                panel.since.set(Some(Boundary::new(super::now())));
                panel.note.set_text(NOTE);
                panel.update();
            }
        });
        let weak = Rc::downgrade(&panel);
        panel.sound.connect_toggled(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel
                    .edits
                    .update(|e| NotificationEdits { sound: true, ..e });
            }
        });
        let weak = Rc::downgrade(&panel);
        panel.repeat.connect_changed(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel
                    .edits
                    .update(|e| NotificationEdits { repeat: true, ..e });
            }
        });
        let weak = Rc::downgrade(&panel);
        panel.test.connect_clicked(move |_| {
            if let Some(panel) = weak.upgrade() {
                if panel.test.is_sensitive() && !panel.testing.replace(true) {
                    panel.update();
                    panel.send(None);
                }
            }
        });
        panel.restore(Notifications::default());
        panel
    }

    pub(super) fn bind_schedule(&self, schedule: &Rc<Controls>) {
        self.schedule
            .set(Rc::downgrade(schedule))
            .expect("The monitor shares one wall schedule");
    }

    pub fn restore(&self, options: Notifications) {
        let edits = self.edits.get();
        let index = INTERVALS
            .iter()
            .position(|&(s, _)| s == options.repeat_seconds);
        self.repeat.set_active(index.map(|i| i as u32));
        self.sound.set_active(options.sound);
        self.enabled.set_active(options.enabled);
        self.edits.set(edits);
        self.update();
    }

    pub fn take_edits(&self) -> NotificationEdits {
        self.edits.take()
    }

    pub fn options(&self) -> Notifications {
        Notifications {
            enabled: self.enabled.is_active(),
            sound: self.sound.is_active(),
            repeat_seconds: INTERVALS[self.repeat.active().unwrap_or(1) as usize].0,
        }
    }

    pub fn tick(&self, now: u64, quiet: bool) {
        // A recorder can retain a hit long after it leaves the wall.
        // Keep the opt-in boundary even across a backward clock step.
        if let Some(mut since) = self.since.get() {
            since.observe_clock(now);
            self.since.set(Some(since));
        }
        if self.quiet.replace(quiet) != quiet {
            self.update();
        }
    }

    fn update(&self) {
        let on = self.enabled.is_active();
        self.sound.set_sensitive(on);
        self.repeat.set_sensitive(on);
        self.test
            .set_sensitive(on && !self.quiet.get() && !self.testing.get());
        if self.quiet.get() && on {
            self.note
                .set_text("Quiet now. Desktop notifications resume with wall alerts.");
        } else if !self.testing.get() {
            self.note.set_text(NOTE);
        }
    }

    pub fn motion(
        self: &Rc<Self>,
        camera: usize,
        at: u64,
        tick: Option<u64>,
        selected: &CheckButton,
        review: impl Fn() + 'static,
    ) {
        let options = self.options();
        if options.enabled
            && !self.quiet.get()
            && self.since.get().is_none_or(|since| since.allows(at, tick))
            && self.delivery.borrow_mut()[camera].reserve(Instant::now(), options.repeat_seconds)
        {
            self.send(Some(Motion {
                camera,
                at,
                tick,
                selected: selected.downgrade(),
                review: Box::new(review),
            }));
        }
    }

    fn send(self: &Rc<Self>, motion: Option<Motion>) {
        let camera = motion.as_ref().map(|m| m.camera);
        let test = camera.is_none();
        let panel = self.clone();
        if test {
            self.note.set_text("Sending a private test notification…");
        }
        glib::MainContext::ref_thread_default().spawn_local(async move {
            // The outer timeout can cancel the future at either stage. Once
            // Notify was dispatched, a missing reply cannot rule out delivery.
            let dispatched = Cell::new(false);
            let result = glib::future_with_timeout(
                Duration::from_secs(3),
                panel.notify(motion, &dispatched),
            )
            .await;
            let suppressed = matches!(result, Ok(Some(Outcome::Suppressed)));
            if let Some(camera) = camera {
                let delivery = &mut panel.delivery.borrow_mut()[camera];
                if suppressed {
                    delivery.pending = false;
                } else {
                    delivery.finish(Instant::now(), dispatched.get());
                }
            } else {
                panel.testing.set(false);
                panel.update();
            }
            if !suppressed && panel.enabled.is_active() && !panel.quiet.get() {
                let note = match result {
                    Ok(Some(Outcome::Sent)) if test => {
                        "Test sent. Desktop notification and sound settings apply."
                    }
                    Ok(Some(Outcome::Sent)) => NOTE,
                    _ if dispatched.get() => {
                        "Desktop notification unconfirmed. Wall alerts still work."
                    }
                    _ => "Desktop notification unavailable. Wall alerts still work.",
                };
                panel.note.set_text(note);
            }
        });
    }

    fn can_dispatch(&self, motion: Option<&Motion>, now: u64, clock: Instant) -> bool {
        self.enabled.is_active()
            && !self.quiet.get()
            && self
                .schedule
                .get()
                .and_then(Weak::upgrade)
                .is_some_and(|controls| controls.hours().allows(now))
            && motion.is_none_or(|m| {
                m.selected()
                    && self.delivery.borrow()[m.camera].due(clock, self.options().repeat_seconds)
                    && self
                        .since
                        .get()
                        .is_none_or(|since| since.allows(m.at, m.tick))
            })
    }

    async fn notify(&self, motion: Option<Motion>, dispatched: &Cell<bool>) -> Option<Outcome> {
        let proxy = gio::DBusProxy::for_bus_future(
            gio::BusType::Session,
            gio::DBusProxyFlags::DO_NOT_LOAD_PROPERTIES
                | gio::DBusProxyFlags::DO_NOT_CONNECT_SIGNALS,
            None,
            SERVICE,
            PATH,
            SERVICE,
        )
        .await
        .ok()?;
        // Bind the reply and click to this daemon. A replacement server may
        // reuse the same notification ID for an unrelated application.
        let owner = proxy.name_owner()?;
        let bus = proxy.connection();
        if bus.is_closed() || crate::desktop_io::closing() {
            return None;
        }
        // The service lookup may finish between heartbeats or after a
        // settings edit. Check live controls and local time before Notify.
        if !self.can_dispatch(motion.as_ref(), super::now(), Instant::now()) {
            return Some(Outcome::Suppressed);
        }
        dispatched.set(true);
        let reply = bus
            .call_future(
                Some(&owner),
                PATH,
                SERVICE,
                "Notify",
                Some(&message(self.sound.is_active(), motion.is_none())),
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                2_000,
            )
            .await
            .inspect_err(|error| delivery_error(dispatched, error))
            .ok()?;
        let (id,) = reply.get::<(u32,)>()?;
        if let Some(hit) = motion {
            let enabled = self.enabled.downgrade();
            let pending = Cell::new(Some(id));
            let sub = bus.signal_subscribe(
                Some(&owner),
                Some(SERVICE),
                None,
                Some(PATH),
                None,
                gio::DBusSignalFlags::NONE,
                move |_, _, _, _, name, args| {
                    if clicked(&pending, name, args)
                        && enabled.upgrade().is_some_and(|b| b.is_active())
                        && hit.selected()
                    {
                        (hit.review)();
                    }
                },
            );
            // A server may omit NotificationClosed. Bound subscription lifetime
            // independently of its timeout and of future motion.
            glib::timeout_add_local_once(Duration::from_secs(30), move || {
                bus.signal_unsubscribe(sub)
            });
        }
        Some(Outcome::Sent)
    }
}

fn delivery_error(dispatched: &Cell<bool>, error: &glib::Error) {
    // A timeout, disconnect or malformed reply can follow successful
    // delivery. Only clear the reservation on a definite local rejection.
    if error.matches(gio::IOErrorEnum::PermissionDenied)
        || error.matches(gio::IOErrorEnum::InvalidArgument)
        || error.matches(gio::IOErrorEnum::NotSupported)
    {
        dispatched.set(false);
    }
}

// A notification can be dismissed or activated only once. A generic
// desktop click must never switch to another camera or an old hit.
fn clicked(pending: &Cell<Option<u32>>, name: &str, args: &glib::Variant) -> bool {
    let Some(id) = pending.get() else {
        return false;
    };
    match name {
        "NotificationClosed" if args.get::<(u32, u32)>().is_some_and(|(n, _)| n == id) => {
            pending.set(None);
            false
        }
        "ActionInvoked"
            if args
                .get::<(u32, String)>()
                .is_some_and(|(n, action)| n == id && action == "default") =>
        {
            pending.set(None);
            true
        }
        _ => false,
    }
}

fn message(sound: bool, test: bool) -> glib::Variant {
    let mut hints = HashMap::from([("transient", true.to_variant())]);
    if sound {
        hints.insert("sound-name", "message-new-instant".to_variant());
    } else {
        hints.insert("suppress-sound", true.to_variant());
    }
    let (title, body, actions) = if test {
        (
            "Test notification",
            "Kestrel desktop alerts are on.",
            Vec::new(),
        )
    } else {
        (
            "Motion detected",
            "Open Kestrel to review this moment.",
            vec!["default", "Review"],
        )
    };
    (
        "Kestrel",
        0u32,
        "camera-video",
        title,
        body,
        actions,
        hints,
        8_000i32,
    )
        .to_variant()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an isolated GTK display"]
    fn queued_notice_rechecks_live_hours_and_repeat_without_a_heartbeat() {
        gtk::init().unwrap();
        let content = col(0);
        let panel = Desktop::new(&content, 1);
        let schedule = Rc::new(Controls::new(&content));
        panel.bind_schedule(&schedule);
        schedule.restore(crate::monitor::AlertHours::from(toml::Value::String(
            "22:00-07:00".into(),
        )));
        let end = glib::DateTime::from_local(2025, 1, 15, 7, 0, 0.)
            .unwrap()
            .to_unix() as u64;
        panel.enabled.set_active(true);
        panel.since.set(None);
        panel.tick(end - 1, false);
        let selected = CheckButton::new();
        selected.set_active(true);
        let motion = Motion {
            camera: 0,
            at: end - 1,
            tick: None,
            selected: selected.downgrade(),
            review: Box::new(|| {}),
        };
        let start = Instant::now();
        let queued = start + Duration::from_secs(60);
        panel.delivery.borrow_mut()[0].finish(start, true);
        assert!(panel.delivery.borrow_mut()[0].reserve(queued, 60));
        // Simulate a delay in D-Bus setup. Stop at the authorization
        // decision, without requesting a notification service.
        let allowed = |now| panel.can_dispatch(Some(&motion), now, queued);
        assert!(allowed(end - 1));
        let after_boundary = allowed(end);
        panel.repeat.set_active(Some(3));
        let after_repeat_change = allowed(end - 1);
        assert_eq!((after_boundary, after_repeat_change), (false, false));
        assert!(!panel.can_dispatch(None, end, queued));
        panel.repeat.set_active(Some(1));
        assert!(allowed(end - 1));
        schedule.restore(crate::monitor::AlertHours::from(toml::Value::String(
            "22:00-06:00".into(),
        )));
        assert!(!allowed(end - 1));
        schedule.restore(crate::monitor::AlertHours::default());
        assert!(allowed(end - 1));
        drop(schedule);
        assert!(!allowed(end - 1));
    }

    #[test]
    fn desktop_opt_in_rejects_an_old_hit_after_clock_rollback() {
        let old = glib::monotonic_time() as u64;
        let mut since = Boundary::new(120);
        since.observe_clock(180);
        since.observe_clock(118);
        assert!(!since.allows(119, Some(old)));
        assert!(!since.allows(119, None));
        assert!(since.allows(119, Some(glib::monotonic_time() as u64 + 1)));
        assert!(since.allows(121, None));
    }

    #[test]
    fn repeat_limit_is_per_camera_and_does_not_extend_on_a_suppressed_hit() {
        let start = Instant::now();
        let mut first = Delivery::default();
        let mut second = Delivery::default();
        assert!(first.reserve(start, 60));
        assert!(second.reserve(start, 60));
        first.finish(start, true);
        second.finish(start, true);
        assert!(!first.reserve(start + Duration::from_secs(59), 60));
        assert!(first.reserve(start + Duration::from_secs(60), 60));
        assert!(!first.reserve(start + Duration::from_secs(61), 60));
        assert!(second.reserve(start + Duration::from_secs(61), 60));
    }

    #[test]
    fn pending_or_failed_attempts_keep_the_last_delivery_for_longer_intervals() {
        let mut camera = Delivery::default();
        let start = Instant::now();
        assert!(camera.reserve(start, 30));
        camera.finish(start, true);
        let queued = start + Duration::from_secs(30);
        assert!(camera.reserve(queued, 30));
        assert!(camera.due(queued, 30));
        assert!(!camera.due(queued, 900));
        camera.finish(queued, false);
        assert!(!camera.reserve(queued + Duration::from_secs(3), 900));
        assert!(camera.reserve(start + Duration::from_secs(900), 900));
    }

    #[test]
    fn failed_notification_retries_on_new_motion_after_a_short_backoff() {
        let mut camera = Delivery::default();
        let start = Instant::now();
        assert!(camera.reserve(start, 900));
        assert!(!camera.reserve(start, 900));
        camera.finish(start, false);
        assert!(!camera.reserve(start + Duration::from_secs(2), 900));
        let retry = start + Duration::from_secs(3);
        assert!(camera.reserve(retry, 900));
        assert!(!camera.reserve(retry, 900));
        let accepted = retry + Duration::from_secs(1);
        camera.finish(accepted, true);
        assert!(!camera.reserve(retry + Duration::from_secs(900), 900));
        assert!(camera.reserve(accepted + Duration::from_secs(900), 900));
    }

    #[test]
    fn a_missing_reply_observes_the_full_repeat_interval() {
        for (error, retry) in [
            (None, 900), // The outer deadline cancelled an in-flight call.
            (Some(gio::IOErrorEnum::TimedOut), 900),
            (Some(gio::IOErrorEnum::Closed), 900),
            (Some(gio::IOErrorEnum::PermissionDenied), 3),
        ] {
            let mut camera = Delivery::default();
            let start = Instant::now();
            assert!(camera.reserve(start, 900));
            let dispatched = Cell::new(true);
            if let Some(error) = error {
                delivery_error(&dispatched, &glib::Error::new(error, "Synthetic failure"));
            }
            camera.finish(start, dispatched.get());
            assert!(!camera.reserve(start + Duration::from_secs(retry - 1), 900));
            assert!(camera.reserve(start + Duration::from_secs(retry), 900));
        }
    }

    #[test]
    fn only_the_open_notification_can_activate_review_once() {
        let pending = Cell::new(Some(6));
        let click =
            |id: u32, name: &str| clicked(&pending, "ActionInvoked", &(id, name).to_variant());
        assert!(!click(5, "default"));
        assert!(!click(6, "other"));
        assert!(!clicked(
            &pending,
            "NotificationClosed",
            &(7u32, 0u32).to_variant()
        ));
        assert!(click(6, "default"));
        assert!(!click(6, "default"));
        pending.set(Some(8));
        assert!(!clicked(
            &pending,
            "NotificationClosed",
            &(8u32, 2u32).to_variant()
        ));
        assert!(!click(8, "default"));
    }

    #[test]
    fn private_notices_only_offer_review_for_motion_and_request_sound_on_opt_in() {
        for test in [false, true] {
            for sound in [false, true] {
                let payload = message(sound, test);
                assert_eq!(payload.type_().as_str(), "(susssasa{sv}i)");
                let actions = payload.child_get::<Vec<String>>(5);
                let hints = payload.child_get::<HashMap<String, glib::Variant>>(6);
                if test {
                    assert!(actions.is_empty());
                } else {
                    assert_eq!(actions, ["default", "Review"]);
                }
                assert_eq!(hints["transient"].get::<bool>(), Some(true));
                assert_eq!(hints.len(), 2);
                if sound {
                    assert_eq!(hints["sound-name"].str(), Some("message-new-instant"));
                } else {
                    assert_eq!(hints["suppress-sound"].get::<bool>(), Some(true));
                }
            }
        }
    }
}

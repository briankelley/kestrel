//! Optional, viewer-only desktop notices. Never send camera names, source
//! details or images to the notification daemon, even for click-to-review.
use crate::widgets::*;
use gtk::{gio, prelude::*, Button, CheckButton, ComboBoxText, Label};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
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
fn admit(last: &mut Option<Instant>, clock: Instant, seconds: u64) -> bool {
    if last.is_some_and(|t| clock.saturating_duration_since(t) < Duration::from_secs(seconds)) {
        return false;
    }
    *last = Some(clock);
    true
}

struct Motion {
    at: u64,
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
    quiet: Cell<bool>,
    since: Cell<Option<u64>>,
    testing: Cell<bool>,
    last: RefCell<Vec<Option<Instant>>>,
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
            quiet: Cell::new(true),
            testing: Cell::new(false),
            last: RefCell::new(vec![None; cameras]),
        });
        let weak = Rc::downgrade(&panel);
        panel.enabled.connect_toggled(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.since.set(Some(super::now()));
                panel.note.set_text(NOTE);
                panel.update();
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

    pub fn restore(&self, options: Notifications) {
        let index = INTERVALS
            .iter()
            .position(|&(s, _)| s == options.repeat_seconds);
        self.repeat.set_active(index.map(|i| i as u32));
        self.sound.set_active(options.sound);
        self.enabled.set_active(options.enabled);
        self.update();
    }

    pub fn options(&self) -> Notifications {
        Notifications {
            enabled: self.enabled.is_active(),
            sound: self.sound.is_active(),
            repeat_seconds: INTERVALS[self.repeat.active().unwrap_or(1) as usize].0,
        }
    }

    pub fn tick(&self, now: u64, quiet: bool) {
        // Do not replay activity from before desktop opt-in. Forget the
        // cutoff after the recorder highlight period, even on a clock step.
        if let Some(since) = self.since.get() {
            let cutoff = since.min(now);
            self.since
                .set((now - cutoff < super::history::HIGHLIGHT).then_some(cutoff));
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
        selected: &CheckButton,
        review: impl Fn() + 'static,
    ) {
        let options = self.options();
        if options.enabled
            && !self.quiet.get()
            && self.since.get().is_none_or(|since| at > since)
            && admit(
                &mut self.last.borrow_mut()[camera],
                Instant::now(),
                options.repeat_seconds,
            )
        {
            self.send(Some(Motion {
                at,
                selected: selected.downgrade(),
                review: Box::new(review),
            }));
        }
    }

    fn send(self: &Rc<Self>, motion: Option<Motion>) {
        let test = motion.is_none();
        let panel = self.clone();
        if test {
            self.note.set_text("Sending a private test notification…");
        }
        glib::MainContext::ref_thread_default().spawn_local(async move {
            let result =
                glib::future_with_timeout(Duration::from_secs(3), panel.notify(motion)).await;
            if test {
                panel.testing.set(false);
                panel.update();
            }
            if panel.enabled.is_active() && !panel.quiet.get() {
                let note = match result {
                    Ok(Some(())) if test => {
                        "Test sent. Desktop notification and sound settings apply."
                    }
                    Ok(Some(())) => NOTE,
                    _ => "Desktop notification unavailable. Wall alerts still work.",
                };
                panel.note.set_text(note);
            }
        });
    }

    async fn notify(&self, motion: Option<Motion>) -> Option<()> {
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
        if !self.enabled.is_active()
            || self.quiet.get()
            || crate::desktop_io::closing()
            || motion.as_ref().is_some_and(|m| {
                !m.selected() || self.since.get().is_some_and(|since| m.at <= since)
            })
        {
            return None;
        }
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
        Some(())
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
    fn repeat_limit_is_per_camera_and_does_not_extend_on_a_suppressed_hit() {
        let start = Instant::now();
        let mut first = None;
        let mut second = None;
        assert!(admit(&mut first, start, 60));
        assert!(admit(&mut second, start, 60));
        assert!(!admit(&mut first, start + Duration::from_secs(59), 60));
        assert!(admit(&mut first, start + Duration::from_secs(60), 60));
        assert!(!admit(&mut first, start + Duration::from_secs(61), 60));
        assert!(admit(&mut second, start + Duration::from_secs(61), 60));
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

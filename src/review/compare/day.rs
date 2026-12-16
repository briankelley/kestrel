//! A compact day across all cameras. Choosing an hour opens the first
//! verified moment in the same comparison player used by Jump to time.
use super::*;
use glib::DateTime;
use gtk::{PolicyType, ScrolledWindow, Window};

const TIP: &str =
    "Choose a colored hour to open the first recording. This view includes all cameras.";
const LEVELS: [&str; 5] = ["empty-hour", "brief", "minutes", "quarter", "half"];

fn level(seconds: f64) -> &'static str {
    LEVELS[if seconds <= 0. {
        0
    } else if seconds < 60. {
        1
    } else if seconds < 900. {
        2
    } else if seconds < 1800. {
        3
    } else {
        4
    }]
}

fn duration(seconds: f64) -> String {
    if seconds <= 0. {
        "—".into()
    } else if seconds < 1. {
        "<1 s".into()
    } else {
        let time = seconds.floor() as u64;
        match time {
            0..60 => format!("{time} s"),
            60..3600 => format!("{}m {:02}s", time / 60, time % 60),
            _ => format!("{}h {:02}m", time / 3600, time / 60 % 60),
        }
    }
}

// Calendar arithmetic uses a floating civil date. Local UTC offsets are
// only applied by the reader when laying out this day's actual hours.
fn date_only(local: &DateTime) -> Option<DateTime> {
    DateTime::from_utc(local.year(), local.month(), local.day_of_month(), 0, 0, 0.).ok()
}

pub(super) struct Day {
    window: Window,
    review: Weak<Review>,
    date: RefCell<DateTime>,
    title: Label,
    hours: BoxUi,
    body: BoxUi,
    detail: Label,
    alternate: Button,
    offered: Cell<Option<(usize, f64, f64)>>,
    reader: Reader,
    resume: Cell<bool>,
    checking: Cell<bool>,
}

impl Day {
    fn new(review: &Review, parent: &Window, date: &DateTime) -> Rc<Self> {
        let window = Window::new(gtk::WindowType::Toplevel);
        window.set_title("Kestrel · Day view");
        window.set_transient_for(Some(parent));
        window.set_destroy_with_parent(true);
        window.set_modal(true);
        window.set_decorated(false);
        window.set_resizable(false);
        window.set_type_hint(gdk::WindowTypeHint::Dialog);
        window.set_position(gtk::WindowPosition::CenterOnParent);
        class(&window, "sharing");
        let root = col(12);
        root.set_border_width(18);
        let header = row(8);
        header.add(&icon("chart", 20));
        header.add(&label("Day view", "heading"));
        spacer(&header);
        let earlier = button("left", "", "Previous date  (Page Up)");
        let later = button("right", "", "Next date  (Page Down)");
        let title = label("", "zone-camera");
        title.set_width_chars(21);
        header.add(&earlier);
        header.add(&title);
        header.add(&later);
        let today = Button::with_label("Today");
        class(&today, "outline");
        header.add(&today);
        spacer(&header);
        let refresh = Button::with_label("Refresh");
        class(&refresh, "outline");
        header.add(&refresh);
        review.compare.add_fullscreen(&window, &header);
        let close = Button::with_label("Close");
        class(&close, "primary");
        close.set_tooltip_text(Some("Return to playback  (Esc)"));
        header.add(&close);
        root.add(&header);
        let hours = row(4);
        // Reserve room for a normal day before the first asynchronous read.
        hours.set_size_request(136 + 4 + 24 * 28 + 76, 18);
        root.add(&hours);
        let body = col(4);
        let scroll = ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
        scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
        // Keep the vertical scrollbar outside the last column of totals.
        scroll.set_overlay_scrolling(false);
        class(&scroll, "day-scroll");
        scroll.set_min_content_height((review.cfg.camera.len().min(10) as i32 * 28) - 4);
        scroll.add(&body);
        root.add(&scroll);
        let legend = row(7);
        legend.add(&label("Indexed video per hour", "dim"));
        for (style, name) in
            LEVELS
                .iter()
                .zip(["None", "<1 min", "1–15 min", "15–30 min", "30+ min"])
        {
            let swatch = row(0);
            class(&swatch, "swatch");
            class(&swatch, style);
            swatch.set_valign(gtk::Align::Center);
            legend.add(&swatch);
            legend.add(&label(name, "dim"));
        }
        spacer(&legend);
        legend.add(&label("Gaps may mean no motion", "dim"));
        root.add(&legend);
        let detail = label("", "zone-copy");
        detail.set_xalign(0.);
        detail.set_ellipsize(gtk::pango::EllipsizeMode::End);
        detail.set_max_width_chars(1);
        detail.set_single_line_mode(true);
        let footer = row(8);
        footer.pack_start(&detail, true, true, 0);
        let alternate = Button::new();
        class(&alternate, "primary");
        alternate.set_no_show_all(true);
        footer.add(&alternate);
        root.add(&footer);
        window.add(&root);
        root.show_all();
        let s = Rc::new(Self {
            window,
            review: review.weak.clone(),
            date: RefCell::new(date.clone()),
            title,
            hours,
            body,
            detail,
            alternate,
            offered: Cell::default(),
            reader: Reader::default(),
            resume: Cell::new(false),
            checking: Cell::new(false),
        });
        s.alternate.connect_clicked(glib::clone!(
            #[weak]
            s,
            move |_| {
                if let Some((camera, at, until)) = s.offered.take() {
                    s.choose(camera, at, until);
                }
            }
        ));
        earlier.connect_clicked(glib::clone!(
            #[weak]
            s,
            move |_| s.step(-1)
        ));
        later.connect_clicked(glib::clone!(
            #[weak]
            s,
            move |_| s.step(1)
        ));
        refresh.connect_clicked(glib::clone!(
            #[weak]
            s,
            move |_| s.step(0)
        ));
        today.connect_clicked(glib::clone!(
            #[weak]
            s,
            move |_| {
                if let Some(date) = DateTime::now_local().ok().as_ref().and_then(date_only) {
                    s.load(date);
                }
            }
        ));
        close.connect_clicked(glib::clone!(
            #[weak]
            s,
            move |_| s.cancel()
        ));
        s.window.connect_delete_event(glib::clone!(
            #[weak]
            s,
            #[upgrade_or]
            glib::Propagation::Stop,
            move |_, _| {
                s.cancel();
                glib::Propagation::Stop
            }
        ));
        s.window.connect_key_press_event(glib::clone!(
            #[weak]
            s,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |w, e| {
                use gdk::keys::constants as key;
                match e.keyval() {
                    key::Escape => s.cancel(),
                    key::Page_Up => s.step(-1),
                    key::Page_Down => s.step(1),
                    key::F5 => s.step(0),
                    key::q | key::Q if e.state().contains(gdk::ModifierType::CONTROL_MASK) => {
                        s.hide();
                        if let Some(parent) = w.transient_for() {
                            parent.close();
                        }
                    }
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            }
        ));
        s
    }

    pub fn hide(&self) {
        self.reader.cancel();
        self.window.hide();
    }

    fn cancel(&self) {
        self.hide();
        if self.resume.replace(false) {
            if let Some(review) = self.review.upgrade() {
                review.resume_after_search();
            }
        }
    }

    fn step(self: &Rc<Self>, delta: i32) {
        let date = self.date.borrow().add_days(delta);
        if let Ok(day) = date {
            self.load(day);
        }
    }

    fn load(self: &Rc<Self>, date: DateTime) {
        let Some(review) = self.review.upgrade() else {
            return;
        };
        let archive = review.archive.borrow();
        let Some(index) = archive.as_ref() else {
            return;
        };
        let Ok(day) = date.format("%Y-%m-%d") else {
            return;
        };
        self.title.set_text(
            &date
                .format("%a, %b %-d, %Y")
                .unwrap_or_else(|_| day.clone()),
        );
        self.date.replace(date);
        self.offered.take();
        self.alternate.hide();
        self.checking.set(false);
        for group in [&self.hours, &self.body] {
            for widget in group.children() {
                group.remove(&widget);
            }
        }
        self.detail.set_text("Reading the recording index…");
        let cameras: Vec<_> = review.cfg.camera.iter().map(|c| c.id.clone()).collect();
        let weak = Rc::downgrade(self);
        self.reader.request_private(
            index,
            &review.cfg,
            std::time::Duration::from_secs(10),
            move |db, active| db.recording_day(&cameras, &day, active),
            move |data| {
                if let Some(s) = weak.upgrade() {
                    s.fill(data);
                }
            },
        );
    }

    fn fill(self: &Rc<Self>, data: Option<RecordingDay>) {
        let Some(review) = self.review.upgrade() else {
            return;
        };
        let Some(data) = data else {
            self.detail
                .set_text("Could not read this day's index. Refresh to try again.");
            return;
        };
        let fixed = |text: &str, width, align| {
            let l = label(text, "dim");
            l.set_xalign(align);
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            // Leftover space on a short day must never expand just one
            // name and shift that camera's cells under the wrong hour.
            l.set_max_width_chars(1);
            l.set_single_line_mode(true);
            l.set_width_request(width);
            l
        };
        self.hours.add(&fixed("Camera", 136, 0.));
        for hour in &data.hours {
            let tick = label(&local(hour.start, "%H"), "dim");
            tick.set_width_request(24);
            tick.set_tooltip_text(Some(&local(hour.start, "%H:%M   UTC%:z")));
            self.hours.add(&tick);
        }
        self.hours.add(&fixed("Total", 76, 1.));
        let mut count = 0;
        for (camera, (cam, cells)) in review.cfg.camera.iter().zip(data.cameras).enumerate() {
            let line = row(4);
            let name = fixed(&cam.name, 136, 0.);
            name.set_tooltip_text(Some(&cam.name));
            class(&name, "day-name");
            line.add(&name);
            let mut total = 0.;
            for (hour, cell) in data.hours.iter().zip(cells) {
                total += cell.seconds;
                let b = Button::new();
                class(&b, "hour");
                class(&b, level(cell.seconds));
                if let Some(at) = cell.first {
                    class(&b, "recorded");
                    let message = format!(
                        "{}    ·    {} indexed    ·    Open at {}    ·    {}",
                        local(hour.start, "%H:%M   UTC%:z"),
                        duration(cell.seconds),
                        local(at.floor() as i64, "%H:%M:%S"),
                        cam.name
                    );
                    if let Some(a) = b.accessible() {
                        a.set_name(&message);
                    }
                    let hover = message.clone();
                    b.connect_enter_notify_event(glib::clone!(
                        #[weak(rename_to = s)]
                        self,
                        #[upgrade_or]
                        glib::Propagation::Proceed,
                        move |_, _| {
                            if !s.checking.get() {
                                s.detail.set_text(&hover);
                            }
                            glib::Propagation::Proceed
                        }
                    ));
                    b.connect_leave_notify_event(glib::clone!(
                        #[weak(rename_to = s)]
                        self,
                        #[upgrade_or]
                        glib::Propagation::Proceed,
                        move |b, _| {
                            if !s.checking.get() && !b.has_focus() {
                                s.detail.set_text(TIP);
                            }
                            glib::Propagation::Proceed
                        }
                    ));
                    b.connect_focus_in_event(glib::clone!(
                        #[weak(rename_to = s)]
                        self,
                        #[upgrade_or]
                        glib::Propagation::Proceed,
                        move |_, _| {
                            if !s.checking.get() {
                                s.detail.set_text(&message);
                            }
                            glib::Propagation::Proceed
                        }
                    ));
                    let until = hour.end as f64;
                    b.connect_clicked(glib::clone!(
                        #[weak(rename_to = s)]
                        self,
                        move |_| s.choose(camera, at, until)
                    ));
                } else {
                    b.set_sensitive(false);
                }
                line.add(&b);
            }
            count += usize::from(total > 0.);
            line.add(&fixed(&duration(total), 76, 1.));
            self.body.add(&line);
        }
        self.detail.set_text(if data.hours.is_empty() {
            "This local date was skipped when the clock changed."
        } else if count == 0 {
            "No recordings indexed on this day. Try another date."
        } else {
            TIP
        });
        self.hours.show_all();
        self.body.show_all();
    }

    fn choose(self: &Rc<Self>, camera: usize, at: f64, until: f64) {
        let Some(review) = self.review.upgrade() else {
            return;
        };
        let archive = review.archive.borrow();
        let Some(index) = archive.as_ref() else {
            return;
        };
        let cam = lookup_camera(&review.cfg.camera[camera]);
        let name = review.cfg.camera[camera].name.clone();
        self.offered.take();
        self.alternate.hide();
        self.checking.set(true);
        self.detail.set_text("Checking the recording…");
        let weak = Rc::downgrade(self);
        self.reader.request_private(
            index, &review.cfg, std::time::Duration::from_secs(10),
            move |db, active| {
                let clip = db.first_in_hour(&cam, at, until, active)?.context("Recording expired")?;
                jump::checked_moment(db, &cam, camera, at.max(clip.start), &clip, active)
            },
            move |result| {
                let Some(s) = weak.upgrade() else { return };
                s.checking.set(false);
                if let Some((point, file)) = result {
                    if point.at > at {
                        // Make the changed target explicit. Reverify it on
                        // activation instead of holding a stale file open.
                        s.offered.set(Some((camera, point.at, until)));
                        s.checking.set(true);
                        s.detail.set_text(&format!(
                            "{name}    ·    First recording unavailable. Open the next one in this hour."
                        ));
                        let time = timeline::format_timestamp(
                            point.at, "%H:%M:%S", &glib::TimeZone::local(),
                        );
                        s.alternate.set_label(&format!("Open {time}"));
                        s.alternate.show();
                        s.alternate.grab_focus();
                        return;
                    }
                    s.hide();
                    if let Some(review) = s.review.upgrade() {
                        review.open_moment(point, file);
                    }
                } else {
                    s.detail.set_text(
                        "The recording at this time is unavailable. Refresh to check for changes.",
                    );
                }
            },
        );
    }
}

impl Review {
    pub fn show_day(&self) {
        if !self.can_jump() {
            return;
        }
        let Some(parent) = self
            .view
            .toplevel()
            .and_then(|w| w.downcast::<Window>().ok())
        else {
            return;
        };
        let player = self.player.borrow();
        let point = Point::capture(self);
        let resume = point.is_some() && !player.paused && !player.finished;
        drop(player);
        let Some(date) = point
            .map(|p| p.at.floor() as i64)
            .or_else(|| self.selected_time())
            .and_then(|t| DateTime::from_unix_local(t).ok())
            .as_ref()
            .and_then(date_only)
            .or_else(|| {
                self.filters()
                    .query()
                    .day
                    .and_then(|day| DateTime::from_iso8601(&format!("{day}T00:00:00Z"), None).ok())
            })
            .or_else(|| DateTime::now_local().ok().as_ref().and_then(date_only))
        else {
            return;
        };
        let s = self
            .compare
            .day
            .get_or_init(|| Day::new(self, &parent, &date));
        if resume {
            self.toggle();
        }
        s.resume.set(resume);
        s.load(date);
        s.window.present();
    }
}

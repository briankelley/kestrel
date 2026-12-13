use crate::{
    model::*,
    monitor::{AlertHours, Monitor},
    video::*,
    widgets::*,
    zone_editor::Editor,
    Screen, ScreenMode,
};
use gtk::{gdk, prelude::*, Align, Box as BoxUi, Button, Label};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

mod arrange;

#[derive(serde::Deserialize, serde::Serialize, PartialEq)]
struct ViewSettings {
    balanced: bool,
    labels: bool,
    #[serde(default)]
    alerts: Vec<String>,
    #[serde(default, skip_serializing_if = "AlertHours::always")]
    alert_hours: AlertHours,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    order: Vec<String>,
}

struct Tile {
    shell: gtk::EventBox,
    selection: BoxUi,
    holder: BoxUi,
    badge: BoxUi,
    name: Label,
    waiting: Label,
    sample: Option<std::fs::File>,
    feed: Option<Feed>,
    retry: Instant,
    failures: u32,
    blocked: bool,
}
pub struct Wall {
    pub view: BoxUi,
    pub status: Label,
    pub light: Label,
    pub mode: Label,
    pub layout_button: Button,
    pub arrange: arrange::Arrange,
    pub nav: BoxUi,
    pub focus: Cell<Option<usize>>,
    pub editor: Rc<Editor>,
    zone_paths: Vec<PathBuf>,
    activity: Option<kestrel_wall::activity::Address>,
    previous: Cell<Option<usize>>,
    screen: Rc<Screen>,
    cfg: Rc<Config>,
    grid: gtk::Grid,
    tiles: RefCell<Vec<Tile>>,
    balanced: Cell<bool>,
    sample: bool,
    labels: Cell<bool>,
}
impl Wall {
    pub fn new(
        cfg: Rc<Config>,
        mut samples: Vec<Option<std::fs::File>>,
        screen: Rc<Screen>,
        config_path: PathBuf,
    ) -> Rc<Self> {
        let view = col(0);
        let arrange = arrange::Arrange::new(cfg.camera.len());
        view.add(&arrange.bar);
        let content = row(0);
        view.pack_start(&content, true, true, 0);
        let editor = Editor::new(!samples.is_empty(), cfg.motion_only);
        let preview = gtk::Overlay::new();
        let grid = gtk::Grid::new();
        grid.set_column_homogeneous(true);
        grid.set_row_homogeneous(true);
        grid.set_column_spacing(3);
        grid.set_row_spacing(3);
        preview.add(&grid);
        preview.add_overlay(&editor.surface);
        content.pack_start(&preview, true, true, 0);
        content.pack_start(&editor.panel, false, false, 0);
        let status = label(
            if samples.is_empty() {
                "Connecting"
            } else {
                "Loading"
            },
            "footstrong",
        );
        let light = label("●", "sampledot");
        let mode = label("", "foot");
        let nav = row(4);
        let prev = button("left", "", "Previous camera  (←)");
        let back = button("back", "All cameras", "Back to all cameras  (Esc)");
        let next = button("right", "", "Next camera  (→)");
        let zones = button("zones", "Motion zones", "Edit detection areas  (Z)");
        for b in [&prev, &back, &next, &zones] {
            nav.add(b);
        }
        let layout_button = button(
            "rows",
            "Layout",
            "Switch between feature and three-row layouts  (G)",
        );
        let mut tiles = Vec::new();
        for (i, ((x, y, w, h), cam)) in layout(cfg.camera.len(), false)
            .into_iter()
            .zip(&cfg.camera)
            .enumerate()
        {
            let shell = gtk::EventBox::new();
            shell.set_above_child(true);
            shell.set_visible_window(false);
            shell.add_events(
                gdk::EventMask::BUTTON_PRESS_MASK
                    | gdk::EventMask::SCROLL_MASK
                    | gdk::EventMask::SMOOTH_SCROLL_MASK,
            );
            let overlay = gtk::Overlay::new();
            class(&overlay, "tile");
            let base = col(0);
            class(&base, "tile");
            overlay.add(&base);
            let holder = col(0);
            holder.set_hexpand(true);
            holder.set_vexpand(true);
            overlay.add_overlay(&holder);
            let waiting = label(
                &format!(
                    "{}   /   {}",
                    cam.name,
                    if samples.is_empty() {
                        "Connecting…"
                    } else {
                        "Loading…"
                    }
                ),
                "dim",
            );
            waiting.set_valign(Align::Center);
            waiting.set_halign(Align::Center);
            overlay.add_overlay(&waiting);
            let badge = row(6);
            class(&badge, "pill");
            badge.add(&label(
                "●",
                if samples.is_empty() {
                    "dot"
                } else {
                    "sampledot"
                },
            ));
            badge.set_no_show_all(true);
            badge.children()[0].show();
            let name = label(&cam.name, "name");
            badge.add(&name);
            name.show();
            badge.set_halign(Align::Start);
            badge.set_valign(Align::End);
            badge.set_margin_start(10);
            badge.set_margin_bottom(10);
            overlay.add_overlay(&badge);
            let selection = col(0);
            class(&selection, "swap-target");
            selection.set_no_show_all(true);
            overlay.add_overlay(&selection);
            overlay.set_overlay_pass_through(&selection, true);
            shell.add(&overlay);
            grid.attach(&shell, x, y, w, h);
            tiles.push(Tile {
                shell,
                selection,
                holder,
                badge,
                name,
                waiting,
                sample: samples.get_mut(i).and_then(Option::take),
                feed: None,
                retry: Instant::now(),
                failures: 0,
                blocked: false,
            });
        }
        let app = Rc::new(Self {
            view,
            grid,
            editor,
            zone_paths: cfg
                .camera
                .iter()
                .map(|cam| kestrel_wall::zones::camera_path(&config_path, cam))
                .collect(),
            activity: kestrel_wall::activity::Address::new(&config_path, &cfg).ok(),
            previous: Cell::new(None),
            tiles: RefCell::new(tiles),
            focus: Cell::new(None),
            screen,
            balanced: Cell::new(false),
            cfg,
            status,
            light,
            mode,
            nav,
            layout_button,
            arrange,
            sample: !samples.is_empty(),
            labels: Cell::new(true),
        });
        app.arrange.connect(&app);
        for (i, t) in app.tiles.borrow().iter().enumerate() {
            let a = Rc::downgrade(&app);
            t.shell.connect_button_press_event(move |_, e| {
                // GDK also emits a double/triple event after the ordinary press.
                if e.event_type() != gdk::EventType::ButtonPress {
                    return glib::Propagation::Stop;
                }
                if let Some(app) = a.upgrade() {
                    if app.arranging() {
                        if e.button() == 1 {
                            app.pick_tile(i);
                        }
                        return glib::Propagation::Stop;
                    }
                    match e.button() {
                        1 if app.screen.mode.get() == ScreenMode::Window => {
                            app.select(Some(i));
                            app.screen.set(ScreenMode::Camera);
                        }
                        1 if app.focus.get().is_none() => app.select(Some(i)),
                        1 => app.select(None),
                        3 => app.edit(i),
                        _ => {}
                    }
                }
                glib::Propagation::Stop
            });
            let a = Rc::downgrade(&app);
            t.shell.connect_scroll_event(move |_, e| {
                let steps = match e.direction() {
                    gdk::ScrollDirection::Up => 1.0,
                    gdk::ScrollDirection::Down => -1.0,
                    gdk::ScrollDirection::Smooth => -e.delta().1,
                    _ => 0.0,
                };
                if let Some(app) = a.upgrade() {
                    app.zoom(i, steps, e.position());
                }
                glib::Propagation::Stop
            });
        }
        let a = Rc::downgrade(&app);
        zones.connect_clicked(move |_| {
            if let Some(app) = a.upgrade() {
                if let Some(i) = app.focus.get() {
                    app.edit(i);
                }
            }
        });
        for (button, save) in [(&app.editor.save, true), (&app.editor.cancel, false)] {
            let a = Rc::downgrade(&app);
            button.connect_clicked(move |_| {
                if let Some(app) = a.upgrade() {
                    app.finish_edit(save);
                }
            });
        }
        for (b, delta) in [(prev, -1), (back, 0), (next, 1)] {
            let a = Rc::downgrade(&app);
            b.connect_clicked(move |_| {
                if let Some(app) = a.upgrade() {
                    if delta == 0 {
                        app.select(None);
                    } else {
                        app.step(delta);
                    }
                }
            });
        }
        let a = Rc::downgrade(&app);
        app.layout_button.connect_clicked(move |_| {
            if let Some(app) = a.upgrade() {
                app.toggle_layout();
            }
        });
        app
    }

    pub fn editing(&self) -> bool {
        self.editor.panel.is_visible()
    }

    pub fn edit(&self, i: usize) {
        if self.editing() || self.arranging() || i >= self.cfg.camera.len() {
            return;
        }
        self.previous.set(self.focus.get());
        self.select(Some(i));
        self.nav.hide();
        let cam = &self.cfg.camera[i];
        let tile = &mut self.tiles.borrow_mut()[i];
        tile.badge.hide();
        if let Some(feed) = &mut tile.feed {
            feed.editing(true);
        }
        let probe = if self.cfg.motion_only && !self.sample {
            self.activity.as_ref().and_then(|a| a.probe(i).ok())
        } else {
            None
        };
        self.editor
            .open(&cam.name, self.zone_paths[i].clone(), probe);
    }

    pub fn finish_edit(&self, save: bool) {
        if !self.editing() || (save && (!self.editor.save.is_sensitive() || !self.editor.commit()))
        {
            return;
        }
        if let Some(i) = self.focus.get() {
            if let Some(feed) = &mut self.tiles.borrow_mut()[i].feed {
                feed.editing(false);
            }
        }
        self.editor.close();
        self.select(self.previous.take());
    }

    fn zoom(&self, i: usize, steps: f64, pointer: (f64, f64)) {
        let mut tiles = self.tiles.borrow_mut();
        let tile = &mut tiles[i];
        let Some(scale) = tile.feed.as_mut().and_then(|f| f.zoom(steps, pointer)) else {
            return;
        };
        let name = &self.cfg.camera[i].name;
        if scale > 1.0 {
            tile.name.set_text(&format!("{name}  ·  {scale:.1}×"));
        } else {
            tile.name.set_text(name);
        }
    }
    pub fn select(&self, focus: Option<usize>) {
        if self.editing() || self.arranging() || focus.is_some_and(|i| i >= self.cfg.camera.len()) {
            return;
        }
        self.focus.set(focus);
        if focus.is_none() && self.screen.mode.get() == ScreenMode::Camera {
            self.screen.set(ScreenMode::Window);
        }
        self.nav.set_visible(focus.is_some());
        self.arrange
            .button
            .set_visible(focus.is_none() && self.cfg.camera.len() > 1);
        self.layout_button
            .set_visible(focus.is_none() && self.cfg.camera.len() == 10);
        for (i, t) in self.tiles.borrow().iter().enumerate() {
            t.shell.set_visible(focus.is_none() || focus == Some(i));
        }
    }
    pub fn toggle_labels(&self) {
        self.labels.set(!self.labels.get());
        for t in self.tiles.borrow().iter() {
            t.badge
                .set_visible(self.labels.get() && !t.waiting.is_visible());
        }
    }
    pub fn highlight(&self, index: usize, active: bool) {
        if let Some(t) = self.tiles.borrow().get(index) {
            let style = t.badge.style_context();
            if active {
                style.add_class("motion")
            } else {
                style.remove_class("motion")
            }
        }
    }
    pub fn restore_view(&self, path: &Path, monitor: Option<&Monitor>) {
        let Ok(data) = std::fs::read_to_string(path) else {
            return;
        };
        if let Ok(view) = toml::from_str::<ViewSettings>(&data) {
            self.restore_order(&view.order);
            if let Some(m) = monitor {
                m.restore(&view.alerts, view.alert_hours);
            }
            if self.balanced.get() != view.balanced {
                self.toggle_layout();
            }
            if self.labels.get() != view.labels {
                self.toggle_labels();
            }
        }
    }
    pub fn save_view(&self, path: &Path, monitor: Option<&Monitor>) {
        use std::io::Write;
        let previous = std::fs::read_to_string(path)
            .ok()
            .and_then(|data| toml::from_str::<ViewSettings>(&data).ok());
        let alerts = monitor.map(Monitor::enabled).unwrap_or_else(|| {
            previous
                .as_ref()
                .map(|p| p.alerts.clone())
                .unwrap_or_default()
        });
        let view = ViewSettings {
            balanced: self.balanced.get(),
            labels: self.labels.get(),
            alerts,
            alert_hours: monitor
                .and_then(Monitor::alert_hours)
                .or_else(|| previous.as_ref().map(|p| p.alert_hours))
                .unwrap_or_default(),
            order: self.saved_order(),
        };
        if previous.as_ref() == Some(&view) {
            return;
        }
        let save = || -> anyhow::Result<()> {
            let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
            tmp.write_all(toml::to_string(&view)?.as_bytes())?;
            tmp.as_file().sync_all()?;
            tmp.persist(path)?;
            Ok(())
        };
        if save().is_err() {
            eprintln!("Could not save display preferences");
        }
    }
    pub fn toggle_layout(&self) {
        if self.arranging() || self.cfg.camera.len() != 10 {
            return;
        }
        self.balanced.set(!self.balanced.get());
        self.select(None);
        self.layout_button.set_image(Some(&icon(
            if self.balanced.get() { "tiles" } else { "rows" },
            17,
        )));
        self.redraw_order();
    }
    pub fn observations(&self) -> Vec<Result<Observation, &'static str>> {
        self.tiles
            .borrow()
            .iter()
            .map(|tile| {
                if tile.blocked {
                    Err(if self.sample {
                        "No sample"
                    } else {
                        "Login failed"
                    })
                } else if let Some(feed) = &tile.feed {
                    feed.observation().ok_or("Starting…")
                } else if self.sample {
                    Err("Loading…")
                } else if tile.failures > 0 {
                    Err("Retrying…")
                } else {
                    Err("Connecting…")
                }
            })
            .collect()
    }
    pub fn tick(&self) {
        let mut online = 0;
        let mut hw = 0;
        // Yield to GTK between GL context creations so the window stays interactive.
        let mut started = false;
        let labels = self.labels.get() || self.arranging();
        let editing = self.editing().then(|| self.focus.get()).flatten();
        let mut aspect = None;
        let mut tiles = self.tiles.borrow_mut();
        for (i, t) in tiles.iter_mut().enumerate() {
            if t.blocked {
                continue;
            }
            if t.feed.is_none() && !started && Instant::now() >= t.retry {
                started = true;
                let cam = &self.cfg.camera[i];
                let start = if self.sample {
                    let Some(sample) = &t.sample else {
                        t.blocked = true;
                        t.waiting
                            .set_text(&format!("{}   /   Sample unavailable", cam.name));
                        continue;
                    };
                    sample
                        .try_clone()
                        .map_err(anyhow::Error::from)
                        .and_then(|file| Feed::playback(&self.cfg, cam, file, Default::default()))
                } else {
                    Feed::new(&self.cfg, cam, None, true)
                };
                match start {
                    Ok(mut feed) => {
                        if editing == Some(i) {
                            feed.editing(true);
                        }
                        t.name.set_text(&cam.name);
                        t.holder.pack_start(&feed.widget, true, true, 0);
                        feed.widget.show();
                        feed.start();
                        t.feed = Some(feed);
                    }
                    Err(_) => {
                        t.waiting
                            .set_text(&format!("{}   /   Missing video plugin", cam.name));
                        t.retry = Instant::now() + Duration::from_secs(60);
                    }
                }
            }
            let Some(feed) = t.feed.as_mut() else {
                continue;
            };
            let mut health = feed.check();
            if health == Health::Ended && self.sample && feed.seek(0.) {
                health = Health::Running;
            }
            match health {
                Health::Waiting => {
                    t.badge.hide();
                    t.waiting.show();
                }
                Health::Running => {
                    t.failures = 0;
                    online += 1;
                    if feed.hw {
                        hw += 1;
                    }
                    t.waiting.hide();
                    if editing == Some(i) {
                        aspect = feed.aspect();
                    }
                    t.badge.set_visible(labels && editing != Some(i));
                }
                Health::Unauthorized => {
                    t.blocked = true;
                    t.holder.remove(&feed.widget);
                    t.feed = None;
                    t.badge.hide();
                    t.waiting.set_text(&format!(
                        "{}   /   Authentication required",
                        self.cfg.camera[i].name
                    ));
                    t.waiting.show();
                }
                Health::Ended | Health::Failed => {
                    t.holder.remove(&feed.widget);
                    t.feed = None;
                    t.failures += 1;
                    t.retry = Instant::now()
                        + Duration::from_secs(if self.sample {
                            10
                        } else {
                            (1 << t.failures.min(4)).min(15)
                        });
                    let detail = if self.sample {
                        "Sample unavailable"
                    } else {
                        "Reconnecting…"
                    };
                    t.waiting
                        .set_text(&format!("{}   /   {detail}", self.cfg.camera[i].name));
                    t.waiting.show();
                    t.badge.hide();
                }
            }
        }
        if editing.is_some() {
            self.editor.set_aspect(aspect);
        }
        let status = format!(
            "{online} / {} {}",
            tiles.len(),
            if self.sample { "samples" } else { "live" }
        );
        if self.status.text() != status {
            self.status.set_text(&status);
            let css = self.light.style_context();
            css.remove_class("dot");
            css.remove_class("sampledot");
            css.add_class(if !self.sample && online == tiles.len() {
                "dot"
            } else {
                "sampledot"
            });
        }
        let mode = if tiles.iter().any(|t| t.blocked) {
            if self.sample {
                "Some cameras have no sample"
            } else {
                "Check camera login"
            }
        } else if online == 0 {
            if self.sample {
                "Loading recordings"
            } else {
                "Connecting to cameras"
            }
        } else if online == hw {
            "NVDEC   /   Main streams"
        } else {
            "Software decode   /   Main streams"
        };
        if self.mode.text() != mode {
            self.mode.set_text(mode);
        }
    }
    pub fn stop(&self) {
        for t in self.tiles.borrow_mut().iter_mut() {
            if let Some(f) = t.feed.take() {
                t.holder.remove(&f.widget);
            }
        }
    }
}

#[cfg(test)]
mod preferences {
    use super::ViewSettings;

    #[test]
    fn invalid_alert_hours_leave_the_existing_wall_settings_intact() {
        let base = "balanced=true\nlabels=false\nalerts=['gate']\norder=['b','a']\n";
        for extra in [
            "",
            "alert_hours = '00:00-00:00'",
            "alert_hours = '25:00-07:00'",
            "alert_hours = false",
            "alert_hours = [1, 2]",
        ] {
            let view: ViewSettings = toml::from_str(&format!("{base}{extra}")).unwrap();
            assert!(view.alert_hours.always());
            assert!(view.balanced && !view.labels);
            assert_eq!(view.alerts, ["gate"]);
            assert_eq!(view.order, ["b", "a"]);
            assert!(!toml::to_string(&view).unwrap().contains("alert_hours"));
        }
        let view: ViewSettings =
            toml::from_str(&format!("{base}alert_hours = '22:30-07:15'")).unwrap();
        let saved = toml::to_string(&view).unwrap();
        assert!(saved.contains("22:30-07:15"));
        assert!(view == toml::from_str::<ViewSettings>(&saved).unwrap());
    }
}

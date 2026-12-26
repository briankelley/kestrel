use crate::{
    model::*,
    video::{PlaybackFile, *},
    widgets::*,
    zone_editor::Editor,
    zoom::{self, Zoom},
    Screen, ScreenMode,
};
use gtk::{prelude::*, Align, Box as BoxUi, Button, Label};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

mod arrange;

mod preferences;
pub use preferences::Preferences;

#[derive(Clone, Copy)]
struct TileClick {
    time: u32,
    root: (f64, f64),
}

impl TileClick {
    fn follows(self, first: Self, time: u32, distance: f64) -> bool {
        self.time.wrapping_sub(first.time) <= time
            && (self.root.0 - first.root.0).abs() <= distance
            && (self.root.1 - first.root.1).abs() <= distance
    }

    fn current() -> Option<Self> {
        let event = gtk::current_event()?;
        Some(Self {
            time: event.time(),
            root: event.root_coords()?,
        })
    }
}

fn start_failure(error: &anyhow::Error) -> (&'static str, Duration) {
    if error.is::<tokio::sync::TryAcquireError>() {
        ("Sample decoders busy. Retrying…", Duration::from_secs(1))
    } else {
        ("Missing video plugin", Duration::from_secs(60))
    }
}

// At 1×, arrows still navigate cameras. At a magnified edge the
// operator is still panning even when the viewport cannot move.
fn handles_zoom_key(change: zoom::Adjustment, current: Zoom) -> bool {
    !matches!(change, zoom::Adjustment::Pan(..)) || current.scale() > 1.
}

struct Tile {
    shell: gtk::EventBox,
    selection: BoxUi,
    holder: BoxUi,
    badge: BoxUi,
    name: Label,
    waiting: Label,
    sample: Option<PlaybackFile>,
    feed: Option<Feed>,
    startup_error: Option<&'static str>,
    zoom: Zoom,
    retry: Instant,
    failures: u32,
    blocked: bool,
}

impl Tile {
    fn show_zoom(&self, name: &str, scale: f64) {
        if scale > 1.0 {
            self.name.set_text(&format!("{name}  ·  {scale:.1}×"));
        } else {
            self.name.set_text(name);
        }
    }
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
    edited: Cell<preferences::WallEdits>,
    balanced: Cell<bool>,
    sample: bool,
    labels: Cell<bool>,
}
impl Wall {
    pub fn new(
        cfg: Rc<Config>,
        mut samples: Vec<Option<PlaybackFile>>,
        screen: Rc<Screen>,
        config_path: PathBuf,
    ) -> Rc<Self> {
        let view = col(0);
        let arrange = arrange::Arrange::new(cfg.camera.len());
        view.add(&arrange.bar);
        let content = row(0);
        view.pack_start(&content, true, true, 0);
        let editor = Editor::new(!samples.is_empty(), !cfg.any_continuous());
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
        {
            let grid = back.clone();
            let zones = zones.clone();
            let short = Cell::new(false);
            screen.top.connect_size_allocate(move |_, area| {
                let narrow = area.width() < crate::NARROW_HEADER;
                if short.replace(narrow) != narrow {
                    grid.set_label(if narrow { "Grid" } else { "All cameras" });
                    zones.set_label(if narrow { "Zones" } else { "Motion zones" });
                }
            });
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
            // Preserve the connection status or zoom level in narrow tiles.
            waiting.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            waiting.set_margin_start(8);
            waiting.set_margin_end(8);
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
            name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            badge.add(&name);
            name.show();
            badge.set_halign(Align::Start);
            badge.set_valign(Align::End);
            badge.set_margin_start(10);
            badge.set_margin_end(10);
            badge.set_margin_bottom(10);
            overlay.add_overlay(&badge);
            let selection = col(0);
            class(&selection, "swap-target");
            selection.set_no_show_all(true);
            overlay.add_overlay(&selection);
            overlay.set_overlay_pass_through(&selection, true);
            let focus = col(0);
            class(&focus, "arrange-focus");
            focus.set_no_show_all(true);
            overlay.add_overlay(&focus);
            overlay.set_overlay_pass_through(&focus, true);
            shell.connect_has_focus_notify(move |tile| focus.set_visible(tile.has_focus()));
            if let Some(accessible) = shell.accessible() {
                accessible.set_name(&cam.name);
            }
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
                startup_error: None,
                zoom: Zoom::default(),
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
                .map(|cam| kestrel_wall::zones::camera_path_resolved(&config_path, cam))
                .collect(),
            activity: kestrel_wall::activity::Address::from_resolved(&config_path, &cfg).ok(),
            previous: Cell::new(None),
            tiles: RefCell::new(tiles),
            focus: Cell::new(None),
            screen,
            edited: Cell::default(),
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
            let state = Rc::downgrade(&app);
            let click = state.clone();
            let opened = Cell::new(None::<TileClick>);
            let adjust = state.clone();
            zoom::connect(
                &t.shell,
                move || {
                    let app = state.upgrade()?;
                    let tiles = app.tiles.borrow();
                    let feed = tiles[i].feed.as_ref()?;
                    (!app.arranging() && !app.editing() && feed.current_zoom().scale() > 1.)
                        .then(|| feed.pan_target())
                },
                move |button| {
                    let Some(app) = click.upgrade() else { return };
                    // GDK sends the second ordinary press before its double
                    // event. Keep the first press immediate, even on the grid.
                    let first = opened.take();
                    if button == 1 && !app.arranging() && !app.editing() {
                        let current = TileClick::current();
                        if app.focus.get() == Some(i) && app.screen.mode.get() != ScreenMode::Window
                        {
                            if let (Some(first), Some(next), Some(settings)) =
                                (first, current, gtk::Settings::default())
                            {
                                if next.follows(
                                    first,
                                    settings.gtk_double_click_time().max(0) as u32,
                                    f64::from(settings.gtk_double_click_distance()),
                                ) {
                                    return;
                                }
                            }
                        } else {
                            opened.set(current);
                        }
                    }
                    match button {
                        1 if app.arranging() => {
                            app.tiles.borrow()[i].shell.grab_focus();
                            app.pick_tile(i);
                        }
                        _ if app.arranging() || app.editing() => (),
                        1 if app.screen.mode.get() == ScreenMode::Window => {
                            app.select(Some(i));
                            app.screen.set(ScreenMode::Camera);
                        }
                        1 if app.focus.get().is_none() => app.select(Some(i)),
                        1 => app.select(None),
                        3 => app.edit(i),
                        _ => {}
                    }
                },
                move |change| adjust.upgrade().is_some_and(|app| app.zoom(i, change)),
            );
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
        // The first drag or Enter can arrive before the next wall tick.
        // Use the running picture now, but keep waiting feeds read-only.
        let aspect = tile.feed.as_mut().and_then(|feed| {
            feed.editing(true);
            feed.editing_aspect()
        });
        let motion = self.cfg.is_motion(&cam.id);
        self.editor.live_mode(motion);
        let probe = if motion && !self.sample {
            self.activity.as_ref().and_then(|a| a.probe(i).ok())
        } else {
            None
        };
        self.editor
            .open(&cam.name, self.zone_paths[i].clone(), probe, aspect);
    }

    pub fn finish_edit(self: &Rc<Self>, save: bool) {
        if !self.editing() {
            return;
        }
        if save {
            let weak = Rc::downgrade(self);
            self.editor.commit(move || {
                if let Some(wall) = weak.upgrade() {
                    wall.finish_edit(false);
                }
            });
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

    pub fn zoom_key(&self, e: &gtk::gdk::EventKey) -> bool {
        use gtk::gdk::ModifierType as Mod;
        let modifiers = e.state() & gtk::accelerator_get_default_mod_mask();
        if !(modifiers - Mod::SHIFT_MASK).is_empty() {
            return false;
        }
        let Some(i) = self.focus.get() else {
            return false;
        };
        let change = self.tiles.borrow()[i].feed.as_ref().and_then(|feed| {
            zoom::focused_key(
                e.keyval(),
                modifiers.contains(Mod::SHIFT_MASK),
                (
                    feed.widget.allocated_width(),
                    feed.widget.allocated_height(),
                ),
                feed.aspect()?,
            )
            .filter(|&change| handles_zoom_key(change, feed.current_zoom()))
        });
        let Some(change) = change else { return false };
        self.zoom(i, change);
        true
    }

    fn zoom(&self, i: usize, change: zoom::Adjustment) -> bool {
        if self.arranging() || self.editing() {
            return false;
        }
        let mut tiles = self.tiles.borrow_mut();
        let tile = &mut tiles[i];
        let Some(scale) = tile.feed.as_mut().and_then(|f| f.zoom(change)) else {
            return false;
        };
        if matches!(change, zoom::Adjustment::Scroll(..)) {
            tile.show_zoom(&self.cfg.camera[i].name, scale);
        }
        true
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
    pub fn labels_visible(&self) -> bool {
        self.labels.get()
    }
    pub fn toggle_labels(&self) {
        self.edited
            .update(|e| preferences::WallEdits { labels: true, ..e });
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
    pub fn toggle_layout(&self) {
        if self.arranging() || self.cfg.camera.len() != 10 {
            return;
        }
        self.select(None);
        self.set_layout(!self.balanced.get());
    }
    pub fn layout_choice(&self) -> Option<bool> {
        (self.cfg.camera.len() == 10).then_some(self.balanced.get())
    }
    pub fn set_layout(&self, balanced: bool) {
        if !self.arranging() {
            self.edited
                .update(|e| preferences::WallEdits { layout: true, ..e });
            self.restore_layout(balanced);
        }
    }
    fn restore_layout(&self, balanced: bool) {
        if self.layout_choice() != Some(!balanced) {
            return;
        }
        self.balanced.set(balanced);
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
                } else if let Some(reason) = tile.startup_error {
                    Err(reason)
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
                    let Ok(file) = sample.try_clone() else {
                        t.waiting
                            .set_text(&format!("{}   /   Cannot open sample. Retrying…", cam.name));
                        t.waiting.show();
                        t.retry = Instant::now() + Duration::from_secs(5);
                        continue;
                    };
                    Feed::sample(&self.cfg, cam, file, t.zoom)
                } else {
                    Feed::live(&self.cfg, cam, t.zoom)
                };
                match start {
                    Ok(mut feed) => {
                        let editor = Rc::downgrade(&self.editor);
                        feed.watch_picture(move || {
                            if let Some(editor) = editor.upgrade() {
                                editor.set_aspect(None);
                            }
                        });
                        if editing == Some(i) {
                            feed.editing(true);
                        }
                        t.show_zoom(&cam.name, feed.current_zoom().scale());
                        t.holder.pack_start(&feed.widget, true, true, 0);
                        feed.widget.show();
                        feed.start();
                        t.startup_error = None;
                        t.feed = Some(feed);
                    }
                    Err(error) => {
                        let (reason, delay) = start_failure(&error);
                        t.startup_error = Some(reason);
                        t.waiting.set_text(&format!("{}   /   {reason}", cam.name));
                        t.waiting.show();
                        t.retry = Instant::now() + delay;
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
                        aspect = feed.editing_aspect();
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
                    // The normalized viewport survives outages, including
                    // a reconnect while the zone editor uses the full frame.
                    t.zoom = feed.current_zoom();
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
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn only_the_nearby_second_press_counts_as_a_double_click() {
        let first = TileClick {
            time: u32::MAX - 19,
            root: (42., 37.),
        };
        let second = TileClick {
            time: 150,
            root: (43., 37.),
        };
        assert!(second.follows(first, 250, 5.));
        assert!(!second.follows(first, 100, 5.));
        assert!(!TileClick {
            root: (50., 37.),
            ..second
        }
        .follows(first, 250, 5.));
    }

    #[test]
    fn shifted_arrows_navigate_at_full_size_and_stay_on_magnified_edges() {
        use gtk::gdk::keys::constants as k;
        let mut zoom = Zoom::default();
        let size = (720, 480);
        let aspect = 1.5;
        let key = |k| zoom::focused_key(k, true, size, aspect).unwrap();
        assert!(handles_zoom_key(key(k::plus), zoom));
        let pan = key(k::Right);
        assert!(!handles_zoom_key(pan, zoom));
        zoom.scroll(4., (1., 0.5));
        assert!(!zoom.adjust(pan, size, aspect));
        assert!(handles_zoom_key(pan, zoom));
        assert!(handles_zoom_key(key(k::Left), zoom));
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn leaving_arrange_returns_focus_to_the_visible_button() -> anyhow::Result<()> {
        gtk::init()?;
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.camera.resize(10, cfg.camera[0].clone());
        for (i, camera) in cfg.camera.iter_mut().enumerate() {
            camera.id = format!("cam{i}");
        }
        let cfg = Rc::new(cfg);
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        let top = row(0);
        let screen = Rc::new(Screen {
            window: window.clone(),
            top: top.clone(),
            bottom: row(0),
            button: gtk::Button::new(),
            mode: Cell::new(ScreenMode::Window),
        });
        let wall = Wall::new(cfg, vec![None, None], screen, temp.path().join("test.toml"));
        let reason = start_failure(&anyhow::anyhow!("test plugin")).0;
        wall.tiles.borrow_mut()[0].startup_error = Some(reason);
        assert!(matches!(
            wall.observations()[0],
            Err("Missing video plugin")
        ));
        wall.tiles.borrow_mut()[0].startup_error = None;
        assert!(matches!(wall.observations()[0], Err("Loading…")));
        top.add(&wall.arrange.button);
        let root = col(0);
        root.add(&top);
        root.add(&wall.view);
        window.add(&root);
        window.show_all();
        wall.select(Some(1));
        wall.restore_layout(true);
        assert_eq!(wall.focus.get(), Some(1));
        assert_eq!(wall.layout_choice(), Some(true));
        wall.toggle_layout();
        assert_eq!(wall.focus.get(), None);
        assert_eq!(wall.layout_choice(), Some(false));
        for apply in [false, true] {
            wall.begin_arrange();
            let tile = wall.tiles.borrow()[0].shell.clone();
            assert!(tile.is_focus());
            wall.finish_arrange(apply);
            assert!(!tile.is_focus());
            assert!(wall.arrange.button.is_visible() && wall.arrange.button.is_focus());
        }
        Ok(())
    }

    #[test]
    fn a_busy_sample_decoder_does_not_trigger_plugin_backoff() {
        let slots = tokio::sync::Semaphore::new(0);
        let busy = slots
            .try_acquire()
            .context("Sample decoders busy")
            .unwrap_err();
        assert_eq!(start_failure(&busy).1, Duration::from_secs(1));
        let plugin = anyhow::anyhow!("Missing video widget");
        assert_eq!(
            start_failure(&plugin),
            ("Missing video plugin", Duration::from_secs(60))
        );
    }
}

use kestrel_wall::model;
mod desktop_io;
mod monitor;
mod recording_settings;
mod review;
mod session;
mod settings;
mod setup;
mod sharing;
mod shortcuts;
mod video;
mod wall;
mod widgets;
mod zone_editor;
mod zoom;
use gtk::{gdk, prelude::*};
use model::{Archive, Config};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use wall::Wall;
use widgets::*;

const NARROW_HEADER: i32 = 1080;
#[derive(Clone, Copy, PartialEq)]
enum ScreenMode {
    Window,
    Full,
    // A tile opened from the desktop should return to the windowed grid.
    Camera,
}

struct Screen {
    window: gtk::Window,
    top: gtk::Box,
    bottom: gtk::Box,
    button: gtk::Button,
    mode: Cell<ScreenMode>,
}

impl Screen {
    fn set(&self, mode: ScreenMode) {
        if self.mode.replace(mode) == mode {
            return;
        }
        let full = mode != ScreenMode::Window;
        if full {
            self.window.fullscreen();
        } else {
            self.window.unfullscreen();
            self.window.maximize();
        }
        self.top.set_height_request(if full { 44 } else { 60 });
        self.bottom.set_visible(!full);
        self.button.set_label(if full {
            // Esc can cancel a drag or leave an editor first. F11 always
            // changes the window state while keeping an in-progress edit.
            "Exit full screen  ·  F11"
        } else {
            "Full screen"
        });
        self.button
            .set_image(Some(&icon(if full { "shrink" } else { "expand" }, 17)));
        active(&self.button, full);
    }
}

fn desktop() -> anyhow::Result<()> {
    gtk::init().map_err(|_| anyhow::anyhow!("No desktop session"))?;
    let provider = gtk::CssProvider::new();
    provider.load_from_data(include_bytes!("style.css"))?;
    gtk::StyleContext::add_provider_for_screen(
        &gdk::Screen::default().unwrap(),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    Ok(())
}

fn is_default_profile(path: &std::path::Path, default: &std::path::Path) -> std::io::Result<bool> {
    // First launch may have no file. Resolve both existing paths before
    // claiming the desktop session, including .. across linked directories.
    if std::path::absolute(path)? == default {
        return Ok(true);
    }
    let resolve = |file: &std::path::Path| match file.canonicalize() {
        Ok(path) => Ok(Some(path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    Ok(matches!((resolve(path)?, resolve(default)?), (Some(p), Some(d)) if p == d))
}

fn sample_files(
    archive: &Archive,
    cfg: &Config,
) -> anyhow::Result<Vec<Option<video::PlaybackFile>>> {
    // Inspect the verified files once at startup, before the GTK event loop.
    let mut failed = false;
    let clips: Vec<_> = cfg
        .camera
        .iter()
        .map(|cam| match archive.sample_file_if_indexed(cam) {
            Ok(file) => file.map(video::PlaybackFile::inspect),
            Err(_) => {
                failed = true;
                None
            }
        })
        .collect();
    if clips.iter().all(Option::is_none) {
        if failed {
            anyhow::bail!("Could not read or verify indexed sample recordings. Check media storage and file access.");
        }
        anyhow::bail!("No sample recordings matched. Check the archive and camera IDs.");
    }
    Ok(clips)
}

fn main() -> anyhow::Result<()> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--kestrel-frame-index"))
    {
        return review::frame_index_worker();
    }
    let Some(options) = kestrel_wall::options::Program::Viewer.options()? else {
        return Ok(());
    };
    let samples = options.samples;
    let default_path = glib::user_config_dir().join("kestrel/cameras.toml");
    // A device import never claims the desktop or needs its session key.
    // Keep diagnostics for invalid explicit profiles usable without a
    // display. Only setup and a default live launch require GTK up front.
    let display = if options.import_device.is_none() {
        desktop()
    } else {
        Ok(())
    };
    let default_profile = if options.import_device.is_some() || display.is_err() {
        false
    } else {
        if std::path::absolute(&options.path)? == default_path {
            true
        } else {
            let custom = options.path.clone();
            let default = default_path.clone();
            let Some(same) = setup::check_alias(std::time::Duration::from_secs(2), move || {
                Ok(is_default_profile(&custom, &default)?)
            }) else {
                return Ok(());
            };
            same
        }
    };
    let default_live = !samples && options.import_device.is_none() && default_profile;
    let interactive = default_live || options.setup;
    let (launch, path, cfg) = if interactive {
        display?;
        let edit_path = options.setup.then_some(options.path.as_path());
        let Some(start) = setup::start(
            &options.path,
            edit_path,
            default_live.then_some(default_path.as_path()),
        )?
        else {
            return Ok(());
        };
        start
    } else {
        let path = Config::resolve(&options.path)?;
        let cfg = kestrel_wall::accounts::load_resolved(&path)?;
        display?;
        (session::Launch::Independent, path, cfg)
    };
    let session = Rc::new(launch);
    let cfg = Rc::new(cfg);
    if let Some((id, file)) = options.import_device {
        let camera = cfg
            .camera
            .iter()
            .find(|camera| camera.id == id)
            .ok_or_else(|| anyhow::anyhow!("Unknown camera ID"))?;
        kestrel_wall::inventory::import(&path, camera, &file)?;
        println!("Device survey saved. Open Cameras (I) to see details.");
        return Ok(());
    }
    if !samples && !interactive {
        cfg.check_transport()?;
    }
    gst::init()?;
    let archive = if samples {
        Archive::open(&cfg).ok()
    } else {
        None
    };
    let clips = if samples {
        let a = archive
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No recordings indexed"))?;
        sample_files(a, &cfg)?
    } else {
        vec![]
    };
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title("Kestrel");
    window.set_default_size(1380, 880);
    window.set_decorated(false);
    window.set_icon(icon("logo", 64).pixbuf().as_ref());
    let root = col(0);
    class(&root, "base");
    window.add(&root);
    let top = row(12);
    class(&top, "app-header");
    top.set_height_request(60);
    root.pack_start(&top, false, false, 0);
    top.add(&icon("logo", 31));
    let brand = label("Kestrel", "brand");
    // Allow the window manager to shrink past the compact-layout breakpoint
    // before GTK allocates the header and hides its optional labels.
    brand.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let brand_rule = divider();
    top.add(&brand);
    top.add(&brand_rule);
    let tabs = row(4);
    let live = button(
        "wall",
        if samples { "Samples" } else { "Live" },
        "Camera wall  (L)",
    );
    let events = button("events", "Events", "Review recordings  (E)");
    let recordings = button("camera", "Recordings", "Browse recorded footage  (R)");
    for b in [&live, &recordings, &events] {
        class(b, "tab");
        tabs.add(b);
    }
    active(&live, true);
    top.add(&tabs);
    let bottom = row(13);
    let full = button("expand", "Full screen", "Full screen  (F11)");
    full.set_can_focus(true);
    let screen = Rc::new(Screen {
        window: window.clone(),
        top: top.clone(),
        bottom: bottom.clone(),
        button: full.clone(),
        mode: Cell::new(ScreenMode::Window),
    });
    let wall = Wall::new(cfg.clone(), clips, screen.clone(), path.clone());
    zone_editor::guard_escape(&window, &wall.editor.panel);
    spacer(&top);
    top.add(&wall.nav);
    let panel = monitor::Monitor::new(&path, &cfg, samples);
    let pause_bar = panel.pause_bar();
    if let Some(bar) = &pause_bar {
        panel
            .button
            .bind_property("sensitive", bar, "sensitive")
            .sync_create()
            .build();
        top.add(bar);
    }
    top.add(&wall.layout_button);
    top.add(&wall.arrange.button);
    let replay = review::Replay::new(&window, (!samples).then(|| path.clone()));
    let bookmarks = button(
        "bookmark",
        "Bookmarks",
        "Bookmark, protect or export an incident  (B)",
    );
    bookmarks.set_no_show_all(true);
    bookmarks.set_can_focus(true);
    top.add(&bookmarks);
    top.add(&replay.button);
    let motion = !samples && cfg.store.is_some() && cfg.any_motion();
    let monitor = {
        top.add(&panel.button);
        let b = panel.button.clone();
        wall.editor
            .panel
            .connect_visible_notify(move |panel| b.set_sensitive(!panel.is_visible()));
        Rc::new(RefCell::new(panel))
    };
    let sharing = (!samples).then(|| sharing::Sharing::new(&window, path.clone(), cfg.clone()));
    if let Some(panel) = sharing.clone() {
        monitor.borrow().connect_web(move || panel.show());
    }
    let clock_rule = divider();
    top.add(&clock_rule);
    let clock = label("", "clock");
    clock.set_ellipsize(gtk::pango::EllipsizeMode::End);
    top.add(&clock);
    top.add(&divider());
    let time_label = clock.clone();
    top.connect_size_allocate(move |bar, rect| {
        // Reserve room for camera navigation and a visible exit at all times.
        let compact = rect.width() < 1240;
        for w in [&brand, &time_label] {
            w.set_visible(!compact);
        }
        for w in [&brand_rule, &clock_rule] {
            w.set_visible(!compact);
        }
        let narrow = rect.width() < NARROW_HEADER;
        bar.set_spacing(if narrow {
            3
        } else if compact {
            6
        } else {
            12
        });
        if narrow {
            class(bar, "narrow");
        } else {
            bar.style_context().remove_class("narrow");
        }
        if compact {
            class(bar, "compact")
        } else {
            bar.style_context().remove_class("compact")
        }
    });
    class(&full, "outline");
    top.add(&full);
    let window_controls = row(0);
    let mini = button("min", "", "Minimize");
    let quit = button("close", "", "Close Kestrel  (Alt+F4)");
    class(&quit, "quit");
    window_controls.add(&mini);
    window_controls.add(&quit);
    top.add(&window_controls);
    let pages = gtk::Stack::new();
    pages.set_homogeneous(false);
    pages.add_named(&wall.view, "live");
    let copies = review::Copies::new(&window, path.clone());
    let review = review::Review::new(cfg.clone(), archive, false, copies.clone());
    let library = review::Review::new(cfg.clone(), None, true, copies.clone());
    review.bind_fullscreen(&full);
    library.bind_fullscreen(&full);
    {
        let events = review.clone();
        let recordings = library.clone();
        replay.button.connect_clicked(glib::clone!(
            #[weak]
            replay,
            move |_| {
                replay.open(if recordings.open.get() {
                    &recordings
                } else {
                    &events
                });
            }
        ));
    }
    pages.add_named(&library.view, "recordings");
    pages.add_named(&review.view, "review");
    root.pack_start(&pages, true, true, 0);
    root.pack_start(&copies.strip, false, false, 0);
    class(&bottom, "app-footer");
    bottom.set_height_request(35);
    bottom.add(&wall.light);
    bottom.add(&wall.status);
    bottom.add(&divider());
    bottom.add(&wall.mode);
    let footer = monitor::footer::Footer::attach(&bottom, &cfg, samples, &monitor);
    {
        let panel_button = monitor.borrow().button.clone();
        let tabs = tabs.clone();
        wall.arrange.bar.connect_visible_notify(move |bar| {
            tabs.set_sensitive(!bar.is_visible());
            panel_button.set_sensitive(!bar.is_visible());
        });
    }
    wall.editor
        .panel
        .connect_visible_notify(move |panel| tabs.set_sensitive(!panel.is_visible()));
    let mode = wall.mode.clone();
    bottom.connect_size_allocate(move |bar, area| {
        mode.set_visible(area.width() >= 1250);
        bar.set_spacing(if area.width() < 1160 { 6 } else { 13 });
    });
    let unsaved = label("View not saved", "zone-warning");
    unsaved.set_no_show_all(true);
    unsaved.set_tooltip_text(Some("Check view.toml for errors or changes from another viewer. Your current choices will last for this session."));
    bottom.add(&unsaved);
    let profile = if samples {
        settings::Profile::Samples
    } else if default_profile {
        settings::Profile::Default
    } else {
        settings::Profile::Custom
    };
    let toggle = {
        let screen = screen.clone();
        let wall = wall.clone();
        Rc::new(move || match screen.mode.get() {
            ScreenMode::Window => screen.set(ScreenMode::Full),
            ScreenMode::Camera if !wall.editing() => wall.select(None),
            ScreenMode::Full | ScreenMode::Camera => screen.set(ScreenMode::Window),
        })
    };
    let t = toggle.clone();
    full.connect_clicked(move |_| t());
    let w = window.clone();
    mini.connect_clicked(move |_| w.iconify());
    let w = window.clone();
    quit.connect_clicked(move |_| w.close());
    let navigate = {
        let review = review.clone();
        let library = library.clone();
        let recordings = recordings.clone();
        let screen = screen.clone();
        let wall = wall.clone();
        let live = live.clone();
        let events = events.clone();
        let test = replay.button.clone();
        let marks = bookmarks.clone();
        Rc::new(
            move |page: &str, from_recorder: Option<(usize, Option<review::Target>)>| {
                let show_events = page != "live";
                // A delayed recorder action can outlive the button that
                // opened it. Never hide an active wall edit behind review.
                if show_events && (wall.arranging() || wall.editing()) {
                    return;
                }
                if let Some(bar) = &pause_bar {
                    bar.set_visible(!show_events);
                }
                test.set_visible(show_events);
                marks.set_visible(show_events && !samples);
                test.set_sensitive(false);
                active(&recordings, page == "recordings");
                active(&events, page == "review");
                active(&live, !show_events);
                pages.set_visible_child_name(page);
                if show_events {
                    let camera = from_recorder.map(|(i, _)| i).or(wall.focus.get());
                    if screen.mode.get() == ScreenMode::Camera {
                        // Keep focus and zoom on return, without taking the desktop
                        // back into full screen when the user presses Escape.
                        screen.set(ScreenMode::Window);
                    }
                    if page == "review" {
                        library.leave();
                        review.enter(
                            camera,
                            from_recorder.is_some(),
                            from_recorder.and_then(|(_, at)| at),
                        );
                    } else {
                        review.leave();
                        library.enter(
                            camera,
                            from_recorder.is_some(),
                            from_recorder.and_then(|(_, at)| at),
                        );
                    }
                    wall.nav.hide();
                    wall.layout_button.hide();
                    wall.arrange.button.hide();
                } else {
                    review.leave();
                    library.leave();
                    wall.select(wall.focus.get());
                }
            },
        )
    };
    {
        let open = navigate.clone();
        let config = cfg.clone();
        monitor.borrow().connect_history(move |i, at| {
            let Some(camera) = config.camera.get(i) else {
                return;
            };
            let page = if config.is_motion(&camera.id) {
                "review"
            } else {
                "recordings"
            };
            open(page, Some((i, at.map(review::Target::Alert))));
        });
    }
    {
        let open = navigate.clone();
        let wall = wall.clone();
        monitor.borrow().connect_view(move |i| {
            open("live", None);
            wall.select(Some(i));
        });
    }
    let latest = navigate.clone();
    footer.connect(move |i, t| latest("review", Some((i, Some(review::Target::Alert(t))))));
    let config = cfg.clone();
    let camera_file = path.clone();
    let guide = shortcuts::Shortcuts::new(&window);
    let help = guide.clone();
    let go = navigate.clone();
    let current = Rc::downgrade(&wall);
    let status = Rc::downgrade(&monitor);
    let web = sharing.as_ref().map(Rc::downgrade);
    let appearance = Rc::new(settings::Appearance::default());
    let preferences_button = settings::control(
        &window,
        &wall,
        profile,
        cfg.clone(),
        appearance.clone(),
        move |window, route| {
            use settings::Route::*;
            match route {
                Setup(section) => {
                    setup::open(&options.path, window, &camera_file, &config, section)
                }
                Devices(i) => monitor::camera_controls::request(window, &camera_file, &config, i),
                Zones(i) => {
                    if let Some(wall) = current.upgrade() {
                        go("live", None);
                        wall.edit(i);
                    }
                }
                Streams | Alerts => {
                    if let Some(m) = status.upgrade() {
                        m.borrow().show(matches!(route, Streams));
                    }
                }
                Web => {
                    if let Some(panel) = web.as_ref().and_then(|p| p.upgrade()) {
                        panel.show();
                    }
                }
                Shortcuts => help.show(),
            }
        },
    );
    for panel in [&wall.arrange.bar, &wall.editor.panel] {
        let b = preferences_button.clone();
        panel.connect_visible_notify(move |panel| b.set_sensitive(!panel.is_visible()));
    }
    bottom.add(&preferences_button);
    bottom.add(&guide.button);
    root.pack_end(&bottom, false, false, 0);
    {
        let open = navigate.clone();
        let archive = library.clone();
        let events = review.clone();
        let parent = window.downgrade();
        let profile = path.clone();
        bookmarks.connect_clicked(move |_| {
            let Some(parent) = parent.upgrade() else {
                return;
            };
            let active = if archive.open.get() {
                &archive
            } else {
                &events
            };
            let open = open.clone();
            active.notebook(&parent, profile.clone(), move |i, target| {
                open("recordings", Some((i, Some(target))));
            });
        });
    }
    let set_page = Rc::new(move |page: &str| navigate(page, None));
    let set = set_page.clone();
    live.connect_clicked(move |_| set("live"));
    let set = set_page.clone();
    events.connect_clicked(move |_| set("review"));
    let set = set_page.clone();
    recordings.connect_clicked(move |_| set("recordings"));
    let wa = wall.clone();
    let lib = library.clone();
    let rev = review.clone();
    let trial = replay.clone();
    let status = monitor.clone();
    let local_web = sharing.clone();
    let account_changes = sharing.clone();
    window.connect_key_press_event(move |win, e| {
        use gdk::keys::constants as key;
        let k = e.keyval();
        let ctrl = e.state().contains(gdk::ModifierType::CONTROL_MASK);
        if ctrl && matches!(k, key::q | key::Q) {
            win.close();
            return glib::Propagation::Stop;
        }
        if ctrl && k == key::comma && preferences_button.is_sensitive() {
            status.borrow().close();
            preferences_button.emit_clicked();
            return glib::Propagation::Stop;
        }
        if matches!(k, key::F1 | key::question) {
            status.borrow().close();
            guide.show();
            return glib::Propagation::Stop;
        }
        if wa.arranging() {
            if wa.arrange_key(k) {
                return glib::Propagation::Stop;
            }
            match k {
                key::Escape => wa.finish_arrange(false),
                key::Return | key::KP_Enter if full.has_focus() => full.emit_clicked(),
                key::Return | key::KP_Enter => wa.finish_arrange(true),
                key::z | key::Z if ctrl => wa.undo_arrange(),
                key::F11 => toggle(),
                _ => {
                    if let Some(d) = k.to_unicode().and_then(|v| v.to_digit(10)) {
                        wa.pick_tile(((d + 9) % 10) as usize);
                    } else {
                        return glib::Propagation::Proceed;
                    }
                }
            }
            return glib::Propagation::Stop;
        }
        {
            let m = status.borrow();
            if !ctrl && !wa.editing() && matches!(k, key::a | key::A | key::i | key::I) {
                m.show(matches!(k, key::i | key::I));
                return glib::Propagation::Stop;
            }
            if !wa.editing() && matches!(k, key::w | key::W) && !ctrl {
                if let Some(panel) = &sharing {
                    m.close();
                    panel.show();
                    return glib::Propagation::Stop;
                }
            }
            if m.visible() {
                if k == key::F11 {
                    m.close();
                    drop(m);
                    toggle();
                    return glib::Propagation::Stop;
                }
                if k == key::Escape {
                    m.close();
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }
        }
        let rev = if lib.open.get() { &lib } else { &rev };
        if wa.editing() {
            match k {
                key::Escape if wa.editor.escape() => (),
                key::Escape => wa.finish_edit(false),
                key::s | key::S if ctrl => wa.finish_edit(true),
                key::z | key::Z
                    if ctrl && !win.focused_widget().is_some_and(|w| w.is::<gtk::Entry>()) =>
                {
                    wa.editor.undo()
                }
                key::F11 => toggle(),
                _ => return glib::Propagation::Proceed,
            }
            return glib::Propagation::Stop;
        }
        match k {
            key::F11 => toggle(),
            key::Escape if screen.mode.get() != ScreenMode::Window => toggle(),
            key::Escape if rev.comparing() => rev.toggle_compare(),
            key::Escape if rev.open.get() => set_page("live"),
            key::Escape => wa.select(None),
            key::l | key::L => set_page("live"),
            key::e | key::E => set_page("review"),
            key::r | key::R => set_page("recordings"),
            key::g | key::G => {
                set_page("live");
                wa.toggle_layout();
            }
            key::m | key::M if !rev.open.get() => wa.begin_arrange(),
            key::h | key::H => wa.toggle_labels(),
            key::z | key::Z if !rev.open.get() && !ctrl => wa.edit(wa.focus.get().unwrap_or(0)),
            key::z | key::Z if rev.open.get() && !ctrl => trial.open(rev),
            key::b | key::B if bookmarks.is_visible() && !ctrl => bookmarks.emit_clicked(),
            key::F5 if rev.open.get() => rev.refresh(),
            key::c | key::C if rev.open.get() && !ctrl => rev.toggle_compare(),
            key::t | key::T if rev.open.get() && !ctrl => rev.jump_to_time(),
            key::d | key::D if rev.open.get() && !ctrl => rev.show_day(),
            key::Up | key::Down if rev.open.get() && !ctrl => {
                // Let focused filters and speed selectors handle their own
                // arrows. An alert can return to a list with no focused row.
                if win.focused_widget().is_some_and(|w| {
                    w.is::<gtk::ComboBox>() || w.ancestor(gtk::ComboBox::static_type()).is_some()
                }) {
                    return glib::Propagation::Proceed;
                }
                rev.step(if k == key::Up { -1 } else { 1 });
            }
            key::s | key::S
                if rev.open.get() && e.state().contains(gdk::ModifierType::CONTROL_MASK) =>
            {
                rev.save_copy()
            }
            key::space if rev.open.get() => rev.toggle(),
            key::comma | key::period if rev.open.get() && !ctrl => rev.step_frame(k == key::comma),
            key::bracketleft if rev.open.get() => rev.adjust_speed(-1),
            key::bracketright if rev.open.get() => rev.adjust_speed(1),
            key::BackSpace if rev.open.get() => rev.adjust_speed(0),
            key::Left | key::Right
                if rev.open.get() && e.state().contains(gdk::ModifierType::SHIFT_MASK) =>
            {
                rev.jump_motion(k == key::Left)
            }
            key::Left if rev.open.get() => rev.jump(-10.),
            key::Right if rev.open.get() => rev.jump(10.),
            _ if !rev.open.get() && wa.zoom_key(e) => (),
            key::Left => wa.step(-1),
            key::Right => wa.step(1),
            _ => {
                if let Some(d) = k.to_unicode().and_then(|v| v.to_digit(10)) {
                    let camera = ((d + 9) % 10) as usize;
                    if rev.comparing() {
                        rev.compare_camera(camera);
                    } else {
                        set_page("live");
                        wa.select(Some(camera));
                    }
                } else {
                    return glib::Propagation::Proceed;
                }
            }
        }
        glib::Propagation::Stop
    });
    window.maximize();
    window.show_all();
    wall.select(None);
    let settings = Rc::new(RefCell::new(None));
    let initial_warning = Rc::new(Cell::new(false));
    // A close during the initial read must wait for the merged settings.
    // Cancelling drops just the receiver, so a later close can replace it.
    let waiting = Rc::new(RefCell::new(None));
    if default_profile {
        let reply = waiting.clone();
        let restored_wall = wall.clone();
        let restored_monitor = monitor.clone();
        let target = settings.clone();
        let failed = initial_warning.clone();
        wall::Preferences::restore(
            default_path.with_file_name("view.toml"),
            wall.clone(),
            motion.then(|| monitor.clone()),
            samples,
            move |result| {
                appearance.refresh(&restored_wall);
                let waiting = reply.borrow_mut().take();
                match result {
                    Ok(mut settings) => {
                        if let (Some(writer), Some(send)) = (settings.as_mut(), waiting) {
                            writer.finish(
                                &restored_wall,
                                motion.then(|| restored_monitor.borrow()).as_deref(),
                                send,
                            );
                        }
                        target.replace(settings);
                    }
                    Err(_) => failed.set(true),
                }
                // Dropping the sender on error tells the close dialog to warn.
            },
        );
    }
    let on_close = copies.clone();
    let closing = session.clone();
    let close_settings = settings.clone();
    let restore_failed = initial_warning.clone();
    let close_wall = wall.clone();
    let close_monitor = monitor.clone();
    window.connect_delete_event(move |window, _| {
        if desktop_io::closing() {
            return glib::Propagation::Stop;
        }
        if account_changes
            .as_ref()
            .is_some_and(|panel| panel.hold_quit())
        {
            return glib::Propagation::Stop;
        }
        let on_close = on_close.clone();
        let finished = (default_profile && !samples).then(|| {
            let (send, receive) = std::sync::mpsc::channel();
            if let Some(p) = close_settings.borrow_mut().as_mut() {
                p.finish(
                    &close_wall,
                    motion.then(|| close_monitor.borrow()).as_deref(),
                    send,
                );
            } else if !restore_failed.get() {
                waiting.replace(Some(send));
            }
            receive
        });
        let session = closing.clone();
        desktop_io::finish(window, finished, move || {
            on_close.cancel();
            session.quit();
        });
        glib::Propagation::Stop
    });
    let autosave = settings.clone();
    let mut last_health = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(2))
        .unwrap_or_else(std::time::Instant::now);
    let mut last_check = std::time::Instant::now();
    let wa = wall.clone();
    let status = monitor.clone();
    let r = review.clone();
    let lib = library.clone();
    let progress = copies.clone();
    let heartbeat = glib::timeout_add_local(std::time::Duration::from_millis(125), move || {
        if let Ok(now) = glib::DateTime::now_local().and_then(|t| t.format("%H:%M:%S")) {
            if clock.text() != now {
                clock.set_text(&now);
            }
        }
        if last_check.elapsed() >= std::time::Duration::from_millis(400) {
            last_check = std::time::Instant::now();
            let view_warning = initial_warning.get()
                || autosave
                    .borrow_mut()
                    .as_mut()
                    .is_some_and(|p| !p.update(&wa, motion.then(|| status.borrow()).as_deref()));
            if desktop_io::unconfirmed() {
                unsaved.set_text("Check settings");
                unsaved.set_tooltip_text(Some("A background save could not be confirmed. Reopen the affected settings to check them."));
                unsaved.show();
            } else {
                unsaved.set_visible(view_warning);
                if view_warning {
                    unsaved.set_text("View not saved");
                    unsaved.set_tooltip_text(Some("Check view.toml for errors or changes from another viewer. Your current choices will last for this session."));
                }
            }
        }
        wa.tick();
        status.borrow_mut().tick(&wa);
        if last_health.elapsed() >= std::time::Duration::from_millis(800) {
            last_health = std::time::Instant::now();
            footer.refresh(&status.borrow(), bottom.allocated_width());
        }
        progress.tick();
        r.tick();
        lib.tick();
        if replay.button.is_visible() {
            replay
                .button
                .set_sensitive(r.replay_ready() || lib.replay_ready());
        }
        glib::ControlFlow::Continue
    });
    session.run();
    heartbeat.remove();
    // The cleanup dialog can dispatch GTK events long after the wall
    // closes. End any browser session before waiting for the disk.
    let web_shutdown = local_web.and_then(|panel| panel.stop_web());
    window.hide();
    review.leave();
    library.leave();
    wall.stop();
    review::incident_ui::shutdown();
    copies.shutdown();
    if web_shutdown.is_some_and(|stop| !stop.wait()) {
        eprintln!("Could not confirm the local web companion stopped.");
    }
    desktop_io::finish_camera();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    #[ignore = "Run under a private test display with xvfb-run -a cargo test --bin kestrel desktop_save_recovery -- --ignored"]
    fn desktop_save_recovery() {
        // GTK requires both cases to use the same initialization thread.
        gtk::init().unwrap();
        sharing::check_refresh();
        settings::check_login_retry();
        setup::check_stalled_exit();
        // Retarget the default name after identifying an explicit alias.
        let dir = tempfile::tempdir().unwrap();
        let chosen = dir.path().join("chosen.toml");
        let default = dir.path().join("default.toml");
        fs::write(
            &chosen,
            include_str!("../cameras.example.toml").replace("rtsp://", "rtsps://"),
        )
        .unwrap();
        std::os::unix::fs::symlink(&chosen, &default).unwrap();
        assert!(is_default_profile(&chosen, &default).unwrap());
        fs::remove_file(&default).unwrap();
        fs::write(&default, "not a profile").unwrap();
        let (_, opened, _) = setup::start(&chosen, None, Some(&default))
            .unwrap()
            .unwrap();
        assert_eq!(opened, chosen);
        let (release, stall) = std::sync::mpsc::channel();
        let same = setup::check_alias(std::time::Duration::from_millis(100), move || {
            let _ = stall.recv_timeout(std::time::Duration::from_secs(4));
            Ok(true)
        });
        assert_eq!(same, None);
        release.send(()).unwrap();
        assert_eq!(
            setup::check_alias(std::time::Duration::from_secs(2), || anyhow::bail!(
                "read failed"
            )),
            None
        );
        assert_eq!(
            setup::check_alias(std::time::Duration::from_secs(2), || Ok(false)),
            Some(false)
        );
        assert_eq!(
            setup::check_alias(std::time::Duration::from_secs(2), || Ok(true)),
            Some(true)
        );
    }

    #[test]
    fn launch_recognizes_the_missing_default_and_equivalent_existing_paths() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let default = dir.path().join("kestrel/cameras.toml");
        assert!(is_default_profile(&default, &default)?);
        fs::create_dir(dir.path().join("kestrel"))?;
        let relative = dir.path().join("kestrel/../kestrel/cameras.toml");
        fs::write(&default, "")?;
        assert!(is_default_profile(&relative, &default)?);
        let other = dir.path().join("another.toml");
        fs::write(&other, "")?;
        assert!(!is_default_profile(&other, &default)?);
        fs::remove_file(&default)?;
        std::os::unix::fs::symlink(&other, &default)?;
        assert!(is_default_profile(&Config::resolve(&default)?, &default)?);
        fs::remove_file(&default)?;
        std::os::unix::fs::symlink(&default, &default)?;
        assert!(is_default_profile(&other, &default).is_err());
        Ok(())
    }

    #[test]
    fn a_sample_wall_needs_at_least_one_verified_clip() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.recordings = Some(dir.path().to_owned());
        cfg.archive_db = Some(dir.path().join("index.db"));
        let db = rusqlite::Connection::open(dir.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
              INSERT INTO recordings VALUES ('gate','missing.mp4',1,12);",
        )?;
        let archive = Archive::imported_reader(&cfg)?;
        let missing = sample_files(&archive, &cfg).err().unwrap().to_string();
        assert!(missing.contains("indexed") && !missing.contains("missing.mp4"));
        db.execute("UPDATE recordings SET camera='unknown'", [])?;
        let unmatched = sample_files(&archive, &cfg).err().unwrap().to_string();
        assert!(unmatched.contains("camera IDs") && unmatched != missing);
        db.execute_batch(
            "UPDATE recordings SET camera='gate';
            INSERT INTO recordings VALUES ('garage','absent.mp4',1,12);",
        )?;
        fs::create_dir(dir.path().join("missing.mp4"))?;
        assert!(sample_files(&archive, &cfg).is_err());
        fs::remove_dir(dir.path().join("missing.mp4"))?;
        fs::write(dir.path().join("missing.mp4"), "test")?;
        let samples = sample_files(&archive, &cfg)?;
        assert!(samples[0].is_some() && samples[1].is_none());
        Ok(())
    }
}

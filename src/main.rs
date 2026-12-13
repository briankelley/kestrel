use kestrel_wall::model;
mod monitor;
mod review;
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

const WALL_HINTS: &str = "Click for full screen     /     Scroll to zoom     /     Right-click for motion zones     /     Esc  Back";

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
            "Exit full screen  ·  Esc"
        } else {
            "Full screen"
        });
        self.button
            .set_image(Some(&icon(if full { "shrink" } else { "expand" }, 17)));
        active(&self.button, full);
    }
}

fn main() -> anyhow::Result<()> {
    let Some(options) = kestrel_wall::options::Program::Viewer.options()? else {
        return Ok(());
    };
    let samples = options.samples;
    let path = Config::resolve(&options.path)?;
    let cfg = Rc::new(Config::load(&path)?);
    if !samples {
        cfg.check_transport()?;
    }
    gst::init()?;
    gtk::init().map_err(|_| anyhow::anyhow!("No desktop session"))?;
    let archive = if samples {
        Archive::open(&cfg).ok()
    } else {
        None
    };
    let clips = if samples {
        let a = archive
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No recordings indexed"))?;
        cfg.camera
            .iter()
            .map(|cam| a.sample_file(cam).ok())
            .collect::<Vec<_>>()
    } else {
        vec![]
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_data(include_bytes!("style.css"))?;
    gtk::StyleContext::add_provider_for_screen(
        &gdk::Screen::default().unwrap(),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title("Kestrel");
    window.set_default_size(1380, 880);
    window.set_decorated(false);
    window.set_icon(icon("logo", 64).pixbuf().as_ref());
    let root = col(0);
    class(&root, "base");
    window.add(&root);
    let top = row(12);
    class(&top, "top");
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
    let screen = Rc::new(Screen {
        window: window.clone(),
        top: top.clone(),
        bottom: bottom.clone(),
        button: full.clone(),
        mode: Cell::new(ScreenMode::Window),
    });
    let wall = Wall::new(cfg.clone(), clips, screen.clone(), path.clone());
    spacer(&top);
    top.add(&wall.nav);
    top.add(&wall.layout_button);
    top.add(&wall.arrange.button);
    let recording = !samples && cfg.store.is_some();
    let monitor = {
        let panel = monitor::Monitor::new(&path, &cfg, samples);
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
        bar.set_spacing(if compact { 6 } else { 12 });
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
    pages.add_named(&library.view, "recordings");
    pages.add_named(&review.view, "review");
    root.pack_start(&pages, true, true, 0);
    root.pack_start(&copies.strip, false, false, 0);
    class(&bottom, "bottom");
    bottom.set_height_request(35);
    bottom.add(&wall.light);
    bottom.add(&wall.status);
    bottom.add(&divider());
    bottom.add(&wall.mode);
    spacer(&bottom);
    let hints = label(WALL_HINTS, "foot");
    hints.set_ellipsize(gtk::pango::EllipsizeMode::End);
    {
        let hints = hints.clone();
        {
            let hints = hints.clone();
            let tabs = tabs.clone();
            let panel_button = monitor.borrow().button.clone();
            wall.arrange.bar.connect_visible_notify(move |bar| {
                tabs.set_sensitive(!bar.is_visible());
                panel_button.set_sensitive(!bar.is_visible());
                hints.set_text(if bar.is_visible() {
                    "1–9, 0  Select camera     /     Ctrl+Z  Undo     /     Enter  Done     /     Esc  Cancel"
                } else { WALL_HINTS });
            });
        }
        wall.editor.panel.connect_visible_notify(move |panel| {
            tabs.set_sensitive(!panel.is_visible());
            hints.set_text(if panel.is_visible() {
                "Click a zone to edit     /     Right-click to remove     /     Ctrl+Z  Undo     /     Esc  Back"
            } else { WALL_HINTS });
        });
    }
    bottom.add(&hints);
    let guide = shortcuts::Shortcuts::new(&window);
    bottom.add(&guide.button);
    root.pack_end(&bottom, false, false, 0);
    let toggle = {
        let screen = screen.clone();
        let wall = wall.clone();
        Rc::new(move || {
            if wall.editing() && screen.mode.get() == ScreenMode::Camera {
                wall.finish_edit(false);
            }
            match screen.mode.get() {
                ScreenMode::Window => screen.set(ScreenMode::Full),
                ScreenMode::Full => screen.set(ScreenMode::Window),
                ScreenMode::Camera => wall.select(None),
            }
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
        Rc::new(move |page: &str, from_recorder: Option<usize>| {
            let show_events = page != "live";
            active(&recordings, page == "recordings");
            active(&events, page == "review");
            active(&live, !show_events);
            pages.set_visible_child_name(page);
            if show_events {
                let camera = from_recorder.or(wall.focus.get());
                if screen.mode.get() == ScreenMode::Camera {
                    // Keep focus and zoom on return, without taking the desktop
                    // back into full screen when the user presses Escape.
                    screen.set(ScreenMode::Window);
                }
                if page == "review" {
                    library.leave();
                    review.enter(camera, from_recorder.is_some());
                } else {
                    review.leave();
                    library.enter(camera, from_recorder.is_some());
                }
                hints.set_text("Click or Space  Play / pause     /     Scroll to zoom     /     ← →  Seek 10s     /     Esc  Back");
                wall.nav.hide();
                wall.layout_button.hide();
                wall.arrange.button.hide();
            } else {
                review.leave();
                library.leave();
                hints.set_text(WALL_HINTS);
                wall.select(wall.focus.get());
            }
        })
    };
    {
        let open = navigate.clone();
        let page = if cfg.motion_only {
            "review"
        } else {
            "recordings"
        };
        monitor
            .borrow()
            .connect_history(move |i| open(page, Some(i)));
    }
    {
        let open = navigate.clone();
        let wall = wall.clone();
        monitor.borrow().connect_view(move |i| {
            open("live", None);
            wall.select(Some(i));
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
    let status = monitor.clone();
    window.connect_key_press_event(move |win, e| {
        use gdk::keys::constants as key;
        let k = e.keyval();
        let ctrl = e.state().contains(gdk::ModifierType::CONTROL_MASK);
        if ctrl && matches!(k, key::q | key::Q) {
            win.close();
            return glib::Propagation::Stop;
        }
        if matches!(k, key::F1 | key::question) {
            status.borrow().close();
            guide.show();
            return glib::Propagation::Stop;
        }
        if wa.arranging() {
            match k {
                key::Escape => wa.finish_arrange(false),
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
                key::z | key::Z if ctrl => wa.editor.undo(),
                key::F11 => toggle(),
                _ => return glib::Propagation::Proceed,
            }
            return glib::Propagation::Stop;
        }
        match k {
            key::F11 => toggle(),
            key::Escape if screen.mode.get() != ScreenMode::Window => toggle(),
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
            key::z | key::Z if !rev.open.get() => wa.edit(wa.focus.get().unwrap_or(0)),
            key::F5 if rev.open.get() => rev.refresh(),
            key::s | key::S
                if rev.open.get() && e.state().contains(gdk::ModifierType::CONTROL_MASK) =>
            {
                rev.save_copy()
            }
            key::space if rev.open.get() => rev.toggle(),
            key::Left if rev.open.get() => rev.jump(-10.),
            key::Right if rev.open.get() => rev.jump(10.),
            key::Left => wa.step(-1),
            key::Right => wa.step(1),
            _ => {
                if let Some(d) = k.to_unicode().and_then(|v| v.to_digit(10)) {
                    set_page("live");
                    wa.select(Some(((d + 9) % 10) as usize));
                } else {
                    return glib::Propagation::Proceed;
                }
            }
        }
        glib::Propagation::Stop
    });
    let on_close = copies.clone();
    window.connect_delete_event(move |_, _| {
        on_close.cancel();
        gtk::main_quit();
        glib::Propagation::Stop
    });
    window.maximize();
    window.show_all();
    wall.select(None);
    let default_path = glib::user_config_dir().join("kestrel/cameras.toml");
    let preferences = default_path.with_file_name("view.toml");
    if options.path == default_path {
        wall.restore_view(&preferences, recording.then(|| monitor.borrow()).as_deref());
    }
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
        wa.tick();
        status.borrow_mut().tick(&wa);
        progress.tick();
        r.tick();
        lib.tick();
        glib::ControlFlow::Continue
    });
    gtk::main();
    heartbeat.remove();
    window.hide();
    if options.path == default_path {
        wall.save_view(&preferences, recording.then(|| monitor.borrow()).as_deref());
    }
    review.leave();
    library.leave();
    wall.stop();
    copies.shutdown();
    Ok(())
}

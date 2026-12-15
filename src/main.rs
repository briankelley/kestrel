use kestrel_wall::model;
mod review;
mod video;
mod wall;
mod widgets;
use gtk::{gdk, prelude::*};
use model::{Archive, Config};
use std::{cell::Cell, rc::Rc};
use wall::Wall;
use widgets::*;
fn live_preferences(path: &std::path::Path, default_path: &std::path::Path, samples: bool) -> bool {
    !samples && Config::resolve(default_path).is_ok_and(|default| path == default)
}

fn main() -> anyhow::Result<()> {
    let Some(options) = kestrel_wall::options::Program::Viewer.options()? else {
        return Ok(());
    };
    let samples = options.samples;
    let path = Config::resolve(&options.path)?;
    let cfg = Rc::new(kestrel_wall::accounts::load_resolved(&path)?);
    if let Some((id, file)) = options.import_device {
        let camera = cfg
            .camera
            .iter()
            .find(|camera| camera.id == id)
            .ok_or_else(|| anyhow::anyhow!("Unknown camera ID"))?;
        kestrel_wall::inventory::import(&path, camera, &file)?;
        println!("Device survey saved.");
        return Ok(());
    }
    if !samples {
        cfg.check_transport()?;
    }
    gst::init()?;
    gtk::init().map_err(|_| anyhow::anyhow!("No desktop session"))?;
    let thumbnails = cfg.thumbnails.as_deref().and_then(review::Thumbnails::open);
    let archive = Archive::open(&cfg).ok();
    let clips = if samples {
        let a = archive
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No recordings indexed"))?;
        cfg.camera
            .iter()
            .map(|cam| a.sample_file(cam).map(Rc::new))
            .collect::<anyhow::Result<Vec<_>>>()?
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
    top.add(&label("Kestrel", "brand"));
    top.add(&divider());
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
    let wall = Wall::new(cfg.clone(), clips);
    spacer(&top);
    top.add(&wall.nav);
    top.add(&wall.layout_button);
    top.add(&divider());
    let clock = label("", "clock");
    top.add(&clock);
    top.add(&divider());
    let full = button("expand", "Full screen", "Full screen  (F11)");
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
    let review = review::Review::new(cfg.clone(), archive, thumbnails, false);
    let library = review::Review::new(cfg.clone(), None, None, true);
    pages.add_named(&library.view, "recordings");
    pages.add_named(&review.view, "review");
    root.pack_start(&pages, true, true, 0);
    let bottom = row(13);
    class(&bottom, "bottom");
    bottom.set_height_request(35);
    bottom.add(&wall.light);
    bottom.add(&wall.status);
    bottom.add(&divider());
    bottom.add(&wall.mode);
    spacer(&bottom);
    let hints = label(
        "Double-click to focus     /     H  Labels     /     F11  Full screen     /     Esc  Back",
        "foot",
    );
    bottom.add(&hints);
    root.pack_end(&bottom, false, false, 0);
    let fullscreen = Rc::new(Cell::new(false));
    let toggle = {
        let window = window.clone();
        let fullscreen = fullscreen.clone();
        let full = full.clone();
        let top = top.clone();
        let bottom = bottom.clone();
        Rc::new(move || {
            let f = !fullscreen.get();
            fullscreen.set(f);
            if f {
                window.fullscreen();
            } else {
                window.unfullscreen();
                window.maximize();
            }
            top.set_height_request(if f { 44 } else { 60 });
            bottom.set_visible(!f);
            full.set_label(if f {
                "Exit full screen  ·  Esc"
            } else {
                "Full screen"
            });
            full.set_image(Some(&icon(if f { "shrink" } else { "expand" }, 17)));
            active(&full, f);
        })
    };
    let t = toggle.clone();
    full.connect_clicked(move |_| t());
    let w = window.clone();
    mini.connect_clicked(move |_| w.iconify());
    let w = window.clone();
    quit.connect_clicked(move |_| w.close());
    let set_page = {
        let review = review.clone();
        let library = library.clone();
        let recordings = recordings.clone();
        let wall = wall.clone();
        let live = live.clone();
        let events = events.clone();
        Rc::new(move |page: &str| {
            let show_events = page != "live";
            active(&recordings, page == "recordings");
            active(&events, page == "review");
            active(&live, !show_events);
            pages.set_visible_child_name(page);
            if show_events {
                if page == "review" {
                    library.leave();
                    review.enter();
                } else {
                    review.leave();
                    library.enter();
                }
                hints.set_text("Space  Play / pause     /     ← →  Seek 10s     /     Esc  Back");
                wall.nav.hide();
                wall.layout_button.hide();
            } else {
                review.leave();
                library.leave();
                hints.set_text("Double-click to focus     /     H  Labels     /     F11  Full screen     /     Esc  Back");
                wall.select(wall.focus.get());
            }
        })
    };
    let set = set_page.clone();
    live.connect_clicked(move |_| set("live"));
    let set = set_page.clone();
    events.connect_clicked(move |_| set("review"));
    let set = set_page.clone();
    recordings.connect_clicked(move |_| set("recordings"));
    let wa = wall.clone();
    let lib = library.clone();
    let rev = review.clone();
    window.connect_key_press_event(move |win, e| {
        use gdk::keys::constants as key;
        let k = e.keyval();
        let rev = if lib.open.get() { &lib } else { &rev };
        match k {
            key::F11 => toggle(),
            key::Escape if fullscreen.get() => toggle(),
            key::Escape => {
                set_page("live");
                wa.select(None);
            }
            key::l | key::L => set_page("live"),
            key::e | key::E => set_page("review"),
            key::r | key::R => set_page("recordings"),
            key::g | key::G => {
                set_page("live");
                wa.toggle_layout();
            }
            key::h | key::H => wa.toggle_labels(),
            key::space if rev.open.get() => rev.toggle(),
            key::Left if rev.open.get() => rev.jump(-10.),
            key::Right if rev.open.get() => rev.jump(10.),
            key::Left => wa.step(-1),
            key::Right => wa.step(1),
            key::q if e.state().contains(gdk::ModifierType::CONTROL_MASK) => win.close(),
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
    window.connect_delete_event(|_, _| {
        gtk::main_quit();
        glib::Propagation::Stop
    });
    window.maximize();
    window.show_all();
    wall.select(None);
    let default_path = glib::user_config_dir().join("kestrel/cameras.toml");
    // An archive-only launch must never rewrite the live wall settings.
    let preferences = if live_preferences(&path, &default_path, samples) {
        wall::preferences::Session::restore(&wall, default_path.with_file_name("view.toml"))
            .inspect_err(|_| {
                eprintln!("Display preferences unavailable. Keeping the existing file.")
            })
            .ok()
    } else {
        None
    };
    let wa = wall.clone();
    let r = review.clone();
    let lib = library.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(125), move || {
        if let Ok(now) = glib::DateTime::now_local().and_then(|t| t.format("%H:%M:%S")) {
            if clock.text() != now {
                clock.set_text(&now);
            }
        }
        wa.tick();
        r.tick();
        lib.tick();
        glib::ControlFlow::Continue
    });
    gtk::main();
    window.hide();
    if let Some(session) = preferences {
        if session.finish(&wall).is_err() {
            eprintln!("Could not save display preferences.");
        }
    }
    review.leave();
    library.leave();
    wall.stop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn linked_default_restores_only_its_live_profile() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("live.toml");
        std::fs::write(&file, "")?;
        let default = root.path().join("cameras.toml");
        std::os::unix::fs::symlink(&file, &default)?;
        let path = Config::resolve(&default)?;
        assert!(live_preferences(&path, &default, false));
        assert!(!live_preferences(&path, &default, true));
        std::fs::remove_file(&default)?;
        assert!(!live_preferences(&path, &default, false));
        std::fs::write(&default, "")?;
        assert!(!live_preferences(&path, &default, false));
        Ok(())
    }
}

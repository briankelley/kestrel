//! Passive diagnostics. Read the wall's existing sinks only when this tab is visible.
use super::{devices, field, style};
use crate::{model::Config, video::Observation, wall::Wall, widgets::*};
use gtk::{prelude::*, Button, Label, Popover};
use std::{
    rc::Rc,
    time::{Duration, Instant},
};

struct CameraRow {
    configured: &'static str,
    codec: Label,
    size: Label,
    decoder: Label,
    fps: Label,
    dropped: Label,
    open: Button,
    previous: Option<(u64, u64)>,
}

pub(super) struct Streams {
    pub view: gtk::Stack,
    summary: Label,
    notice: Label,
    rows: Vec<CameraRow>,
    last: Option<Instant>,
    samples: bool,
    device: Option<Rc<devices::Card>>,
}

fn rate(previous: Option<(u64, u64)>, (counter, frames): (u64, u64), elapsed: Duration) -> String {
    // A new pipeline, seek or sample loop can reset the sink counters.
    let count = previous
        .filter(|(id, _)| *id == counter)
        .and_then(|(_, prev)| frames.checked_sub(prev));
    match count {
        Some(n) if elapsed >= Duration::from_millis(500) && elapsed <= Duration::from_secs(3) => {
            format!("{:.1}", n as f64 / elapsed.as_secs_f64())
        }
        _ => "—".into(),
    }
}

impl Streams {
    pub fn new(path: &std::path::Path, cfg: &Config, samples: bool, panel: &Popover) -> Self {
        let view = col(10);
        let summary = label("Reading video streams…", "dim");
        summary.set_xalign(0.);
        view.add(&summary);
        let columns = row(12);
        for (name, width) in [
            ("Camera", 17),
            ("Video", 7),
            ("Frame size", 13),
            ("Decoder", 11),
            ("FPS", 6),
            ("Drops", 7),
        ] {
            columns.add(&field(name, width));
        }
        class(&columns, "status-head");
        view.add(&columns);
        let list = col(0);
        let scroll = super::panel_scroll(panel, 350);
        scroll.add(&list);
        view.pack_start(&scroll, true, true, 0);
        let mut rows = Vec::new();
        let mut links = Vec::new();
        for camera in &cfg.camera {
            let line = row(12);
            class(&line, "status-row");
            let name = field(&camera.name, 17);
            name.set_single_line_mode(true);
            name.set_tooltip_text(Some(&camera.name));
            line.add(&name);
            let configured = devices::codec(&camera.codec);
            let codec = field(configured, 7);
            line.add(&codec);
            let size = field("—", 13);
            let decoder = field("—", 11);
            let fps = field("—", 6);
            let dropped = field("—", 7);
            for value in [&size, &decoder, &fps, &dropped] {
                line.add(value);
            }
            if camera.force_square_pixels {
                size.set_tooltip_text(Some("The wall displays this camera with square pixels."));
            }
            let open = button("expand", "", &format!("View {}", camera.name));
            open.set_can_focus(true);
            class(&open, "history-link");
            line.add(&open);
            if !samples {
                let device = Button::with_label("Device");
                device.set_tooltip_text(Some(&format!(
                    "Device details and camera page for {}",
                    camera.name
                )));
                device.set_no_show_all(true);
                class(&device, "history-link");
                class(&device, "device-link");
                line.add(&device);
                links.push(device);
            }
            list.add(&line);
            rows.push(CameraRow {
                configured,
                codec,
                size,
                decoder,
                fps,
                dropped,
                open,
                previous: None,
            });
        }
        let footer = label(
            "FPS measures displayed frames. Drops count frames skipped by the player.",
            "dim",
        );
        footer.set_xalign(0.);
        view.add(&footer);
        let notice = label("", "dim");
        notice.set_xalign(0.);
        notice.set_line_wrap(true);
        notice.set_max_width_chars(60);
        notice.set_no_show_all(true);
        class(&notice, "signal");
        view.add(&notice);
        let stack = gtk::Stack::new();
        stack.add_named(&view, "streams");
        let device = (!samples).then(|| devices::attach(path, cfg, panel, &stack, links));
        Self {
            view: stack,
            summary,
            notice,
            rows,
            last: None,
            samples,
            device,
        }
    }

    pub fn connect_view(&self, panel: &Popover, open: impl Fn(usize) + 'static) {
        let open = Rc::new(open);
        for (i, row) in self.rows.iter().enumerate() {
            let panel = panel.downgrade();
            let open = open.clone();
            row.open.connect_clicked(move |_| {
                if let Some(panel) = panel.upgrade() {
                    panel.hide();
                    open(i);
                }
            });
        }
    }

    pub fn tick(&mut self, wall: &Wall) {
        if !self.view.is_mapped() {
            self.last = None;
            return;
        }
        let now = Instant::now();
        if self
            .last
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(1))
        {
            return;
        }
        let elapsed = self
            .last
            .replace(now)
            .map_or(Duration::ZERO, |at| now.duration_since(at));
        let mut hardware = 0;
        let mut software = 0;
        for (i, (row, input)) in self.rows.iter_mut().zip(wall.observations()).enumerate() {
            let codec = input
                .as_ref()
                .ok()
                .and_then(|o| o.clip_codec)
                .map(devices::codec)
                .unwrap_or(row.configured);
            row.codec.set_text(codec);
            if let Some(device) = &self.device {
                // Only a running decoder confirms the configured codec. Use
                // its raw frame size, before zoom or pixel aspect correction.
                device.observe(i, codec, input.as_ref().ok().map(|o| (o.width, o.height)));
            }
            row.size.set_text("—");
            row.decoder.set_text("—");
            row.fps.set_text("—");
            row.dropped.set_text("—");
            let mut accelerated = false;
            if let Ok(Observation {
                width,
                height,
                hw,
                rendered,
                counter,
                dropped,
                ..
            }) = input
            {
                hardware += usize::from(hw);
                software += usize::from(!hw);
                accelerated = hw;
                row.size.set_text(&format!("{width} × {height}"));
                row.decoder.set_text(if hw { "NVDEC" } else { "Software" });
                let reading = (counter, rendered);
                row.fps.set_text(&rate(row.previous, reading, elapsed));
                row.previous = Some(reading);
                if let Some(count) = dropped {
                    row.dropped.set_text(&count.to_string());
                }
            } else if let Err(reason) = input {
                row.size.set_text(reason);
                row.previous = None;
            }
            style(&row.decoder, "healthy", accelerated);
        }
        let count = self.rows.len();
        let online = hardware + software;
        let label = if self.samples { "playing" } else { "live" };
        self.summary.set_text(&format!(
            "{online} of {count} {label}    /    {hardware} NVDEC    /    {software} software"
        ));
        if let Some(text) = kestrel_wall::stream::software_notice() {
            self.notice.set_text(text);
            self.notice.set_visible(software != 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn displayed_rate_requires_two_recent_observations_and_handles_reconnects() {
        let second = Duration::from_secs(1);
        assert_eq!(rate(Some((1, 5)), (2, 10), second), "—");
        assert_eq!(rate(Some((2, 10)), (2, 25), second), "15.0");
        assert_eq!(rate(None, (1, 900), second), "—");
        assert_eq!(
            rate(Some((1, 900)), (1, 917), Duration::from_millis(1100)),
            "15.5"
        );
        assert_eq!(rate(Some((1, 900)), (1, 900), second), "0.0");
        assert_eq!(rate(Some((1, 900)), (1, 1), second), "—");
        assert_eq!(rate(Some((1, 900)), (1, 1700), second * 8), "—");
    }
}

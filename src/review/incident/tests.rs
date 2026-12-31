use super::*;
use gst::prelude::*;
use rusqlite::Connection;
use std::{fs, os::unix::fs::PermissionsExt};

struct Fixture {
    _root: tempfile::TempDir,
    camera_file: PathBuf,
    cfg: Config,
    db: Connection,
    media: PathBuf,
    output: PathBuf,
}

fn sample(path: &Path, codec: &str, pattern: &str, rate: u8) -> anyhow::Result<()> {
    sample_length(path, codec, pattern, rate, 20)
}

fn sample_length(
    path: &Path,
    codec: &str,
    pattern: &str,
    rate: u8,
    frames: u32,
) -> anyhow::Result<()> {
    gst::init()?;
    let encoder = if codec == "h264" {
        "x264enc threads=1"
    } else {
        "x265enc option-string=pools=none:frame-threads=1"
    };
    let spec=format!("videotestsrc num-buffers={frames} pattern={pattern} ! \
        video/x-raw,width=160,height=90,format=I420,framerate={rate}/1 ! \
        {encoder} key-int-max=10 tune=zerolatency speed-preset=ultrafast ! {codec}parse ! mp4mux ! filesink name=dest");
    let pipe = gst::parse::launch(&spec)?
        .downcast::<gst::Pipeline>()
        .unwrap();
    pipe.by_name("dest")
        .unwrap()
        .set_property("location", path.to_str().unwrap());
    pipe.set_state(gst::State::Playing)?;
    let message = pipe.bus().unwrap().timed_pop_filtered(
        gst::ClockTime::from_seconds(10),
        &[gst::MessageType::Error, gst::MessageType::Eos],
    );
    pipe.set_state(gst::State::Null)?;
    assert_eq!(message.unwrap().type_(), gst::MessageType::Eos);
    Ok(())
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        let root = tempfile::tempdir()?;
        let media = root.path().join("media");
        let output = root.path().join("saved");
        for path in [&media, &output] {
            fs::create_dir(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        let camera_file = root.path().join("private.toml");
        let example = include_str!("../../../cameras.example.toml");
        fs::write(
            &camera_file,
            format!("username='not-for-export'\npassword='unrelated-secret'\n{example}"),
        )?;
        let mut cfg = Config::load(&camera_file)?;
        cfg.archive_db = Some(media.join("index.db"));
        cfg.store = Some(media.clone());
        cfg.recordings = Some(media.clone());
        let db = Connection::open(media.join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
            CREATE TABLE motion_clips(camera,path,start_time,end_time,state,bytes,inode,modified);",
        )?;
        Ok(Self {
            _root: root,
            camera_file,
            cfg,
            db,
            media,
            output,
        })
    }

    fn add(&self, id: &str, file: &str, start: f64, end: f64) -> anyhow::Result<()> {
        let path = self.media.join(file);
        if !path.exists() {
            fs::write(&path, b"placeholder")?;
        }
        self.db.execute(
            "INSERT INTO recordings VALUES(?1,?2,?3,?4)",
            (id, file, start, end),
        )?;
        Ok(())
    }

    fn source(&self, native: bool) -> Source {
        let archive = if native {
            Archive::motion_reader(&self.cfg)
        } else {
            Archive::imported_reader(&self.cfg)
        }
        .unwrap();
        Source::Current(archive.identity())
    }

    fn spec(&self, native: bool) -> Spec {
        Spec::new(
            &self.cfg,
            &self.camera_file,
            self.source(native),
            vec![1, 0],
            1.25..5.25,
            self.output.clone(),
        )
        .unwrap()
    }
}

#[test]
fn late_excerpt_starts_near_the_selected_keyframe_and_uses_original_timestamps(
) -> anyhow::Result<()> {
    let f = Fixture::new()?;
    sample_length(&f.media.join("late.mp4"), "h264", "ball", 10, 150)?;
    f.add("gate", "late.mp4", 1., 16.)?;
    let mut spec = f.spec(false);
    spec.window = 13.25..14.25;
    let state = ample();
    let Status::Complete(dir) = spec.save(&state).unwrap() else {
        anyhow::bail!("Missing export");
    };
    let report: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("manifest.json"))?)?;
    let movie = &report["compilation"];
    assert_eq!(movie["frames"], 10);
    let chapter = &movie["chapters"][0];
    assert_eq!(chapter["first_frame_utc"], utc(13.3).unwrap());
    assert_eq!(chapter["last_frame_utc"], utc(14.2).unwrap());
    let lead = state.control.lead_frames.load(Ordering::Relaxed);
    eprintln!("Decoded {lead} earlier frames");
    assert!(lead <= 10, "Decoded {lead} earlier frames before excerpt");
    Ok(())
}

#[test]
fn compiles_real_h265_and_h264_in_a_silent_chronological_reel() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    sample(&f.media.join("gate.mp4"), "h265", "ball", 10)?;
    sample(&f.media.join("garage.mp4"), "h264", "smpte", 10)?;
    f.add("gate", "gate.mp4", 1., 3.)?;
    f.add("garage", "garage.mp4", 2., 4.)?;
    let state = ample();
    let status = f.spec(true).save(&state).unwrap();
    let Status::Complete(path) = status else {
        anyhow::bail!("Unexpected export outcome {status:?}");
    };
    assert!(path.join("incident.mp4").exists(), "Missing preview");
    assert_eq!(
        fs::read(path.join("000001.mp4"))?,
        fs::read(f.media.join("gate.mp4"))?
    );
    assert_eq!(
        fs::read(path.join("000002.mp4"))?,
        fs::read(f.media.join("garage.mp4"))?
    );
    assert_eq!(state.progress(), Status::Compiling { done: 2, total: 2 });
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(path.join("manifest.json"))?)?;
    assert_eq!(manifest["playback_order"], serde_json::json!([0, 1]));
    assert_eq!(manifest["compilation"]["frames"], 37);
    assert_eq!(
        manifest["compilation"]["chapters"][0]["source"],
        "000001.mp4"
    );
    assert_eq!(
        manifest["compilation"]["chapters"][1]["source"],
        "000002.mp4"
    );
    assert_eq!(
        manifest["compilation"]["chapters"][0]["first_frame_utc"],
        "1970-01-01T00:00:01.300000000Z"
    );
    for name in [
        "manifest.json",
        "index.html",
        "000001.mp4",
        "000002.mp4",
        "incident.mp4",
    ] {
        assert_eq!(path.join(name).metadata()?.mode() & 0o777, 0o600);
    }
    assert_eq!(path.metadata()?.mode() & 0o777, 0o700);
    use sha2::{Digest, Sha256};
    for file in [
        &manifest["clips"][0],
        &manifest["clips"][1],
        &manifest["compilation"],
    ] {
        let bytes = fs::read(path.join(file["file"].as_str().unwrap()))?;
        assert_eq!(file["bytes"], bytes.len());
        assert_eq!(file["sha256"], format!("{:x}", Sha256::digest(&bytes)));
    }
    let decoded = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-count_frames",
            "-show_entries",
            "stream=codec_name,nb_read_frames,width,height,duration",
            "-of",
            "json",
        ])
        .arg(path.join("incident.mp4"))
        .output()?;
    assert!(decoded.status.success());
    let info: serde_json::Value = serde_json::from_slice(&decoded.stdout)?;
    let streams = info["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0]["codec_name"], "h264");
    assert_eq!(streams[0]["width"], 960);
    assert_eq!(streams[0]["height"], 540);
    assert_eq!(streams[0]["nb_read_frames"], "37");
    let duration = streams[0]["duration"].as_str().unwrap().parse::<f64>()?;
    assert!((duration - 3.7).abs() < 0.01, "{duration}");
    Ok(())
}

fn ample() -> Progress {
    Progress {
        control: Arc::new(Control {
            available: Some(|_, _, _| u64::MAX),
            ..Control::default()
        }),
        ..Progress::default()
    }
}

#[test]
fn cancellation_stops_a_sealed_source_between_checksum_blocks() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let path = f.media.join("sealed.mp4");
    fs::write(&path, vec![7; 4 * 64 * 1024])?;
    f.add("gate", "sealed.mp4", 1., 3.)?;
    let file = fs::File::open(&path)?;
    let info = file.metadata()?;
    let stamp = kestrel_wall::seal::create(&file, &info)?;
    f.db.execute(
        "INSERT INTO motion_clips VALUES('gate','sealed.mp4',1.,3.,1,?1,?2,?3)",
        (info.len(), info.ino(), stamp),
    )?;
    let spec = f.spec(true);
    let mut archive = spec.archive().unwrap();
    let clip = archive.clips(&f.cfg.camera[0], 0, 4)?.pop().unwrap();
    let state = ample();
    let signal = state.control.clone();
    let blocks = Arc::new(AtomicUsize::new(0));
    let observed = blocks.clone();
    // Let the first checksum block proceed, then emulate Cancel. The
    // desktop callback itself never stops a read, only the job flag can.
    let result = archive.desktop_read(
        move || {
            observed.fetch_add(1, Ordering::Relaxed);
            signal.cancelled.store(true, Ordering::Relaxed);
            false
        },
        |archive| Ok(source(archive, &clip, &state.control).map(drop)),
    )?;
    assert_eq!(result, Err(CANCELLED));
    assert_eq!(blocks.load(Ordering::Relaxed), 1);
    state.control.cancelled.store(false, Ordering::Relaxed);
    f.db.execute("UPDATE motion_clips SET state=2", [])?;
    assert_eq!(source(&archive, &clip, &state.control).unwrap_err(), SOURCE);
    Ok(())
}

#[test]
fn only_the_optional_movie_runs_out_of_space() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    fn movie(file: &fs::File) -> bool {
        let info = file.metadata().unwrap();
        info.is_file() && info.nlink() == 0
    }
    fn output_name(file: &fs::File, name: &str) -> bool {
        fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .unwrap()
            .ends_with(name)
    }
    let f = Fixture::new()?;
    let path = f.media.join("original.mp4");
    sample(&path, "h265", "ball", 10)?;
    f.add("gate", "original.mp4", 1., 3.)?;
    let spec = f.spec(true);
    let original = fs::read(&path)?;
    for block in ["report", "publication", "movie"] {
        let mut state = ample();
        let guard = Arc::get_mut(&mut state.control).unwrap();
        // Keep the original admissible. A small remaining allowance only
        // during muxing must not authorize spending the recorder's reserve.
        guard.available = Some(match block {
            "report" => |_, output, _| {
                if movie(output) || output_name(output, "manifest.json") {
                    0
                } else {
                    u64::MAX
                }
            },
            "publication" => |_, output, files| {
                if movie(output) || files == 0 {
                    0
                } else {
                    u64::MAX
                }
            },
            _ => |_, output, _| {
                if movie(output) {
                    kestrel_wall::RECORDING_RESERVE_BYTES
                } else {
                    u64::MAX
                }
            },
        });
        let result = spec.save(&state);
        assert_eq!(fs::read(&path)?, original);
        if block != "movie" {
            assert_eq!(result, Err(super::super::SPACE));
            assert_eq!(fs::read_dir(&f.output)?.count(), 0);
            continue;
        }
        let Status::Complete(saved) = result.unwrap() else {
            anyhow::bail!("The original was not published")
        };
        assert_eq!(fs::read(saved.join("000001.mp4"))?, original);
        assert!(!saved.join("incident.mp4").exists());
        assert!(saved.join("index.html").is_file());
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(saved.join("manifest.json"))?)?;
        assert!(manifest["compilation"].is_null());
        assert!(manifest["compilation_unavailable"]
            .as_str()
            .unwrap()
            .contains("space"));
    }
    Ok(())
}

#[test]
fn imported_dates_outside_utc_preserve_numeric_endpoints() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let end = 253_402_300_800.;
    let start = -62_135_596_801.;
    f.add("gate", "future.mp4", 1., end)?;
    f.add("garage", "past.mp4", start, 4.)?;
    let Status::Complete(saved) = f.spec(false).save(&ample()).unwrap() else {
        anyhow::bail!("The originals were not published")
    };
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(saved.join("manifest.json"))?)?;
    let first = &manifest["clips"][0];
    let last = &manifest["clips"][1];
    assert_eq!(first["recorded"]["start_unix"], start);
    assert_eq!(first["recorded"]["start_utc"], "Unavailable");
    assert_eq!(first["recorded"]["end_utc"], utc(4.).unwrap());
    assert_eq!(first["excerpt"]["start_unix"], 1.25);
    assert_eq!(last["recorded"]["end_unix"], end);
    assert_eq!(last["recorded"]["end_utc"], "Unavailable");
    assert_eq!(last["recorded"]["start_utc"], utc(1.).unwrap());
    assert_eq!(last["excerpt"]["end_unix"], 5.25);
    assert_eq!(last["excerpt"]["end_utc"], utc(5.25).unwrap());
    assert_eq!(fs::read(saved.join("000001.mp4"))?, b"placeholder");
    assert_eq!(fs::read(saved.join("000002.mp4"))?, b"placeholder");
    Ok(())
}

#[test]
fn clips_are_coalesced_per_camera_with_exact_half_open_boundaries() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    for (id, file, start, end) in [
        ("gate", "before.mp4", 0., 1.25),
        ("gate", "after.mp4", 5.25, 8.),
        ("gate", "first.mp4", 0.5, 2.5),
        ("gate", "first.mp4", 0.5, 2.5),
        ("gate", "nested.mp4", 1.5, 2.),
        ("gate", "second.mp4", 2., 3.5),
        ("gate", "adjacent.mp4", 3.5, 3.75),
        ("garage", "other.mp4", 1.3, 4.),
        ("gate", "last.mp4", 5.125, 5.5),
    ] {
        f.add(id, file, start, end)?;
    }
    for native in [true, false] {
        let spec = f.spec(native);
        let selection = spec.scan(&mut spec.archive().unwrap(), &ample()).unwrap();
        assert_eq!(selection.coverage[0], [1.25..3.75, 5.125..5.25]);
        assert_eq!(selection.coverage[1].len(), 1);
        assert_eq!(selection.coverage[1][0], 1.3..4.);
        let intervals = selection
            .chapters()
            .iter()
            .map(|p| (p.part.camera, p.span.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            intervals,
            [
                (0, 1.25..2.5),
                (1, 1.3..4.),
                (0, 2.5..3.5),
                (0, 3.5..3.75),
                (0, 5.125..5.25),
            ]
        );
        assert_eq!(selection.parts.len(), 6);
    }
    Ok(())
}

#[test]
fn unavailable_preview_leaves_originals_and_a_complete_private_report() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    f.add("gate", "private-file.mp4", 2.25, 3.5)?;
    f.add("gate", "late.mp4", 4.5, 5.5)?;
    let spec = f.spec(false);
    let Status::Complete(dir) = spec.save(&ample()).unwrap() else {
        anyhow::bail!("Archive did not publish");
    };
    let text = fs::read_to_string(dir.join("manifest.json"))?;
    let html = fs::read_to_string(dir.join("index.html"))?;
    for item in [
        "private-file",
        "example.invalid",
        "not-for-export",
        "unrelated-secret",
        "rtsp://",
        f.media.to_str().unwrap(),
    ] {
        assert!(!text.contains(item) && !html.contains(item));
    }
    let data: serde_json::Value = serde_json::from_str(&text)?;
    assert_eq!(data["source"], "Imported archive");
    assert_eq!(data["clips"][1]["recorded"]["end_unix"], 5.5);
    assert_eq!(data["clips"][1]["excerpt"]["end_unix"], 5.25);
    assert_eq!(data["cameras"][0]["gaps"][0]["start_unix"], 1.25);
    assert_eq!(data["cameras"][0]["gaps"][0]["end_unix"], 2.25);
    assert_eq!(data["cameras"][0]["gaps"][1]["start_unix"], 3.5);
    assert_eq!(data["cameras"][0]["gaps"][1]["end_unix"], 4.5);
    assert_eq!(data["cameras"][1]["gaps"][0], data["window"]);
    assert!(data["compilation"].is_null());
    assert!(data["compilation_unavailable"].is_string());
    assert!(!dir.join("incident.mp4").exists());
    assert!(html.contains("000001.mp4") && html.contains("000002.mp4"));
    assert_eq!(fs::read(dir.join("000001.mp4"))?, b"placeholder");
    assert_eq!(spec.save(&ample()).unwrap_err(), EXISTS);
    assert_eq!(fs::read_dir(f.output)?.count(), 1);
    Ok(())
}

#[test]
fn oversized_incident_value_reports_the_metadata_limit() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    f.db.execute_batch(
        "ALTER TABLE recordings RENAME TO unused;
         CREATE VIEW recordings AS SELECT 'gate' AS camera, zeroblob(16777217) AS path,
           1.0 AS start_time,4.0 AS end_time;",
    )?;
    let spec = f.spec(false);
    assert!(matches!(
        spec.scan(&mut spec.archive().unwrap(), &ample()),
        Err(MANY)
    ));
    assert_eq!(fs::read_dir(f.output)?.count(), 0);
    Ok(())
}

#[test]
fn redundant_legacy_separators_cannot_exhaust_the_selection() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    fs::write(f.media.join("name.mp4"), b"clip")?;
    f.db.execute_batch(
        "ALTER TABLE recordings RENAME TO unused;
         CREATE VIEW recordings AS WITH RECURSIVE n(i) AS (
           VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<257)
         SELECT 'gate' AS camera,
           '/media/frigate/recordings/'||replace(hex(zeroblob(32768)),'0','/')||'name.mp4' AS path,
           1.0 AS start_time,4.0 AS end_time FROM n;",
    )?;
    let spec = f.spec(false);
    assert!(matches!(
        spec.scan(&mut spec.archive().unwrap(), &ample()),
        Err(MANY)
    ));
    assert_eq!(fs::read_dir(f.output)?.count(), 0);
    Ok(())
}

#[test]
fn aliases_of_one_import_keep_only_the_selected_verified_entry() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    f.add("gate", "a.mp4", 1., 4.)?;
    std::os::unix::fs::symlink("a.mp4", f.media.join("b.mp4"))?;
    f.add("gate", "b.mp4", 1., 4.)?;
    let spec = f.spec(false);
    let mut archive = spec.archive().unwrap();
    let selected = spec.scan(&mut archive, &ample()).unwrap();
    assert_eq!(selected.parts.len(), 1);
    let clip = &selected.parts[0].clip;
    archive.recheck_publication(clip)?;
    f.db.execute("UPDATE recordings SET end_time=4.5 WHERE path='b.mp4'", [])?;
    assert!(spec.scan(&mut archive, &ample()).is_err());
    f.db.execute("DELETE FROM recordings WHERE path='a.mp4'", [])?;
    assert!(archive.recheck_publication(clip).is_err());
    Ok(())
}

#[test]
fn conflicting_camera_rows_are_rejected_and_retired_membership_is_rechecked() -> anyhow::Result<()>
{
    let f = Fixture::new()?;
    f.add("gate", "name.mp4", 1., 4.)?;
    let spec = f.spec(true);
    let mut archive = spec.archive().unwrap();
    let state = ample();
    let selected = spec.scan(&mut archive, &state).unwrap();
    spec.verify(&archive, &selected, &state).unwrap();
    f.add("garage", "name.mp4", 1., 4.)?;
    assert!(spec.scan(&mut archive, &state).is_err());
    f.db.execute("DELETE FROM recordings WHERE camera='gate'", [])?;
    assert_eq!(spec.verify(&archive, &selected, &state), Err(SOURCE));
    assert!(f.media.join("name.mp4").exists());
    assert_eq!(fs::read_dir(f.output)?.count(), 0);
    Ok(())
}

#[test]
fn cancellation_and_exhausted_space_clean_partial_originals() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    f.add("gate", "first.mp4", 1., 2.)?;
    f.add("garage", "second.mp4", 3., 4.)?;
    for canceled in [true, false] {
        let mut state = ample();
        let guard = Arc::get_mut(&mut state.control).unwrap();
        guard.available = Some(if canceled {
            |c, _, _| {
                if c.copied.load(Ordering::Relaxed) > 0 {
                    c.cancelled.store(true, Ordering::Relaxed);
                }
                u64::MAX
            }
        } else {
            |c, _, _| {
                if c.copied.load(Ordering::Relaxed) > 0 {
                    0
                } else {
                    u64::MAX
                }
            }
        });
        assert_eq!(
            f.spec(true).save(&state).unwrap_err(),
            if canceled {
                CANCELLED
            } else {
                super::super::SPACE
            }
        );
        assert_eq!(state.control.copied.load(Ordering::Relaxed), 11);
        assert_eq!(fs::read_dir(&f.output)?.count(), 0);
        assert_eq!(fs::read(f.media.join("first.mp4"))?, b"placeholder");
    }
    Ok(())
}

#[test]
fn only_chosen_cameras_reach_the_incident_even_on_retry() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    f.add("gate", "first.mp4", 1., 4.)?;
    let spec = Spec::new(
        &f.cfg,
        &f.camera_file,
        f.source(false),
        vec![1],
        1.25..5.25,
        f.output.clone(),
    )
    .unwrap();
    assert_eq!(spec.config.camera.len(), f.cfg.camera.len());
    assert!(spec
        .config
        .camera
        .iter()
        .all(|c| c.url.is_empty() && c.name.is_empty()));
    assert_eq!(spec.save(&ample()), Err(EMPTY));
    f.add("garage", "other.mp4", 1., 4.)?;
    fs::write(f.media.join("other.mp4"), b"selected")?;
    let Status::Complete(dir) = spec.save(&ample()).unwrap() else {
        anyhow::bail!("Missing export");
    };
    let report: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("manifest.json"))?)?;
    assert_eq!(report["cameras"].as_array().unwrap().len(), 1);
    assert_eq!(report["cameras"][0]["id"], "garage");
    assert_eq!(report["clips"].as_array().unwrap().len(), 1);
    assert_eq!(report["clips"][0]["camera"], "garage");
    assert_eq!(fs::read(dir.join("000001.mp4"))?, b"selected");
    Ok(())
}

#[test]
fn a_playing_selection_cannot_export_from_a_replacement_before_first_scan() -> anyhow::Result<()> {
    for native in [true, false] {
        let f = Fixture::new()?;
        f.add("gate", "clip.mp4", 1., 4.)?;
        let spec = f.spec(native);
        let index = f.media.join("index.db");
        let old = f.media.join("old.db");
        fs::rename(&index, &old)?;
        fs::copy(old, &index)?;
        assert_eq!(spec.save(&ample()), Err(SOURCE));
        assert_eq!(fs::read_dir(&f.output)?.count(), 0);
        assert!(matches!(
            f.spec(native).save(&ample()),
            Ok(Status::Complete(_))
        ));
    }
    Ok(())
}

#[test]
fn imported_timestamp_rechecks_agree_on_signed_zero_only() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    f.add("gate", "starts.mp4", -0.0, 2.)?;
    f.add("gate", "ends.mp4", -1., -0.0)?;
    let mut spec = f.spec(false);
    spec.window = -1.0..2.0;
    let state = ample();
    let mut archive = spec.archive().unwrap();
    let selected = spec.scan(&mut archive, &state).unwrap();
    assert_eq!(selected.parts.len(), 2);
    assert!(selected.parts[0].clip.end.is_sign_negative());
    assert!(selected.parts[1].clip.start.is_sign_negative());
    f.db.execute_batch(
        "UPDATE recordings SET start_time=0.0 WHERE start_time=0;
         UPDATE recordings SET end_time=0.0 WHERE end_time=0;",
    )?;
    spec.verify(&archive, &selected, &state).unwrap();
    for part in &selected.parts {
        archive.recheck_publication(&part.clip)?;
    }
    f.db.execute(
        "UPDATE recordings SET end_time=? WHERE end_time=2",
        [2.0_f64.next_up()],
    )?;
    assert_eq!(spec.verify(&archive, &selected, &state), Err(SOURCE));
    Ok(())
}

#[test]
fn bookmark_generation_rotated_after_verification_prevents_publication() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    let f = Fixture::new()?;
    f.add("gate", "clip.mp4", 1., 4.)?;
    f.db.execute_batch(
        "CREATE TABLE kestrel_notebook(id,generation);
         INSERT INTO kestrel_notebook VALUES(1,zeroblob(16));",
    )?;
    let mut spec = f.spec(true);
    spec.source = Source::Bookmark(Archive::motion_reader(&f.cfg)?.bookmark_source()?);
    let mut state = ample();
    Arc::get_mut(&mut state.control).unwrap().available = Some(|_, dir, files| {
        if files == 0 {
            let stage = fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).unwrap();
            assert!(stage.join("manifest.json").exists());
            let db = stage
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("media/index.db");
            Connection::open(db)
                .unwrap()
                .execute_batch("UPDATE kestrel_notebook SET generation=randomblob(16)")
                .unwrap();
        }
        u64::MAX
    });
    assert_eq!(spec.save(&state), Err(crate::review::STALE_BOOKMARK));
    assert_eq!(fs::read_dir(&f.output)?.count(), 0);
    // The same selected media does not depend on bookmark generation.
    assert!(matches!(f.spec(true).save(&state), Ok(Status::Complete(_))));
    Ok(())
}

#[test]
fn saved_bookmark_export_refuses_a_replacement_even_before_scan() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    f.add("gate", "clip.mp4", 1., 4.)?;
    f.db.execute_batch(
        "CREATE TABLE kestrel_bookmarks(id,camera,start_time,end_time,title,protected);
         CREATE TABLE kestrel_protected(path,bookmark_id);
         CREATE TABLE kestrel_notebook(id,generation);
         INSERT INTO kestrel_notebook VALUES(1,zeroblob(16));
         INSERT INTO kestrel_bookmarks VALUES(1,'gate',1.25,5.25,'Gate',0);",
    )?;
    let mut spec = f.spec(true);
    let saved = || Archive::motion_reader(&f.cfg)?.bookmarks(&f.cfg.camera);
    spec.source = Source::Bookmark(saved()?.remove(0).source());
    let index = f.media.join("index.db");
    let old = f.media.join("old.db");
    fs::rename(&index, &old)?;
    fs::copy(old, &index)?;
    // Same rows, same generation and same media, but a new catalog.
    assert_eq!(
        spec.save(&ample()).unwrap_err(),
        crate::review::STALE_BOOKMARK
    );
    assert_eq!(fs::read_dir(&f.output)?.count(), 0);
    spec.source = Source::Bookmark(saved()?.remove(0).source());
    let mut archive = spec.archive().unwrap();
    let selection = spec.scan(&mut archive, &ample()).unwrap();
    Connection::open(&index)?
        .execute_batch("UPDATE kestrel_notebook SET generation=randomblob(16)")?;
    assert_eq!(
        spec.verify(&archive, &selection, &ample()),
        Err(crate::review::STALE_BOOKMARK)
    );
    assert_eq!(
        spec.save(&ample()).unwrap_err(),
        crate::review::STALE_BOOKMARK
    );
    assert_eq!(fs::read_dir(&f.output)?.count(), 0);
    spec.source = Source::Bookmark(saved()?.remove(0).source());
    assert!(matches!(spec.save(&ample()), Ok(Status::Complete(_))));
    Ok(())
}

#[test]
fn invalid_and_empty_windows_and_archive_destinations_do_not_publish() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    for (indices, window) in [
        (vec![], 1.0..3.),
        (vec![1, 1], 1.0..3.),
        (vec![2], 1.0..3.),
        (vec![0], 2.0..2.),
        (vec![0], 1.0..86_402.),
        (vec![0], 1.0..f64::NAN),
    ] {
        assert!(Spec::new(
            &f.cfg,
            &f.camera_file,
            f.source(true),
            indices,
            window,
            f.output.clone()
        )
        .is_err());
    }
    let mut spec = f.spec(true);
    assert_eq!(spec.save(&ample()).unwrap_err(), EMPTY);
    f.add("gate", "clip.mp4", 1., 2.)?;
    spec.destination = f.media.clone();
    assert_eq!(spec.save(&ample()).unwrap_err(), super::super::PRIVATE);
    let link = f.output.join("link");
    std::os::unix::fs::symlink(&f.media, &link)?;
    spec.destination = link;
    assert_eq!(spec.save(&ample()).unwrap_err(), DESTINATION);
    assert_eq!(fs::read_dir(f.output)?.count(), 1);
    Ok(())
}

#[test]
fn preview_duration_describes_encoded_frames_for_slower_cameras() -> anyhow::Result<()> {
    let mut f = Fixture::new()?;
    f.cfg.camera[1].force_square_pixels = true;
    sample(&f.media.join("slow.mp4"), "h264", "ball", 5)?;
    f.add("garage", "slow.mp4", 1., 5.)?;
    let status = f.spec(false).save(&ample()).unwrap();
    let Status::Complete(dir) = status else {
        anyhow::bail!("Unexpected save {status:?}");
    };
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json"))?)?;
    assert_eq!(manifest["compilation"]["frames"], 18);
    let measured = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(dir.join("incident.mp4"))
        .output()?;
    let duration = std::str::from_utf8(&measured.stdout)?
        .trim()
        .parse::<f64>()?;
    let declared = manifest["compilation"]["duration_seconds"]
        .as_f64()
        .unwrap();
    assert!(
        (duration - declared).abs() < 0.001,
        "Measured {duration}, declared {declared}"
    );
    Ok(())
}

#[test]
fn a_web_stream_can_never_use_the_desktop_export_query() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    f.add("gate", "private.mp4", 1., 3.)?;
    let reader = Archive::stream_reader(&f.cfg, 0)?;
    let mut found = 0;
    let error = reader
        .visit_recordings(&f.cfg.camera[0], 1.0..3.0, || true, |_| found += 1)
        .unwrap_err();
    assert_eq!(error.to_string(), "Desktop archive required");
    assert_eq!(found, 0);
    Ok(())
}

#[test]
fn same_camera_can_change_codec_inside_the_selected_window() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    sample(&f.media.join("old.mp4"), "h264", "smpte", 10)?;
    sample(&f.media.join("new.mp4"), "h265", "ball", 10)?;
    f.add("gate", "old.mp4", 1., 3.)?;
    f.add("gate", "new.mp4", 3., 5.)?;
    let Status::Complete(path) = f.spec(true).save(&ample()).unwrap() else {
        anyhow::bail!("Expected a complete bundle");
    };
    let report: serde_json::Value = serde_json::from_slice(&fs::read(path.join("manifest.json"))?)?;
    assert!(path.join("incident.mp4").is_file());
    assert_eq!(
        report["compilation"]["chapters"].as_array().unwrap().len(),
        2
    );
    assert_eq!(report["compilation"]["frames"], 37);
    Ok(())
}

#[test]
fn empty_imports_never_extend_coverage_or_block_good_originals() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    fs::write(f.media.join("empty.mp4"), [])?;
    f.add("gate", "empty.mp4", 1., 6.)?;
    assert_eq!(f.spec(false).save(&ample()), Err(EMPTY));
    f.add("gate", "present.mp4", 2., 3.)?;
    let Status::Complete(dir) = f.spec(false).save(&ample()).unwrap() else {
        panic!()
    };
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json"))?)?;
    assert_eq!(manifest["clips"].as_array().unwrap().len(), 1);
    assert_eq!(manifest["cameras"][0]["coverage"][0]["start_unix"], 2.);
    assert_eq!(manifest["cameras"][0]["coverage"][0]["end_unix"], 3.);
    assert_eq!(manifest["cameras"][0]["gaps"].as_array().unwrap().len(), 2);
    assert_eq!(fs::read(dir.join("000001.mp4"))?, b"placeholder");
    Ok(())
}

#[test]
fn shared_store_is_rechecked_before_the_next_write() -> anyhow::Result<()> {
    use std::os::{fd::AsRawFd, unix::fs::symlink};
    let mut f = Fixture::new()?;
    let other = tempfile::tempdir_in("/dev/shm")?;
    fs::set_permissions(other.path(), fs::Permissions::from_mode(0o700))?;
    let root = f.output.parent().unwrap();
    let store = root.join("store");
    symlink(other.path(), &store)?;
    f.cfg.store = Some(store.clone());
    f.cfg.store_identity = Some(kestrel_wall::storage::Location::for_recorder(&f.cfg)?.identity()?);
    f.add("gate", "first.mp4", 1., 3.)?;
    let mut state = ample();
    Arc::get_mut(&mut state.control).unwrap().available = Some(|_, dir, files| {
        let path = fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).unwrap();
        if files == 1 && path.is_dir() {
            let root = path.parent().unwrap().parent().unwrap();
            fs::remove_file(root.join("store")).unwrap();
            symlink(root.join("media"), root.join("store")).unwrap();
        }
        // Admit the preflight and directory probes. Only the check on
        // the open output file sees the loss of free space.
        if path.ends_with("000001.mp4") {
            kestrel_wall::RECORDING_RESERVE_BYTES
        } else {
            u64::MAX
        }
    });
    assert_eq!(f.spec(false).save(&state), Err(super::super::SPACE));
    assert_eq!(fs::read_link(&store)?, f.media);
    assert_eq!(state.control.copied.load(Ordering::Relaxed), 0);
    assert_eq!(fs::read_dir(&f.output)?.count(), 0);

    // Without a configured recorder that amount covers an import-only copy.
    f.cfg.store = None;
    f.cfg.store_identity = None;
    let mut state = ample();
    Arc::get_mut(&mut state.control).unwrap().available =
        Some(|_, _, _| kestrel_wall::RECORDING_RESERVE_BYTES);
    let Status::Complete(dir) = f.spec(false).save(&state).unwrap() else {
        anyhow::bail!("Expected the imported recording");
    };
    assert_eq!(fs::read(dir.join("000001.mp4"))?, b"placeholder");
    Ok(())
}

#[test]
fn movie_sync_and_read_failures_keep_both_reports_and_originals() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    sample(&f.media.join("source.mp4"), "h264", "ball", 10)?;
    f.add("gate", "source.mp4", 1., 3.)?;
    for reason in ["could not be written", "could not be read"] {
        let mut state = ample();
        if reason == "could not be written" {
            state.sync_movie_error = Some(Errno::EIO);
        } else {
            state.read_movie_error = Some(Errno::EIO);
        }
        let mut spec = f.spec(true);
        spec.destination = f.output.join(reason);
        fs::create_dir(&spec.destination)?;
        fs::set_permissions(&spec.destination, fs::Permissions::from_mode(0o700))?;
        let Status::Complete(dir) = spec.save(&state).unwrap() else {
            panic!()
        };
        assert_eq!(
            fs::read(dir.join("000001.mp4"))?,
            fs::read(f.media.join("source.mp4"))?
        );
        assert!(!dir.join("incident.mp4").exists());
        let report: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json"))?)?;
        assert!(report["compilation"].is_null());
        assert!(report["compilation_unavailable"]
            .as_str()
            .unwrap()
            .contains(reason));
        assert!(dir.join("index.html").is_file());
    }
    Ok(())
}

#[test]
fn a_completed_movie_yields_space_to_both_required_reports() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    let f = Fixture::new()?;
    sample(&f.media.join("source.mp4"), "h264", "ball", 10)?;
    f.add("gate", "source.mp4", 1., 3.)?;
    let mut state = ample();
    Arc::get_mut(&mut state.control).unwrap().available = Some(|_, file, _| {
        let path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        if path.ends_with("index.html") && path.with_file_name("incident.mp4").is_file() {
            0
        } else {
            u64::MAX
        }
    });
    let Status::Complete(dir) = f.spec(true).save(&state).unwrap() else {
        panic!()
    };
    assert!(!dir.join("incident.mp4").exists());
    assert_eq!(
        fs::read(dir.join("000001.mp4"))?,
        fs::read(f.media.join("source.mp4"))?
    );
    let report: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("manifest.json"))?)?;
    assert!(report["compilation"].is_null());
    assert!(report["compilation_unavailable"]
        .as_str()
        .unwrap()
        .contains("space"));
    assert!(fs::read_to_string(dir.join("index.html"))?.contains("compilation_unavailable"));
    Ok(())
}

#[test]
fn preflight_reserves_entries_only_for_originals_and_required_reports() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    f.add("gate", "source.mp4", 1., 3.)?;
    let mut state = ample();
    Arc::get_mut(&mut state.control).unwrap().available = Some(|_, file, files| {
        if files >= 3 {
            let fragment = nix::sys::statvfs::fstatvfs(file).unwrap().fragment_size();
            kestrel_wall::RECORDING_RESERVE_BYTES
                + (16 << 20)
                + 3 * (fragment + 512)
                + b"placeholder".len() as u64
        } else {
            u64::MAX
        }
    });
    let Status::Complete(dir) = f.spec(true).save(&state).unwrap() else {
        anyhow::bail!("Originals and reports should fit")
    };
    assert_eq!(fs::read(dir.join("000001.mp4"))?, b"placeholder");
    assert!(dir.join("manifest.json").is_file());
    assert!(dir.join("index.html").is_file());
    assert!(!dir.join("incident.mp4").exists());
    Ok(())
}

#[test]
fn publication_respects_late_changes_to_each_incident_file_and_its_folder() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    let f = Fixture::new()?;
    sample(&f.media.join("source.mp4"), "h264", "ball", 10)?;
    f.add("gate", "source.mp4", 1., 3.)?;
    let source = fs::read(f.media.join("source.mp4"))?;
    for case in [
        "000001.mp4",
        "manifest.json",
        "index.html",
        "incident.mp4",
        "folder",
        "cancel",
        "retry",
    ] {
        let mut spec = f.spec(true);
        spec.destination = f.output.join(case);
        fs::create_dir(&spec.destination)?;
        fs::set_permissions(&spec.destination, fs::Permissions::from_mode(0o700))?;
        let mut state = ample();
        Arc::get_mut(&mut state.control).unwrap().available = Some(|control, dir, files| {
            if files != 0 {
                return u64::MAX;
            }
            let stage = fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).unwrap();
            assert!(stage.join("index.html").is_file());
            let parent = stage.parent().unwrap();
            match parent.file_name().unwrap().to_str().unwrap() {
                "cancel" => control.cancelled.store(true, Ordering::Relaxed),
                "folder" => {
                    fs::rename(&stage, parent.join("moved")).unwrap();
                    fs::create_dir(&stage).unwrap();
                    fs::write(stage.join("other"), b"untouched").unwrap();
                }
                "retry" => {
                    if stage.join("incident.mp4").is_file() {
                        return 0;
                    }
                }
                file => {
                    assert!(stage.join(file).is_file());
                    fs::write(stage.join(file), b"edited").unwrap();
                }
            }
            u64::MAX
        });
        let outcome = spec.save(&state);
        assert_eq!(fs::read(f.media.join("source.mp4"))?, source);
        if case == "cancel" {
            assert_eq!(outcome, Err(CANCELLED));
            assert_eq!(fs::read_dir(&spec.destination)?.count(), 0);
        } else if case == "retry" {
            let Ok(Status::Complete(path)) = outcome else {
                anyhow::bail!("Retry failed")
            };
            assert_eq!(fs::read(path.join("000001.mp4"))?, source);
            assert!(path.join("index.html").is_file() && path.join("manifest.json").is_file());
            assert!(!path.join("incident.mp4").exists());
        } else {
            let Ok(Status::CleanupFailed(Some(path))) = outcome else {
                anyhow::bail!("Unexpected publication for {case}")
            };
            if case == "folder" {
                assert_eq!(path, spec.destination.join("moved"));
                assert_eq!(fs::read_dir(&path)?.count(), 0);
                let substitute = fs::read_dir(&spec.destination)?
                    .flatten()
                    .find(|e| e.path() != path)
                    .unwrap();
                assert_eq!(fs::read(substitute.path().join("other"))?, b"untouched");
            } else {
                assert!(path
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .ends_with(".partial"));
                assert_eq!(fs::read_dir(&path)?.count(), 1);
                assert_eq!(fs::read(path.join(case))?, b"edited");
            }
        }
    }
    Ok(())
}

#[test]
fn report_creation_retries_only_capacity_errors_without_the_movie() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    sample(&f.media.join("source.mp4"), "h264", "ball", 10)?;
    f.add("gate", "source.mp4", 1., 3.)?;
    for (file, error) in [
        ("index.html", Errno::EACCES),
        ("manifest.json", Errno::EEXIST),
        ("index.html", Errno::ENOSPC),
        ("manifest.json", Errno::EDQUOT),
        ("incident.mp4", Errno::ENOSPC),
    ] {
        let mut spec = f.spec(true);
        let dir = tempfile::tempdir_in(&f.output)?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        spec.destination = dir.path().to_owned();
        spec.fail_create = Some((file, error));
        let outcome = spec.save(&ample());
        if !matches!(error, Errno::ENOSPC | Errno::EDQUOT) {
            assert_eq!(outcome, Err(WRITE));
            assert_eq!(fs::read_dir(dir.path())?.count(), 0);
            continue;
        }
        let Status::Complete(saved) = outcome.unwrap() else {
            anyhow::bail!("The required files should still fit")
        };
        assert_eq!(
            fs::read(saved.join("000001.mp4"))?,
            fs::read(f.media.join("source.mp4"))?
        );
        assert!(!saved.join("incident.mp4").exists());
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(saved.join("manifest.json"))?)?;
        assert!(manifest["compilation"].is_null());
        assert!(manifest["compilation_unavailable"]
            .as_str()
            .unwrap()
            .contains("space"));
        assert!(fs::read_to_string(saved.join("index.html"))?.contains("compilation_unavailable"));
    }
    Ok(())
}

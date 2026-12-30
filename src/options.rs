//! Parse options before touching the desktop, archive, output directory or network.
use anyhow::{bail, ensure, Result};
use std::{ffi::OsString, path::PathBuf};

#[derive(Clone, Copy, PartialEq)]
pub enum Program {
    Viewer,
    Recorder,
}

pub struct Options {
    pub path: PathBuf,
    pub samples: bool,
    pub setup: bool,
    pub check_store: bool,
    pub import_device: Option<(String, PathBuf)>,
}

impl Program {
    pub fn options(self) -> Result<Option<Options>> {
        let options = self.parse(std::env::args_os().skip(1))?;
        if options.is_none() {
            println!("{}", match self {
                Self::Viewer => "Usage: kestrel [CONFIG] [--sample | --setup | --import-device ID FILE]\n\n  --setup                    Set up cameras or edit an existing camera list\n  --sample                   Loop archived clips without opening camera connections\n  --import-device ID FILE    Save an offline device survey from private JSON and exit\n  --import-device=ID FILE    Use this form for IDs starting with --",
                Self::Recorder => "Usage: kestrel-record [--check-store] [CONFIG]\n\n  --check-store    Verify an existing store without writing or opening cameras\n  Set store in CONFIG before recording. Ctrl+C finalizes active segments.\n  KESTREL_LIMIT_GIB sets the recording budget (default 30).",
            });
            println!("\nDefault config: ~/.config/kestrel/cameras.toml");
        }
        Ok(options)
    }

    fn parse(self, mut args: impl Iterator<Item = OsString>) -> Result<Option<Options>> {
        let mut samples = false;
        let mut setup = false;
        let mut check_store = false;
        let mut path = None;
        let mut import_device = None;
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--help" | "-h") => return Ok(None),
                Some("--sample") if self == Self::Viewer => samples = true,
                Some("--setup") if self == Self::Viewer => setup = true,
                Some(flag)
                    if self == Self::Viewer
                        && (flag == "--import-device" || flag.starts_with("--import-device=")) =>
                {
                    let usage = "Use --import-device ID FILE once. See --help.";
                    ensure!(import_device.is_none(), usage);
                    let id = if let Some(id) = flag.strip_prefix("--import-device=") {
                        id.to_owned()
                    } else {
                        let Some(id) = args.next().and_then(|arg| arg.into_string().ok()) else {
                            bail!(usage)
                        };
                        ensure!(!id.starts_with("--") && id != "-h", usage);
                        id
                    };
                    let Some(file) = args.next() else {
                        bail!(usage)
                    };
                    ensure!(
                        !id.is_empty()
                            && !file.is_empty()
                            && !file.as_encoded_bytes().starts_with(b"-"),
                        usage
                    );
                    import_device = Some((id, PathBuf::from(file)));
                }
                Some("--check-store") if self == Self::Recorder => check_store = true,
                _ if arg.as_encoded_bytes().starts_with(b"-") => {
                    bail!("Unknown option. See --help.")
                }
                _ => {
                    ensure!(path.is_none(), "Use one configuration path. See --help.");
                    path = Some(PathBuf::from(arg));
                }
            }
        }
        ensure!(
            !samples || import_device.is_none(),
            "Import surveys separately from sample playback"
        );
        ensure!(
            !setup || (!samples && import_device.is_none()),
            "Run camera setup separately from playback or device import"
        );
        Ok(Some(Options {
            samples,
            setup,
            check_store,
            import_device,
            path: path.unwrap_or_else(|| glib::user_config_dir().join("kestrel/cameras.toml")),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offline_import_never_falls_through_to_a_camera_mode() {
        let parse = |program: Program, line: &str| {
            program.parse(line.split_whitespace().map(OsString::from))
        };
        for invalid in [
            "--import-device",
            "--import-device gate",
            "--import-device gate --sample",
            "--import-device --sample survey",
            "--sample --import-device gate survey",
            "--import-device gate survey --sample",
            "--import-device gate survey --import-device gate other",
            "--import-device= survey",
            "--import-device=--gate",
            "--import-device=--gate --sample",
            "--import-device=--gate survey --setup",
            "--import-device=--gate survey --import-device gate other",
            "--import-device -h survey",
        ] {
            assert!(parse(Program::Viewer, invalid).is_err());
        }
        let line = "config --import-device gate survey";
        assert!(parse(Program::Recorder, line).is_err());
        let opts = parse(Program::Viewer, line).unwrap().unwrap();
        assert_eq!(opts.import_device, Some(("gate".into(), "survey".into())));
        assert_eq!(opts.path, PathBuf::from("config"));
        let line = "--import-device=--gate survey";
        assert!(parse(Program::Recorder, line).is_err());
        let opts = parse(Program::Viewer, line).unwrap().unwrap();
        assert_eq!(opts.import_device, Some(("--gate".into(), "survey".into())));
    }
    #[test]
    fn setup_is_viewer_only_and_never_mixed_with_another_action() {
        let parse = |program: Program, line: &str| {
            program.parse(line.split_whitespace().map(OsString::from))
        };
        assert!(parse(Program::Recorder, "--setup").is_err());
        assert!(parse(Program::Viewer, "--setup --sample").is_err());
        assert!(parse(Program::Viewer, "--import-device a b --setup").is_err());
        let options = parse(Program::Viewer, "test.toml --setup")
            .unwrap()
            .unwrap();
        assert!(options.setup && !options.samples);
        assert_eq!(options.path, PathBuf::from("test.toml"));
    }

    #[test]
    fn a_typo_must_not_start_live_cameras() {
        for program in [Program::Viewer, Program::Recorder] {
            assert!(program.parse(["--samples".into()].into_iter()).is_err());
            assert!(program
                .parse(["--help".into()].into_iter())
                .unwrap()
                .is_none());
            assert!(program
                .parse(["one".into(), "two".into()].into_iter())
                .is_err());
        }
        assert!(Program::Recorder
            .parse(["--sample".into()].into_iter())
            .is_err());
        assert!(Program::Viewer
            .parse(["--check-store".into()].into_iter())
            .is_err());
        assert!(
            Program::Recorder
                .parse(["--check-store".into()].into_iter())
                .unwrap()
                .unwrap()
                .check_store
        );
        assert!(
            Program::Viewer
                .parse(["--sample".into()].into_iter())
                .unwrap()
                .unwrap()
                .samples
        );
    }
}

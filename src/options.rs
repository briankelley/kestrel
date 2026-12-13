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
    pub check_store: bool,
}

impl Program {
    pub fn options(self) -> Result<Option<Options>> {
        let options = self.parse(std::env::args_os().skip(1))?;
        if options.is_none() {
            println!("{}", match self {
                Self::Viewer => "Usage: kestrel [--sample] [CONFIG]\n\n  --sample    Loop archived clips without opening camera connections",
                Self::Recorder => "Usage: kestrel-record [--check-store] [CONFIG]\n\n  --check-store    Verify an existing store without writing or opening cameras\n  Set store in CONFIG before recording. Ctrl+C finalizes active segments.\n  KESTREL_LIMIT_GIB sets the recording budget (default 30).",
            });
            println!("\nDefault config: ~/.config/kestrel/cameras.toml");
        }
        Ok(options)
    }

    fn parse(self, args: impl Iterator<Item = OsString>) -> Result<Option<Options>> {
        let mut samples = false;
        let mut check_store = false;
        let mut path = None;
        for arg in args {
            match arg.to_str() {
                Some("--help" | "-h") => return Ok(None),
                Some("--sample") if self == Self::Viewer => samples = true,
                Some("--check-store") if self == Self::Recorder => check_store = true,
                Some(s) if s.starts_with('-') => bail!("Unknown option. See --help."),
                _ => {
                    ensure!(path.is_none(), "Use one configuration path. See --help.");
                    path = Some(PathBuf::from(arg));
                }
            }
        }
        Ok(Some(Options {
            samples,
            check_store,
            path: path.unwrap_or_else(|| glib::user_config_dir().join("kestrel/cameras.toml")),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

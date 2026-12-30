//! A camera either inherits the original store policy or overrides it as a
//! unit. A global motion expiry must never silently enable continuous expiry.
use super::Config;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RecordingMode {
    Motion,
    Continuous,
}

pub const DEFAULT_PRE: u8 = 5;
pub const DEFAULT_POST: u16 = 10;
pub const MAX_PRE: u8 = 30;
pub const MAX_POST: u16 = 300;

fn default_pre() -> u8 {
    DEFAULT_PRE
}

fn default_post() -> u16 {
    DEFAULT_POST
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RecordingPolicy {
    pub mode: RecordingMode,
    pub retention_hours: Option<u32>,
    #[serde(default = "default_pre")]
    pub pre_trigger_seconds: u8,
    #[serde(default = "default_post")]
    pub post_trigger_seconds: u16,
}

impl RecordingPolicy {
    pub fn validate(self) -> Result<()> {
        ensure!(
            self.retention_hours.is_none_or(|h| (1..=8760).contains(&h)),
            "Camera retention must be between 1 and 8760 hours."
        );
        ensure!(
            self.pre_trigger_seconds <= MAX_PRE && self.post_trigger_seconds <= MAX_POST,
            "Use up to {MAX_PRE} seconds before motion and {MAX_POST} seconds after."
        );
        Ok(())
    }

    pub fn motion(self) -> bool {
        self.mode == RecordingMode::Motion
    }
}

impl Config {
    pub fn recording_default(&self) -> RecordingPolicy {
        RecordingPolicy {
            mode: if self.motion_only {
                RecordingMode::Motion
            } else {
                RecordingMode::Continuous
            },
            retention_hours: self.retention_hours.filter(|_| self.motion_only),
            pre_trigger_seconds: DEFAULT_PRE,
            post_trigger_seconds: DEFAULT_POST,
        }
    }

    pub fn policy(&self, camera: &str) -> RecordingPolicy {
        self.recording
            .get(camera)
            .copied()
            .unwrap_or_else(|| self.recording_default())
    }

    pub fn is_motion(&self, camera: &str) -> bool {
        self.policy(camera).motion()
    }

    pub fn any_motion(&self) -> bool {
        self.camera.iter().any(|c| self.is_motion(&c.id))
    }

    pub fn any_continuous(&self) -> bool {
        self.camera.iter().any(|c| !self.is_motion(&c.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../../cameras.example.toml");

    #[test]
    fn overrides_apply_to_one_id_and_never_inherit_deletion() -> Result<()> {
        let cfg = Config::parse(&format!(
            "motion_only=true\nretention_hours=72\n{EXAMPLE}\n[recording.gate]\nmode='continuous'"
        ))?;
        assert!(cfg.any_motion() && cfg.any_continuous());
        assert_eq!(cfg.policy("gate").retention_hours, None);
        assert_eq!(cfg.policy("garage").retention_hours, Some(72));
        assert!(cfg.is_motion("garage"));
        let cfg = Config::parse(&format!("{EXAMPLE}\n[recording.garage]\nmode='motion'\nretention_hours=1\npre_trigger_seconds=0\npost_trigger_seconds=300"))?;
        assert!(cfg.any_motion() && cfg.any_continuous());
        assert_eq!(cfg.policy("gate"), cfg.recording_default());
        assert_eq!(cfg.policy("garage").pre_trigger_seconds, 0);
        assert_eq!(cfg.policy("garage").post_trigger_seconds, MAX_POST);
        assert_eq!(cfg.policy("garage").retention_hours, Some(1));
        Ok(())
    }

    #[test]
    fn invalid_policy_or_unrecognized_camera_cannot_start_recording() {
        for field in [
            "retention_hours=0",
            "retention_hours=8761",
            "pre_trigger_seconds=31",
            "post_trigger_seconds=-1",
            "post_trigger_seconds=301",
            "post_seconds=5",
        ] {
            assert!(
                Config::parse(&format!(
                    "{EXAMPLE}\n[recording.gate]\nmode='motion'\n{field}"
                ))
                .is_err(),
                "{field}"
            );
        }
        for (id, mode) in [("unknown", "continuous"), ("gate", "missing")] {
            assert!(Config::parse(&format!("{EXAMPLE}\n[recording.{id}]\nmode='{mode}'")).is_err());
        }
    }
}

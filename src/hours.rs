//! Local wall-clock minutes shared by alert and detection schedules.
//! A repeated civil time selects the same profile in both occurrences.

pub const DAY: u16 = 24 * 60;

pub fn time(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

pub fn minute(text: &str) -> Option<u16> {
    let (hh, mm) = text.split_once(':')?;
    if hh.len() != 2 || mm.len() != 2 || !hh.bytes().chain(mm.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let h = hh.parse::<u16>().ok()?;
    let m = mm.parse::<u16>().ok()?;
    (h < 24 && m < 60).then_some(h * 60 + m)
}

pub fn includes(start: u16, end: u16, at: u16) -> bool {
    if start >= DAY || end >= DAY || at >= DAY {
        return false;
    }
    if start <= end {
        (start..end).contains(&at)
    } else {
        at >= start || at < end
    }
}

pub fn local_minute() -> Option<u16> {
    let now = glib::DateTime::now_local().ok()?;
    Some((now.hour() * 60 + now.minute()) as u16)
}

/// Monday 00:00 is zero. Both occurrences of a repeated minute use the
/// same rule. Build this from one clock read even at a midnight boundary.
pub fn week_minute(at: &glib::DateTime) -> u16 {
    (at.day_of_week() - 1) as u16 * DAY + (at.hour() * 60 + at.minute()) as u16
}

pub fn local_week_minute() -> Option<u16> {
    Some(week_minute(&glib::DateTime::now_local().ok()?))
}

pub(crate) mod clock {
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(time: &u16, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&super::time(*time))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u16, D::Error> {
        super::minute(&String::deserialize(deserializer)?)
            .ok_or_else(|| D::Error::custom("Expected a local time in HH:MM"))
    }
}

//! When the daemon may start a build: `build_hours` and `on_battery`. Only
//! its own building is held; a build that runs is never stopped, and
//! commands run by hand don't ask here.

use crate::config::Config;
use crate::state::State;
use crate::util;
use anyhow::Result;
use std::path::Path;

/// `build_hours`: a window of the day, in minutes after local midnight.
#[derive(Debug, Clone, PartialEq)]
pub struct Hours {
    pub start: u32,
    pub end: u32,
}

impl Hours {
    /// `HH:MM-HH:MM`, 24-hour. The end may be before the start: the window
    /// then runs past midnight.
    pub fn parse(text: &str) -> Result<Hours> {
        let bad = |why: &str| anyhow::anyhow!("{text:?} isn't a time window: {why} (HH:MM-HH:MM, 24-hour, such as 22:00-07:00)");
        let minute = |t: &str| -> Option<u32> {
            let (h, m) = t.split_once(':')?;
            if h.len() != 2 || m.len() != 2 || !t.bytes().all(|b| b.is_ascii_digit() || b == b':') {
                return None;
            }
            let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
            (h < 24 && m < 60).then_some(h * 60 + m)
        };
        let (from, to) = text.split_once('-').ok_or_else(|| bad("it needs a start and an end"))?;
        let start = minute(from).ok_or_else(|| bad("the start must be a time from 00:00 to 23:59"))?;
        let end = minute(to).ok_or_else(|| bad("the end must be a time from 00:00 to 23:59"))?;
        if start == end {
            return Err(bad("the start and the end are the same"));
        }
        Ok(Hours { start, end })
    }

    /// Is this minute of the day inside? The start is, the end isn't.
    pub fn contains(&self, minute: u32) -> bool {
        if self.start < self.end {
            self.start <= minute && minute < self.end
        } else {
            minute >= self.start || minute < self.end
        }
    }

    /// For `buildbot status`, outside the window.
    pub fn starts(&self) -> String {
        format!("builds start at {:02}:{:02}", self.start / 60, self.start % 60)
    }
}

/// Does the machine run on battery? `root` is /sys/class/power_supply. It
/// does when it has a battery of its own and a charger (type Mains, or USB
/// with an `online` file) and no charger is online. One without either (a
/// desktop, a server) never does.
pub fn on_battery(root: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(root) else { return false };
    let read = |dir: &Path, file: &str| std::fs::read_to_string(dir.join(file)).ok().map(|s| s.trim().to_string());
    let (mut battery, mut chargers, mut online) = (false, 0, 0);
    for dir in rd.filter_map(|e| e.ok()).map(|e| e.path()) {
        let kind = read(&dir, "type").unwrap_or_default();
        let on = read(&dir, "online");
        if kind == "Battery" {
            // A mouse's or a headset's battery (scope Device) isn't the machine's.
            battery |= read(&dir, "scope").as_deref() != Some("Device");
        } else if kind == "Mains" || (kind.starts_with("USB") && on.is_some()) {
            chargers += 1;
            if on.as_deref() == Some("1") {
                online += 1;
            }
        }
    }
    battery && chargers > 0 && online == 0
}

/// Why no build may start, battery first; None: one may.
pub fn why(hours: Option<&Hours>, minute: u32, on_battery: bool) -> Option<String> {
    let mut why = vec![];
    if on_battery {
        why.push("on battery".to_string());
    }
    if let Some(h) = hours.filter(|h| !h.contains(minute)) {
        why.push(h.starts());
    }
    (!why.is_empty()).then(|| why.join(" · "))
}

/// Why the daemon may not start a build this moment; None: it may.
pub fn held(cfg: &Config) -> Option<String> {
    let hours = cfg.hours();
    let wait = cfg.on_battery == "wait";
    if hours.is_none() && !wait {
        return None;
    }
    why(hours.as_ref(), util::local_minute(util::now()), wait && on_battery(Path::new("/sys/class/power_supply")))
}

/// The daemon, before it starts a build: is it held? Says so, and
/// remembers it for `buildbot status` and for waking when it may start.
pub fn hold(cfg: &Config, state: &mut State, what: &str) -> bool {
    let Some(why) = held(cfg) else { return false };
    println!("{what}: not started, {why}");
    state.builds_held = true;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_hours_are_read_strictly() {
        assert_eq!(Hours::parse("22:00-07:00").unwrap(), Hours { start: 22 * 60, end: 7 * 60 });
        assert_eq!(Hours::parse("09:00-17:30").unwrap(), Hours { start: 9 * 60, end: 17 * 60 + 30 });
        assert_eq!(Hours::parse("00:00-23:59").unwrap(), Hours { start: 0, end: 23 * 60 + 59 });
        for text in ["", "22:00", "22:00-", "-07:00", "22-07", "9:00-17:00", "24:00-07:00", "22:60-07:00", "22:00-07:0", "22:00 - 07:00", "+2:00-07:00", "22:00-07:00-08:00", "10pm-7am", "22:00-22:00"] {
            let e = Hours::parse(text).unwrap_err().to_string();
            assert!(e.starts_with(&format!("{text:?} isn't a time window")), "{e}");
        }
    }

    #[test]
    fn the_window_takes_its_start_and_not_its_end() {
        let at = |h: u32, m: u32| h * 60 + m;
        let night = Hours::parse("22:00-07:00").unwrap();
        assert!(!night.contains(at(21, 59)) && night.contains(at(22, 0)) && night.contains(at(23, 59)));
        assert!(night.contains(at(0, 0)) && night.contains(at(6, 59)) && !night.contains(at(7, 0)) && !night.contains(at(12, 0)));
        let day = Hours::parse("09:00-17:00").unwrap();
        assert!(!day.contains(at(8, 59)) && day.contains(at(9, 0)) && day.contains(at(16, 59)));
        assert!(!day.contains(at(17, 0)) && !day.contains(at(0, 0)) && !day.contains(at(23, 59)));
        let to_midnight = Hours::parse("20:00-00:00").unwrap();
        assert!(to_midnight.contains(at(23, 59)) && !to_midnight.contains(at(0, 0)) && !to_midnight.contains(at(19, 59)));
    }

    #[test]
    fn status_is_told_why_builds_wait() {
        let night = Hours::parse("22:00-07:00").unwrap();
        assert_eq!(night.starts(), "builds start at 22:00");
        assert_eq!(Hours::parse("09:05-17:00").unwrap().starts(), "builds start at 09:05");
        assert_eq!(why(Some(&night), 12 * 60, false).as_deref(), Some("builds start at 22:00"));
        assert_eq!(why(Some(&night), 12 * 60, true).as_deref(), Some("on battery · builds start at 22:00"));
        assert_eq!(why(Some(&night), 23 * 60, true).as_deref(), Some("on battery"));
        assert_eq!(why(None, 12 * 60, true).as_deref(), Some("on battery"));
        assert_eq!(why(Some(&night), 23 * 60, false), None);
        assert_eq!(why(None, 12 * 60, false), None);
        // Neither setting: nothing is asked of the clock or the machine.
        assert_eq!(held(&Config::default()), None);
    }

    #[test]
    fn on_battery_is_a_battery_and_no_charger_online() {
        let root = std::env::temp_dir().join(format!("buildbot-power-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let supply = |name: &str, files: &[(&str, &str)]| {
            std::fs::create_dir_all(root.join(name)).unwrap();
            for (f, text) in files {
                std::fs::write(root.join(name).join(f), format!("{text}\n")).unwrap();
            }
        };
        let clear = || {
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
        };
        // No supplies at all (a desktop, a server), or no such directory.
        assert!(!on_battery(&root));
        clear();
        assert!(!on_battery(&root));
        // Mains online.
        supply("BAT0", &[("type", "Battery"), ("scope", "System")]);
        supply("AC", &[("type", "Mains"), ("online", "1")]);
        assert!(!on_battery(&root));
        // Mains offline.
        supply("AC", &[("type", "Mains"), ("online", "0")]);
        assert!(on_battery(&root));
        // Two chargers, one online.
        supply("ucsi-source-psy-1", &[("type", "USB"), ("online", "1")]);
        assert!(!on_battery(&root));
        supply("ucsi-source-psy-1", &[("type", "USB"), ("online", "0")]);
        assert!(on_battery(&root));
        // A USB supply without `online` isn't a charger.
        clear();
        supply("BAT0", &[("type", "Battery")]);
        supply("usb", &[("type", "USB")]);
        assert!(!on_battery(&root));
        // A battery only: nothing says where the power comes from.
        clear();
        supply("BAT0", &[("type", "Battery")]);
        assert!(!on_battery(&root));
        // A desktop whose USB-C port charges nothing, with a mouse's battery.
        clear();
        supply("ucsi-source-psy-1", &[("type", "USB"), ("online", "0")]);
        assert!(!on_battery(&root));
        supply("hidpp_battery_0", &[("type", "Battery"), ("scope", "Device")]);
        assert!(!on_battery(&root));
        std::fs::remove_dir_all(&root).unwrap();
    }
}

//! Time zones. Two calendars meet in the hub: its own, for the day a person
//! means by "today", the 09:00 digest and the times in alerts; and each node's
//! billing zone, the provider's calendar, on which an allowance resets and a
//! plan falls due.
//!
//! A zone is an IANA name resolved against the host's zoneinfo, which the
//! Docker image ships and Debian and Ubuntu install by default. Embedding the
//! database instead measured 1.9 MB of a 6.6 MB binary, against 24 KB for
//! reading it; and a host's tzdata updates reach the hub at its next start
//! rather than its next release. The empty name, the default, stands for the
//! zone the process was started in (`TZ`, else `/etc/localtime`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

use chrono::{
    DateTime, Duration, FixedOffset, Local, NaiveDate, NaiveDateTime, Offset, TimeZone, Timelike, Utc,
};

#[derive(Clone, Debug)]
pub enum Zone {
    /// The process's own zone.
    System,
    Named(Arc<Named>),
}

#[derive(Debug)]
pub struct Named {
    pub name: String,
    rules: tz::TimeZone,
}

impl PartialEq for Zone {
    fn eq(&self, other: &Zone) -> bool {
        match (self, other) {
            (Zone::System, Zone::System) => true,
            (Zone::Named(a), Zone::Named(b)) => a.name == b.name,
            _ => false,
        }
    }
}

/// Zones read so far. A name is read from disk once per process; a zone the
/// host's tzdata later changes takes effect at the next start.
static LOADED: LazyLock<Mutex<HashMap<String, Arc<Named>>>> = LazyLock::new(Default::default);

fn zoneinfo() -> PathBuf {
    std::env::var_os("TZDIR").map_or_else(|| PathBuf::from("/usr/share/zoneinfo"), PathBuf::from)
}

/// An IANA name's shape: slash-separated words of letters, digits, `_`, `+`
/// and `-`. Checked before the name becomes a path, so that `..` or an
/// absolute path cannot reach outside the zoneinfo directory.
fn well_formed(name: &str) -> bool {
    name.len() <= 64
        && name.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b))
        })
}

impl Zone {
    /// The zone a stored name denotes, or `None` for a name the host's
    /// zoneinfo does not hold. Names are matched exactly, as IANA spells them.
    pub fn parse(name: &str) -> Option<Zone> {
        if name.is_empty() {
            return Some(Zone::System);
        }
        if !well_formed(name) {
            return None;
        }
        let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(zone) = loaded.get(name) {
            return Some(Zone::Named(zone.clone()));
        }
        let rules = tz::TimeZone::from_tz_data(&std::fs::read(zoneinfo().join(name)).ok()?).ok()?;
        let zone = Arc::new(Named { name: name.to_owned(), rules });
        loaded.insert(name.to_owned(), zone.clone());
        Some(Zone::Named(zone))
    }

    /// Why a name cannot be resolved where the reason is the host rather than
    /// the name: no zoneinfo at all.
    pub fn missing_database() -> bool {
        !zoneinfo().join("UTC").exists()
    }

    /// The hub's zone from its stored setting. A name refused on the way in
    /// cannot be stored, but one whose file a tzdata update removed can: it
    /// falls back to the process's zone rather than stopping every date.
    pub fn hub(setting: Option<&str>) -> Zone {
        setting.and_then(Zone::parse).unwrap_or(Zone::System)
    }

    /// A node's billing zone: its own when set, the hub's otherwise.
    pub fn billing(name: &str, hub: &Zone) -> Zone {
        if name.is_empty() {
            hub.clone()
        } else {
            Zone::parse(name).unwrap_or_else(|| hub.clone())
        }
    }

    pub fn offset(&self, at: DateTime<Utc>) -> FixedOffset {
        match self {
            Zone::System => at.with_timezone(&Local).offset().fix(),
            Zone::Named(zone) => {
                let seconds = zone.rules.find_local_time_type(at.timestamp()).map_or(0, |t| t.ut_offset());
                FixedOffset::east_opt(seconds).unwrap_or(FixedOffset::east_opt(0).expect("zero is an offset"))
            }
        }
    }

    pub fn local(&self, at: DateTime<Utc>) -> DateTime<FixedOffset> {
        at.with_timezone(&self.offset(at))
    }

    pub fn date(&self, at: DateTime<Utc>) -> NaiveDate {
        self.local(at).date_naive()
    }

    /// The earliest instant at which the wall clock here reads `wall`, if any.
    fn exact(&self, wall: NaiveDateTime) -> Option<DateTime<Utc>> {
        match self {
            Zone::System => Local.from_local_datetime(&wall).earliest().map(|t| t.with_timezone(&Utc)),
            Zone::Named(_) => {
                // Every offset in force within a day either side, tried in turn:
                // `wall` less one of them is an instant here only if that instant
                // has that offset.
                let naive = wall.and_utc();
                let mut offsets: Vec<i32> = [-1, 0, 1]
                    .iter()
                    .map(|d| self.offset(naive + Duration::days(*d)).local_minus_utc())
                    .collect();
                offsets.sort_unstable_by(|a, b| b.cmp(a));
                offsets.dedup();
                offsets
                    .into_iter()
                    .map(|o| naive - Duration::seconds(i64::from(o)))
                    .find(|t| self.offset(*t).local_minus_utc() == (naive - *t).num_seconds() as i32)
            }
        }
    }

    /// The first instant whose wall time here is `wall` or later: the earlier
    /// of the two in an hour repeated as daylight saving ends, the end of the
    /// hour skipped as it begins.
    pub fn instant(&self, wall: NaiveDateTime) -> DateTime<Utc> {
        // Real gaps start and end on whole minutes, so the first minute that
        // exists after `wall` is the gap's end. A day bounds the search: no
        // zone has skipped more.
        let minute = wall.with_second(0).unwrap_or(wall);
        self.exact(wall)
            .or_else(|| (1..=24 * 60).find_map(|m| self.exact(minute + Duration::minutes(m))))
            .unwrap_or_else(|| wall.and_utc())
    }

    /// The zones the host's tzdata lists, for the panel to offer: `zone1970.tab`
    /// (one per region since 1970, under current names), else `zone.tab`, with
    /// UTC first. Offered from here rather than the browser's list, which in
    /// Chrome holds ICU's names (Asia/Calcutta, not Asia/Kolkata), so a search
    /// for the current name finds nothing.
    pub fn names() -> Vec<String> {
        let dir = zoneinfo();
        let table = std::fs::read_to_string(dir.join("zone1970.tab"))
            .or_else(|_| std::fs::read_to_string(dir.join("zone.tab")))
            .unwrap_or_default();
        let mut names: Vec<String> = table
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.split('\t').nth(2))
            .filter(|name| well_formed(name))
            .map(str::to_owned)
            .collect();
        names.sort_unstable();
        names.dedup();
        if dir.join("UTC").is_file() {
            names.insert(0, "UTC".into());
        }
        names
    }

    /// The zone's name and current offset, as `Asia/Shanghai (UTC+08:00)`;
    /// the process's zone is labelled as such.
    pub fn describe(&self) -> String {
        let offset = utc_offset(self.offset(Utc::now()).local_minus_utc());
        match self {
            Zone::Named(zone) => format!("{} ({offset})", zone.name),
            Zone::System => match Zone::system_name() {
                name if name.is_empty() => format!("the system zone ({offset})"),
                name => format!("the system zone, {name} ({offset})"),
            },
        }
    }

    /// The IANA name of the process's zone where it can be told: `TZ`, else
    /// the zoneinfo file `/etc/localtime` links to, else `/etc/timezone`.
    /// Empty when none says, which is shown as an offset instead.
    pub fn system_name() -> String {
        let tz = std::env::var("TZ").unwrap_or_default();
        let tz = tz.trim_start_matches(':');
        if !tz.is_empty() {
            return tz.rsplit_once("zoneinfo/").map_or(tz, |(_, name)| name).to_owned();
        }
        std::fs::read_link("/etc/localtime")
            .ok()
            .and_then(|p| p.to_str()?.rsplit_once("zoneinfo/").map(|(_, name)| name.to_owned()))
            .or_else(|| std::fs::read_to_string("/etc/timezone").ok().map(|s| s.trim().to_owned()))
            .unwrap_or_default()
    }
}

/// An offset in seconds as `UTC+05:45`.
pub fn utc_offset(seconds: i32) -> String {
    let sign = if seconds < 0 { '-' } else { '+' };
    let m = seconds.unsigned_abs() / 60;
    format!("UTC{sign}{:02}:{:02}", m / 60, m % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wall(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    #[test]
    fn names_resolve_exactly_and_empty_is_the_process_zone() {
        assert_eq!(Zone::parse(""), Some(Zone::System));
        assert!(matches!(Zone::parse("Asia/Shanghai"), Some(Zone::Named(z)) if z.name == "Asia/Shanghai"));
        for refused in [
            "asia/shanghai",
            "UTC+8",
            "CST-8",
            "../zoneinfo/UTC",
            "/etc/localtime",
            "Asia//Shanghai",
            "zone.tab",
        ] {
            assert_eq!(Zone::parse(refused), None, "{refused}");
        }
        let la = Zone::parse("America/Los_Angeles").unwrap();
        assert_eq!(Zone::billing("", &la), la, "an unset billing zone follows the hub");
        assert_eq!(Zone::billing("Nowhere/Gone", &la), la);
        assert_eq!(Zone::hub(Some("Nowhere/Gone")), Zone::System);
        let names = Zone::names();
        assert_eq!(names[0], "UTC");
        assert!(
            names.iter().any(|n| n == "Asia/Kolkata") && !names.iter().any(|n| n == "Asia/Calcutta"),
            "current names"
        );
        assert!(names.iter().all(|n| Zone::parse(n).is_some()), "every name offered is accepted");
        assert_eq!(utc_offset(5 * 3_600 + 45 * 60), "UTC+05:45");
        assert_eq!(utc_offset(-(3 * 3_600 + 30 * 60)), "UTC-03:30");
    }

    /// Los Angeles skips 02:00-03:00 on 2026-03-08 and repeats 01:00-02:00 on
    /// 2026-11-01. Sydney, east of UTC, repeats 02:00-03:00 on 2026-04-05 and
    /// skips it on 2026-10-04. The April change falls at 16:00 UTC the day
    /// before, so that midnight, read as UTC, lies past it and resolves only
    /// with the offset sampled a day earlier.
    #[test]
    fn a_wall_time_resolves_across_daylight_saving() {
        let la = Zone::parse("America/Los_Angeles").unwrap();
        let utc = |s: &str| wall(s).and_utc();
        assert_eq!(la.instant(wall("2026-03-08 02:30:17")), utc("2026-03-08 10:00:00"), "the end of the gap");
        assert_eq!(la.instant(wall("2026-11-01 01:30:00")), utc("2026-11-01 08:30:00"), "the earlier of two");
        assert_eq!(la.instant(wall("2026-11-01 02:30:00")), utc("2026-11-01 10:30:00"), "after the repeat");
        assert_eq!(la.instant(wall("2026-07-01 00:00:00")), utc("2026-07-01 07:00:00"));
        assert_eq!(la.date(utc("2026-07-01 06:59:59")).to_string(), "2026-06-30");
        // Past the file's last transition, the rule in its footer applies.
        assert_eq!(la.instant(wall("2090-07-01 00:00:00")), utc("2090-07-01 07:00:00"));
        let sydney = Zone::parse("Australia/Sydney").unwrap();
        assert_eq!(
            sydney.instant(wall("2026-04-05 00:00:00")),
            utc("2026-04-04 13:00:00"),
            "before the change"
        );
        assert_eq!(
            sydney.instant(wall("2026-04-05 02:30:00")),
            utc("2026-04-04 15:30:00"),
            "the earlier of two"
        );
        assert_eq!(
            sydney.instant(wall("2026-10-04 02:30:00")),
            utc("2026-10-03 16:00:00"),
            "the end of the gap"
        );
        let nepal = Zone::parse("Asia/Kathmandu").unwrap();
        assert_eq!(nepal.instant(wall("2026-01-01 00:00:00")), utc("2025-12-31 18:15:00"));
    }
}

//! Expand iCalendar events and optional Anytype tasks into concrete alarms. No network or SQL.

use anyhow::{Context, Result, anyhow, ensure};
use calendar_text::ReminderAnchor;
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use ical::{parser::ical::component::IcalEvent, property::Property};
use std::collections::{BTreeSet, HashSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alarm {
    pub uid: String,
    pub occurrence: i64,
    pub at: i64,
    pub start: i64,
    pub title: String,
    pub anchor: ReminderAnchor,
    pub all_day: bool,
}

fn prop<'a>(props: &'a [Property], name: &str) -> Option<&'a Property> {
    props.iter().find(|p| p.name.eq_ignore_ascii_case(name))
}

fn value(p: &Property) -> Result<&str> {
    p.value.as_deref().context("missing ICS value")
}

fn param<'a>(p: &'a Property, name: &str) -> Option<&'a str> {
    p.params
        .as_ref()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))?
        .1
        .first()
        .map(String::as_str)
}

fn date(p: &Property, s: &str, fallback: Tz) -> Result<DateTime<Tz>> {
    let tz = if s.ends_with('Z') {
        chrono_tz::UTC
    } else if let Some(id) = param(p, "TZID") {
        id.parse().map_err(|_| anyhow!("unknown TZID"))?
    } else {
        fallback
    };
    let local = if s.len() == 8 {
        NaiveDate::parse_from_str(s, "%Y%m%d")?
            .and_hms_opt(0, 0, 0)
            .unwrap()
    } else {
        NaiveDateTime::parse_from_str(s.trim_end_matches('Z'), "%Y%m%dT%H%M%S")?
    };
    tz.from_local_datetime(&local)
        .earliest()
        .context("nonexistent calendar time")
}

fn duration(s: &str) -> Result<Duration> {
    let d = s
        .trim_start_matches(['+', '-'])
        .parse::<iso8601::Duration>()
        .map_err(|_| anyhow!("unsupported duration"))?;
    ensure!(
        !matches!(d, iso8601::Duration::YMDHMS { year, month, .. } if year != 0 || month != 0),
        "unsupported calendar duration"
    );
    let d = Duration::from_std(d.into())?;
    ensure!(
        d <= Duration::days(366),
        "duration exceeds supported horizon"
    );
    Ok(if s.starts_with('-') { -d } else { d })
}

fn cancelled(e: &IcalEvent) -> bool {
    prop(&e.properties, "STATUS")
        .and_then(|p| p.value.as_deref())
        .is_some_and(|s| s.eq_ignore_ascii_case("CANCELLED"))
}

#[cfg(test)]
pub fn alarms(ics: &str, tz: Tz, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Alarm>> {
    alarms_for_collection(ics, tz, from, to, false)
}

pub fn alarms_for_collection(
    ics: &str,
    tz: Tz,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    anytype_tasks: bool,
) -> Result<Vec<Alarm>> {
    let mut parser = ical::IcalParser::new(ics.as_bytes());
    let cal = parser.next().context("empty ICS")??;
    ensure!(parser.next().is_none(), "multiple VCALENDAR resources");
    // An exception replaces the original occurrence even when it is cancelled
    // or has no alarms. Collect all exceptions before expanding the series.
    let mut overrides = HashSet::new();
    for e in &cal.events {
        if let Some(r) = prop(&e.properties, "RECURRENCE-ID") {
            ensure!(
                param(r, "RANGE").is_none(),
                "range exceptions not supported"
            );
            overrides.insert((
                value(prop(&e.properties, "UID").context("missing UID")?)?,
                date(r, value(r)?, tz)?.timestamp(),
            ));
        }
    }
    let mut out = Vec::new();
    for e in &cal.events {
        if cancelled(e) || e.alarms.is_empty() {
            continue;
        }
        let props = &e.properties;
        let uid = value(prop(props, "UID").context("missing UID")?)?;
        let dt = prop(props, "DTSTART").context("missing DTSTART")?;
        let start = date(dt, value(dt)?, tz)?;
        let all_day = value(dt)?.len() == 8;
        // Anytype publishes an event's deadline as a separate VEVENT.
        let anchor = if anytype_tasks && uid.ends_with("-deadline") {
            ReminderAnchor::Deadline
        } else {
            ReminderAnchor::Start
        };
        let rid = prop(props, "RECURRENCE-ID")
            .map(|r| date(r, value(r)?, tz))
            .transpose()?
            .map(|d| d.timestamp());
        let title = prop(props, "SUMMARY")
            .and_then(|p| p.value.as_deref())
            .unwrap_or("Calendar event")
            .replace("\\,", ",")
            .replace("\\;", ";")
            .replace("\\n", " ");
        let mut offsets = BTreeSet::new();
        let mut absolute = BTreeSet::new();
        for a in &e.alarms {
            let action = prop(&a.properties, "ACTION")
                .and_then(|p| p.value.as_deref())
                .unwrap_or("");
            if !action.eq_ignore_ascii_case("DISPLAY") && !action.eq_ignore_ascii_case("AUDIO") {
                continue;
            }
            ensure!(
                prop(&a.properties, "REPEAT").is_none(),
                "repeated VALARM not supported"
            );
            let tr = prop(&a.properties, "TRIGGER").context("missing TRIGGER")?;
            let s = value(tr)?;
            if param(tr, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE-TIME")) {
                absolute.insert(date(tr, s, tz)?.with_timezone(&Utc));
                continue;
            }
            let mut offset = duration(s)?;
            if param(tr, "RELATED").is_some_and(|v| v.eq_ignore_ascii_case("END")) {
                offset += if let Some(end) = prop(props, "DTEND") {
                    date(end, value(end)?, tz)? - start
                } else if let Some(d) = prop(props, "DURATION") {
                    duration(value(d)?)?
                } else if all_day {
                    Duration::days(1)
                } else {
                    Duration::zero()
                };
            }
            offsets.insert(offset);
        }
        let mk = |occ, at: DateTime<Utc>, st| Alarm {
            uid: uid.to_string(),
            occurrence: occ,
            at: at.timestamp(),
            start: st,
            title: title.clone(),
            anchor,
            all_day,
        };
        for at in absolute {
            if from <= at && at <= to {
                out.push(mk(rid.unwrap_or(start.timestamp()), at, start.timestamp()))
            }
        }
        if offsets.is_empty() {
            continue;
        }
        let lo = from - *offsets.last().unwrap();
        let hi = to - *offsets.first().unwrap();
        let mut starts = BTreeSet::from([start.with_timezone(&Utc)]);
        let mut excluded = HashSet::new();
        for p in props
            .iter()
            .filter(|p| p.name == "EXDATE" || p.name == "RDATE")
        {
            for s in value(p)?.split(',') {
                let d = date(p, s, tz)?.with_timezone(&Utc);
                if p.name == "EXDATE" {
                    excluded.insert(d);
                } else {
                    starts.insert(d);
                }
            }
        }
        for r in props.iter().filter(|p| p.name == "RRULE") {
            let rule = format!(
                "DTSTART;TZID={}:{}\nRRULE:{}",
                start.timezone().name(),
                start.format("%Y%m%dT%H%M%S"),
                value(r)?
            );
            let result = rule
                .parse::<rrule::RRuleSet>()?
                .after(lo.with_timezone(&rrule::Tz::UTC))
                .before(hi.with_timezone(&rrule::Tz::UTC))
                .all(4096);
            ensure!(!result.limited, "too many occurrences");
            starts.extend(result.dates.into_iter().map(|d| d.with_timezone(&Utc)));
        }
        for st in starts {
            if excluded.contains(&st)
                || (rid.is_none() && overrides.contains(&(uid, st.timestamp())))
            {
                continue;
            }
            for offset in &offsets {
                let at = st + *offset;
                if from <= at && at <= to {
                    out.push(mk(rid.unwrap_or(st.timestamp()), at, st.timestamp()))
                }
            }
        }
    }
    if anytype_tasks {
        for todo in &cal.todos {
            let props = &todo.properties;
            if todo.alarms.is_empty()
                || prop(props, "COMPLETED").is_some()
                || prop(props, "STATUS")
                    .and_then(|p| p.value.as_deref())
                    .is_some_and(|v| {
                        v.eq_ignore_ascii_case("COMPLETED") || v.eq_ignore_ascii_case("CANCELLED")
                    })
            {
                continue;
            }
            let uid = value(prop(props, "UID").context("missing task UID")?)?;
            for alarm in &todo.alarms {
                if !prop(&alarm.properties, "ACTION")
                    .and_then(|p| p.value.as_deref())
                    .is_some_and(|v| v.eq_ignore_ascii_case("DISPLAY"))
                {
                    continue;
                }
                let trigger = prop(&alarm.properties, "TRIGGER").context("missing task trigger")?;
                ensure!(
                    param(trigger, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE-TIME")),
                    "expected an absolute Anytype task alarm"
                );
                let fire = date(trigger, value(trigger)?, tz)?.with_timezone(&Utc);
                if fire < from || fire > to {
                    continue;
                }
                let (anchor, property) = match prop(props, "DUE") {
                    Some(due) => (ReminderAnchor::Deadline, Some(due)),
                    None => (ReminderAnchor::Scheduled, prop(props, "DTSTART")),
                };
                let (start, all_day) = if let Some(p) = property {
                    let raw = value(p)?;
                    (date(p, raw, tz)?.timestamp(), raw.len() == 8)
                } else {
                    (fire.timestamp(), false)
                };
                out.push(Alarm {
                    uid: uid.into(),
                    occurrence: start,
                    at: fire.timestamp(),
                    start,
                    anchor,
                    all_day,
                    title: prop(props, "SUMMARY")
                        .and_then(|p| p.value.clone())
                        .unwrap_or_else(|| "Task".into()),
                });
            }
        }
    }
    Ok(out)
}

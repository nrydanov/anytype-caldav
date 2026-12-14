//! Background delivery of task reminders through Web Push.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use tracing::{Instrument, debug, error, info, info_span, trace, warn};

use crate::{
    config::{CalendarConfig, RemindersConfig},
    events::{Event, EventStore},
    locale::Language,
    model::{CalendarValue, Task},
    push::{Notification, PushService},
    reminder::{ReminderAnchor, ReminderMoment, reminders_for},
    source::{SourceError, TaskSource},
    state::{ReminderOutcome, StateError, StateStore},
};

#[derive(Debug, thiserror::Error)]
pub enum SchedulerError {
    #[error("scheduler could not read tasks: {0}")]
    Source(#[from] SourceError),
    #[error("scheduler task read timed out after {0:?}")]
    Timeout(Duration),
    #[error("scheduler could not update durable state: {0}")]
    State(#[from] StateError),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CheckReport {
    pub tasks: usize,
    pub attempted: usize,
    /// Due, but left unclaimed because nobody is subscribed yet.
    pub waiting: usize,
    pub expired: usize,
    pub delivered: usize,
    pub subscriptions: usize,
}

#[async_trait]
pub trait NotificationSink: Send + Sync + 'static {
    /// `assignees` are the people the task belongs to: a subscription made by
    /// a person receives it only when they are among them. `None` reaches
    /// every subscription: an event belongs to nobody in particular, and its
    /// calendar is the same for everyone in the space. `calendars` are the
    /// collections the reminder is served in: a subscription that muted one of
    /// them does not receive it.
    async fn notify_all(
        &self,
        notification: &Notification,
        assignees: Option<&[String]>,
        calendars: &[String],
    ) -> (usize, usize);

    /// How many recipients a send would reach right now.
    fn audience(&self) -> usize;
}

#[async_trait]
impl NotificationSink for PushService {
    async fn notify_all(
        &self,
        notification: &Notification,
        assignees: Option<&[String]>,
        calendars: &[String],
    ) -> (usize, usize) {
        PushService::notify(self, notification, assignees, calendars).await
    }

    fn audience(&self) -> usize {
        self.subscription_count()
    }
}

pub struct PushScheduler {
    source: Arc<dyn TaskSource>,
    state: Arc<StateStore>,
    sink: Arc<dyn NotificationSink>,
    calendar: CalendarConfig,
    reminders: RemindersConfig,
    poll_interval: Duration,
    late_window: chrono::Duration,
    request_timeout: Duration,
    events: Option<Arc<dyn EventStore>>,
    /// Whether events are served in the task collection rather than their own.
    events_in_tasks: bool,
    passes: AtomicU64,
}

impl PushScheduler {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        source: Arc<dyn TaskSource>,
        state: Arc<StateStore>,
        sink: Arc<dyn NotificationSink>,
        calendar: CalendarConfig,
        reminders: RemindersConfig,
        poll_interval: Duration,
        late_window: chrono::Duration,
        request_timeout: Duration,
    ) -> Self {
        Self {
            source,
            state,
            sink,
            calendar,
            reminders,
            poll_interval,
            late_window,
            request_timeout,
            events: None,
            events_in_tasks: false,
            passes: AtomicU64::new(0),
        }
    }

    /// Also remind of event starts. Only the leads set on an event count: an
    /// event without `reminder_lead` shows no alarm in the calendar and gets
    /// no push either.
    pub fn with_events(mut self, events: Arc<dyn EventStore>) -> Self {
        self.events = Some(events);
        self
    }

    /// Events are served in the task collection (`caldav.events_in_tasks`),
    /// so muting that collection mutes them too.
    pub fn with_events_in_tasks(mut self, events_in_tasks: bool) -> Self {
        self.events_in_tasks = events_in_tasks;
        self
    }

    /// Reminder moments of every event with leads, as tasks planned at the
    /// event's start. A failed read skips events for this pass and keeps the
    /// task reminders going.
    async fn event_entries(&self, now: DateTime<Utc>) -> Vec<(Task, Vec<ReminderMoment>)> {
        let Some(store) = &self.events else {
            return Vec::new();
        };
        let events = match tokio::time::timeout(self.request_timeout, store.list()).await {
            Ok(Ok(events)) => events,
            Ok(Err(err)) => {
                warn!(error = %err, "scheduler event read failed; events skipped this pass");
                return Vec::new();
            }
            Err(_) => {
                warn!(timeout = ?self.request_timeout, "scheduler event read timed out; events skipped this pass");
                return Vec::new();
            }
        };
        debug!(events = events.len(), "scheduler read events");
        // A deadline is reminded like a start, under the event's own name.
        let deadlines: Vec<Event> = events
            .iter()
            .filter_map(|event| {
                crate::events::deadline_entry(event, self.calendar.language).map(|entry| Event {
                    name: event.name.clone(),
                    ..entry
                })
            })
            .collect();
        let entries = events
            .iter()
            .map(|event| (event, ReminderAnchor::Start))
            .chain(
                deadlines
                    .iter()
                    .map(|entry| (entry, ReminderAnchor::Deadline)),
            );
        entries
            .filter_map(|(event, anchor)| {
                let task = event_as_task(event);
                let longest = task.reminder_leads.iter().max().copied()?;
                // A start at or after its trigger: occurrences from the start
                // of the late window up to the longest lead ahead (plus a day
                // for all-day events, reminded at `all_day_time`) cover every
                // trigger that can be due now.
                let replaced: Vec<DateTime<Utc>> = events
                    .iter()
                    .filter(|other| other.series.as_deref() == Some(event.object_id.as_str()))
                    .filter_map(|other| other.occurrence.as_ref())
                    .map(|occurrence| occurrence.parsed.with_timezone(&Utc))
                    .collect();
                let starts = match crate::events::occurrences_between(
                    event,
                    self.calendar.timezone,
                    &replaced,
                    now - self.late_window,
                    now + longest + chrono::Duration::days(1),
                ) {
                    Ok(starts) => starts,
                    Err(err) => {
                        warn!(object_id = %event.object_id, event = %event.name, error = %err, "event recurrence unreadable; no reminders");
                        return None;
                    }
                };
                let moments: Vec<ReminderMoment> = starts
                    .into_iter()
                    .flat_map(|start| {
                        let occurrence = Task { scheduled: Some(start), ..task.clone() };
                        reminders_for(&occurrence, &self.calendar, &self.reminders)
                    })
                    .map(|moment| ReminderMoment { anchor, ..moment })
                    .collect();
                Some((task, moments))
            })
            .collect()
    }

    /// Performs one fresh Anytype read and handles every reminder now due.
    pub async fn check_at(&self, now: DateTime<Utc>) -> Result<CheckReport, SchedulerError> {
        let pass = self.passes.fetch_add(1, Ordering::Relaxed) + 1;
        self.check_inner(now)
            .instrument(info_span!("scheduler_pass", pass))
            .await
    }

    async fn check_inner(&self, now: DateTime<Utc>) -> Result<CheckReport, SchedulerError> {
        let started = Instant::now();
        debug!(%now, "scheduler pass started");
        let batch = tokio::time::timeout(self.request_timeout, self.source.list_tasks())
            .await
            .map_err(|_| {
                error!(timeout = ?self.request_timeout, "scheduler task read timed out");
                SchedulerError::Timeout(self.request_timeout)
            })?
            .inspect_err(|err| error!(error = %err, "scheduler task read failed"))?;
        for warning in &batch.warnings {
            warn!(warning = %warning, "scheduler source reported a malformed value");
        }

        let mut report = CheckReport {
            tasks: batch.tasks.len(),
            ..CheckReport::default()
        };
        // A claim is what makes delivery at-most-once, so it must never be
        // spent on a send that cannot happen. With no subscriptions the
        // reminder stays unclaimed and remains eligible for the rest of the
        // late window, which is exactly the window in which someone installs
        // the app and subscribes.
        let audience = self.sink.audience();
        debug!(
            tasks = batch.tasks.len(),
            audience, "scheduler evaluating reminders"
        );
        // The last field is whether the entry is an event, which reaches
        // every subscription rather than the assignees.
        let mut entries: Vec<(Task, Vec<ReminderMoment>, bool)> = batch
            .tasks
            .iter()
            .map(|task| {
                (
                    task.clone(),
                    reminders_for(task, &self.calendar, &self.reminders),
                    false,
                )
            })
            .collect();
        entries.extend(
            self.event_entries(now)
                .await
                .into_iter()
                .map(|(task, moments)| (task, moments, true)),
        );
        for (task, moments, is_event) in &entries {
            // A task can carry several lead times, each claimed on its own.
            for &moment in moments {
                if moment.trigger_at > now {
                    // trace: every future reminder, every pass — too many
                    // lines at debug to keep a useful journal history.
                    trace!(
                        object_id = %task.object_id,
                        task = %task.name,
                        trigger_at = %moment.trigger_at,
                        anchor = ?moment.anchor,
                        in_seconds = moment.trigger_at.signed_duration_since(now).num_seconds(),
                        decision = "wait: trigger in the future",
                        "reminder decision"
                    );
                    continue;
                }

                let late_by = now.signed_duration_since(moment.trigger_at);
                let expired = late_by > self.late_window;
                if !expired && audience == 0 {
                    info!(
                        object_id = %task.object_id,
                        task = %task.name,
                        trigger_at = %moment.trigger_at,
                        late_by_seconds = late_by.num_seconds(),
                        decision = "hold: due but nobody is subscribed",
                        "reminder decision"
                    );
                    report.waiting += 1;
                    continue;
                }
                let outcome = if expired {
                    ReminderOutcome::Expired
                } else {
                    ReminderOutcome::Attempted
                };
                let claimed = self
                    .state
                    .claim_reminder(&task.object_id, moment.trigger_at, outcome)
                    .inspect_err(|err| {
                        error!(object_id = %task.object_id, trigger_at = %moment.trigger_at, error = %err, "cannot claim reminder");
                    })?;
                if !claimed {
                    // trace: a handled reminder stays due forever, so this
                    // repeats on every pass.
                    trace!(
                        object_id = %task.object_id,
                        trigger_at = %moment.trigger_at,
                        decision = "skip: already handled",
                        "reminder decision"
                    );
                    continue;
                }

                if expired {
                    report.expired += 1;
                    info!(
                        object_id = %task.object_id,
                        task = %task.name,
                        trigger_at = %moment.trigger_at,
                        late_by_seconds = late_by.num_seconds(),
                        late_window_seconds = self.late_window.num_seconds(),
                        decision = "expire: later than the late window",
                        "reminder decision"
                    );
                    continue;
                }

                report.attempted += 1;
                let notification = notification_for(task, moment, now, &self.calendar);
                debug!(
                    object_id = %task.object_id,
                    title = %notification.title,
                    body = %notification.body,
                    "reminder notification built"
                );
                let assignees = (!is_event).then_some(task.assignees.as_slice());
                let calendars = calendars_of(task, *is_event, self.events_in_tasks);
                let (delivered, subscriptions) = self
                    .sink
                    .notify_all(&notification, assignees, &calendars)
                    .await;
                report.delivered += delivered;
                report.subscriptions += subscriptions;
                let log_delivery = |level_ok: bool| {
                    if level_ok {
                        info!(
                            object_id = %task.object_id,
                            task = %task.name,
                            trigger_at = %moment.trigger_at,
                            late_by_seconds = late_by.num_seconds(),
                            delivered,
                            subscriptions,
                            decision = "send",
                            "reminder push attempted"
                        );
                    } else {
                        error!(
                            object_id = %task.object_id,
                            task = %task.name,
                            trigger_at = %moment.trigger_at,
                            delivered,
                            subscriptions,
                            "reminder push reached no subscription; the claim is spent and it will not be retried"
                        );
                    }
                };
                log_delivery(delivered > 0);
            }
        }
        let news = report.attempted + report.expired + report.waiting > 0;
        if news {
            info!(
                ?report,
                elapsed_ms = started.elapsed().as_millis(),
                "scheduler pass finished"
            );
        } else {
            debug!(
                ?report,
                elapsed_ms = started.elapsed().as_millis(),
                "scheduler pass finished"
            );
        }
        Ok(report)
    }

    pub async fn run(self: Arc<Self>) {
        let mut interval = tokio::time::interval(self.poll_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(err) = self.check_at(Utc::now()).await {
                warn!(error = %err, error_debug = ?err, "scheduler pass failed; retrying next interval");
            }
        }
    }
}

fn event_as_task(event: &Event) -> Task {
    Task {
        object_id: event.object_id.clone(),
        name: event.name.clone(),
        scheduled: event.start.clone(),
        deadline: None,
        week: None,
        done: false,
        reminder_leads: event.leads(),
        tags: event.tags.clone(),
        assignees: Vec::new(),
        ical_uid: event.ical_uid.clone(),
        object_url: event.object_url.clone(),
        last_modified: event.last_modified,
    }
}

/// The names of the collections a reminder's entry is served in, as the last
/// segment of their paths. A task is in the flat `tasks` or, when tasks are
/// grouped by assignee, in its first assignee's calendar; a client lists one
/// of the two, so both are named.
fn calendars_of(task: &Task, is_event: bool, events_in_tasks: bool) -> Vec<String> {
    if is_event {
        let name = if events_in_tasks { "tasks" } else { "events" };
        return vec![name.to_string()];
    }
    let key = task
        .assignees
        .first()
        .map(|member_id| crate::feed::collection_key(member_id))
        .unwrap_or_else(|| crate::feed::UNASSIGNED.to_string());
    vec!["tasks".to_string(), format!("tasks-{key}")]
}

fn notification_for(
    task: &Task,
    moment: ReminderMoment,
    now: DateTime<Utc>,
    calendar: &CalendarConfig,
) -> Notification {
    Notification {
        title: task.name.clone(),
        body: describe(moment, now, calendar.timezone, calendar.language),
        url: task.object_url.clone(),
        tag: Some(task.object_id.clone()),
        day: Some(match moment.value {
            CalendarValue::AllDay(day) => day,
            CalendarValue::Instant(at) => at.with_timezone(&calendar.timezone).date_naive(),
        }),
    }
}

/// Describes when the anchor date falls, phrased against `now`.
///
/// The wording is deliberately not derived from the lead time that produced
/// the reminder. A push held back by the late window can arrive after the
/// deadline it warns about, and "through 15 minutes" would then be a lie; the
/// only honest source is the distance from the moment of sending.
fn describe(moment: ReminderMoment, now: DateTime<Utc>, tz: Tz, language: Language) -> String {
    let today = now.with_timezone(&tz).date_naive();
    match moment.value {
        CalendarValue::AllDay(day) => {
            format!(
                "{} {}",
                language.anchor(moment.anchor, day < today),
                language.day(day, today)
            )
        }
        CalendarValue::Instant(at) => {
            let local = at.with_timezone(&tz);
            let day = local.date_naive();
            let time = language.at(local.format("%H:%M"));
            let when = if at > now && day == today {
                // Only today needs "in N minutes": for any other day the day
                // itself already answers "why now".
                format!(
                    "{} — {} {time}",
                    language.in_time(at - now),
                    language.day(day, today)
                )
            } else {
                format!("{} {time}", language.day(day, today))
            };
            format!("{} {when}", language.anchor(moment.anchor, at <= now))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use async_trait::async_trait;
    use chrono::{TimeZone, Utc};
    use chrono_tz::Europe::Saratov;

    use super::{NotificationSink, PushScheduler, calendars_of, describe};
    use crate::locale::Language;
    use crate::{
        config::{CalendarConfig, RemindersConfig},
        model::{AnytypeDate, Task, TaskBatch},
        push::Notification,
        reminder::reminders_for,
        source::{SourceError, TaskSource},
        state::{ReminderOutcome, StateStore},
    };

    #[derive(Clone)]
    enum SourceStep {
        Tasks(Vec<Task>),
        Fail,
    }

    struct ScriptedSource {
        steps: Mutex<Vec<SourceStep>>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl TaskSource for ScriptedSource {
        async fn list_tasks(&self) -> Result<TaskBatch, SourceError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut steps = self.steps.lock().unwrap();
            let step = if steps.len() > 1 {
                steps.remove(0)
            } else {
                steps.first().cloned().unwrap_or(SourceStep::Tasks(vec![]))
            };
            match step {
                SourceStep::Tasks(tasks) => Ok(TaskBatch {
                    tasks,
                    warnings: vec![],
                    members: Default::default(),
                    account_holders: Default::default(),
                }),
                SourceStep::Fail => Err(SourceError::Transport("scripted failure".into())),
            }
        }
    }

    struct RecordingSink {
        notifications: Mutex<Vec<Notification>>,
        /// Whom each notification was addressed to, in the same order.
        recipients: Mutex<Vec<Option<Vec<String>>>>,
        calendars: Mutex<Vec<Vec<String>>>,
        audience: AtomicUsize,
    }

    /// One subscriber, which is the situation every test but the
    /// nobody-is-subscribed one is about.
    impl Default for RecordingSink {
        fn default() -> Self {
            Self {
                notifications: Mutex::new(Vec::new()),
                recipients: Mutex::new(Vec::new()),
                calendars: Mutex::new(Vec::new()),
                audience: AtomicUsize::new(1),
            }
        }
    }

    impl RecordingSink {
        fn notifications(&self) -> Vec<Notification> {
            self.notifications.lock().unwrap().clone()
        }

        fn set_audience(&self, count: usize) {
            self.audience.store(count, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl NotificationSink for RecordingSink {
        async fn notify_all(
            &self,
            notification: &Notification,
            assignees: Option<&[String]>,
            calendars: &[String],
        ) -> (usize, usize) {
            self.calendars.lock().unwrap().push(calendars.to_vec());
            self.notifications
                .lock()
                .unwrap()
                .push(notification.clone());
            self.recipients
                .lock()
                .unwrap()
                .push(assignees.map(<[String]>::to_vec));
            let reached = self.audience.load(Ordering::SeqCst);
            (reached, reached)
        }

        fn audience(&self) -> usize {
            self.audience.load(Ordering::SeqCst)
        }
    }

    fn calendar() -> CalendarConfig {
        CalendarConfig {
            timezone: Saratov,
            name: "Anytype Tasks".into(),
            date_only_timezone: Saratov,
            language: crate::locale::Language::Ru,
        }
    }

    fn reminders() -> RemindersConfig {
        RemindersConfig {
            enabled: true,
            lead_time: chrono::Duration::minutes(30),
            all_day_time: chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
        }
    }

    fn task(id: &str, name: &str) -> Task {
        Task {
            object_id: id.into(),
            name: name.into(),
            scheduled: None,
            deadline: None,
            week: None,
            done: false,
            reminder_leads: Vec::new(),
            tags: Vec::new(),
            assignees: Vec::new(),
            ical_uid: None,
            object_url: None,
            last_modified: None,
        }
    }

    fn build_scheduler(
        steps: Vec<SourceStep>,
    ) -> (
        PushScheduler,
        Arc<RecordingSink>,
        Arc<StateStore>,
        tempfile::TempDir,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let state = Arc::new(StateStore::open(&directory.path().join("state.sqlite3")).unwrap());
        let sink = Arc::new(RecordingSink::default());
        let source = Arc::new(ScriptedSource {
            steps: Mutex::new(steps),
            calls: AtomicUsize::new(0),
        });
        let scheduler = PushScheduler::new(
            source,
            state.clone(),
            sink.clone(),
            calendar(),
            reminders(),
            Duration::from_secs(30),
            chrono::Duration::hours(1),
            Duration::from_secs(10),
        );
        (scheduler, sink, state, directory)
    }

    #[tokio::test]
    async fn a_due_task_is_claimed_and_sent_once_with_real_content() {
        let now = Utc.with_ymd_and_hms(2026, 8, 30, 5, 0, 10).unwrap();
        let mut task = task("obj", "Купить хлеб");
        task.deadline = AnytypeDate::parse("2026-08-30T00:00:00+04:00");
        task.object_url = Some("https://object.any.coop/obj?spaceId=space".into());
        let (scheduler, sink, _, _directory) = build_scheduler(vec![SourceStep::Tasks(vec![task])]);

        scheduler.check_at(now).await.unwrap();
        scheduler.check_at(now).await.unwrap();

        let sent = sink.notifications();
        assert_eq!(sent.len(), 1);
        // A task reaches its assignees, here nobody named.
        assert_eq!(*sink.recipients.lock().unwrap(), vec![Some(Vec::new())]);
        // From the flat calendar or the unassigned one, whichever is listed.
        assert_eq!(
            *sink.calendars.lock().unwrap(),
            vec![vec!["tasks".to_string(), "tasks-unassigned".to_string()]]
        );
        assert_eq!(sent[0].title, "Купить хлеб");
        assert_eq!(sent[0].body, "Дедлайн сегодня");
        assert_eq!(
            sent[0].url.as_deref(),
            Some("https://object.any.coop/obj?spaceId=space")
        );
        assert_eq!(sent[0].tag.as_deref(), Some("obj"));
    }

    use crate::events::{Event, EventStore};

    struct OneEvent(Event);

    #[async_trait]
    impl EventStore for OneEvent {
        async fn list(&self) -> Result<Vec<Event>, SourceError> {
            Ok(vec![self.0.clone()])
        }
        async fn get(&self, _: &str) -> Result<Option<Event>, SourceError> {
            unreachable!()
        }
        async fn create(
            &self,
            _: &str,
            _: &crate::events::EventPatch,
        ) -> Result<String, SourceError> {
            unreachable!()
        }
        async fn update(&self, _: &str, _: &crate::events::EventPatch) -> Result<(), SourceError> {
            unreachable!()
        }
        async fn create_replacement(
            &self,
            _: &crate::events::EventPatch,
        ) -> Result<String, SourceError> {
            unreachable!()
        }
        async fn archive(&self, _: &str) -> Result<(), SourceError> {
            unreachable!()
        }
    }

    fn event(id: &str, leads: &[&str]) -> Event {
        Event {
            object_id: id.into(),
            people: Default::default(),
            name: "Семинар".into(),
            // 10:00 Saratov.
            start: AnytypeDate::parse("2026-08-30T06:00:00Z"),
            end: None,
            location: None,
            tags: Vec::new(),
            reminder_names: leads.iter().map(|l| l.to_string()).collect(),
            ical_uid: None,
            object_url: None,
            last_modified: None,
            rrule: None,
            exdates: Vec::new(),
            series: None,
            occurrence: None,

            deadline: None,
            recurring_event: false,
        }
    }

    struct Events(Vec<Event>);

    #[async_trait]
    impl EventStore for Events {
        async fn list(&self) -> Result<Vec<Event>, SourceError> {
            Ok(self.0.clone())
        }
        async fn get(&self, _: &str) -> Result<Option<Event>, SourceError> {
            unreachable!()
        }
        async fn create(
            &self,
            _: &str,
            _: &crate::events::EventPatch,
        ) -> Result<String, SourceError> {
            unreachable!()
        }
        async fn update(&self, _: &str, _: &crate::events::EventPatch) -> Result<(), SourceError> {
            unreachable!()
        }
        async fn create_replacement(
            &self,
            _: &crate::events::EventPatch,
        ) -> Result<String, SourceError> {
            unreachable!()
        }
        async fn archive(&self, _: &str) -> Result<(), SourceError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn a_weekly_event_reminds_of_this_weeks_occurrence_unless_excluded_or_replaced() {
        // Weekly from 2 August, 10:00 Saratov; now is 15 minutes before the
        // occurrence of 30 August.
        let now = Utc.with_ymd_and_hms(2026, 8, 30, 5, 45, 10).unwrap();
        let mut weekly = event("weekly", &["15m"]);
        weekly.start = AnytypeDate::parse("2026-08-02T06:00:00Z");
        weekly.rrule = Some("FREQ=WEEKLY".into());

        let (scheduler, sink, _, _directory) = build_scheduler(vec![SourceStep::Tasks(Vec::new())]);
        let scheduler = scheduler.with_events(Arc::new(Events(vec![weekly.clone()])));
        scheduler.check_at(now).await.unwrap();
        let sent = sink.notifications();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].body.contains("10:00"), "{}", sent[0].body);
        assert_eq!(sent[0].day, chrono::NaiveDate::from_ymd_opt(2026, 8, 30));

        let mut excluded = weekly.clone();
        excluded.exdates = vec![AnytypeDate::parse("2026-08-30T06:00:00Z").unwrap()];
        let (scheduler, sink, _, _directory) = build_scheduler(vec![SourceStep::Tasks(Vec::new())]);
        let scheduler = scheduler.with_events(Arc::new(Events(vec![excluded])));
        scheduler.check_at(now).await.unwrap();
        assert!(sink.notifications().is_empty());

        // Moved to 12:00 that day: the master stays silent, the replacement
        // reminds at its own time.
        let mut moved = event("moved", &["15m"]);
        moved.name = "Семинар (перенесён)".into();
        moved.start = AnytypeDate::parse("2026-08-30T08:00:00Z");
        moved.series = Some("weekly".into());
        moved.occurrence = AnytypeDate::parse("2026-08-30T06:00:00Z");
        let (scheduler, sink, _, _directory) = build_scheduler(vec![SourceStep::Tasks(Vec::new())]);
        let scheduler = scheduler.with_events(Arc::new(Events(vec![weekly, moved])));
        scheduler.check_at(now).await.unwrap();
        assert!(sink.notifications().is_empty());
        scheduler
            .check_at(Utc.with_ymd_and_hms(2026, 8, 30, 7, 45, 10).unwrap())
            .await
            .unwrap();
        let sent = sink.notifications();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].title, "Семинар (перенесён)");
    }

    #[test]
    fn a_task_is_reminded_from_its_first_assignees_calendar() {
        let mut task = task("obj", "Купить хлеб");
        task.assignees = vec!["alice".into(), "bob".into()];
        let alice = format!("tasks-{}", crate::feed::collection_key("alice"));
        assert_eq!(
            calendars_of(&task, false, false),
            ["tasks".to_string(), alice]
        );
        assert_eq!(calendars_of(&task, true, true), ["tasks"]);
    }

    #[tokio::test]
    async fn an_event_start_is_reminded_only_with_its_own_leads() {
        let now = Utc.with_ymd_and_hms(2026, 8, 30, 5, 45, 10).unwrap();
        let (scheduler, sink, _, _directory) = build_scheduler(vec![SourceStep::Tasks(Vec::new())]);
        let scheduler = scheduler.with_events(Arc::new(OneEvent(event("ev", &["15m"]))));
        scheduler.check_at(now).await.unwrap();
        let sent = sink.notifications();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].title, "Семинар");
        assert!(sent[0].body.starts_with("Начало "), "{}", sent[0].body);
        assert!(sent[0].body.contains("10:00"), "{}", sent[0].body);
        // Everyone subscribed, not the assignees an event does not have.
        assert_eq!(*sink.recipients.lock().unwrap(), vec![None]);
        assert_eq!(
            *sink.calendars.lock().unwrap(),
            vec![vec!["events".to_string()]]
        );

        let (scheduler, sink, _, _directory) = build_scheduler(vec![SourceStep::Tasks(Vec::new())]);
        let scheduler = scheduler.with_events(Arc::new(OneEvent(event("ev", &[]))));
        scheduler.check_at(now).await.unwrap();
        assert!(sink.notifications().is_empty());
    }

    /// An event's deadline is reminded with the event's leads, counted from
    /// the deadline, and says it is the deadline.
    #[tokio::test]
    async fn an_event_deadline_is_reminded_with_the_events_leads() {
        let mut ev = event("ev", &["15m"]);
        // 29.08 18:00 Saratov.
        ev.deadline = AnytypeDate::parse("2026-08-29T14:00:00Z");
        let now = Utc.with_ymd_and_hms(2026, 8, 29, 13, 45, 10).unwrap();
        let (scheduler, sink, _, _directory) = build_scheduler(vec![SourceStep::Tasks(Vec::new())]);
        let scheduler = scheduler.with_events(Arc::new(OneEvent(ev)));
        scheduler.check_at(now).await.unwrap();
        let sent = sink.notifications();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].title, "Семинар");
        assert!(sent[0].body.starts_with("Дедлайн "), "{}", sent[0].body);
        assert!(sent[0].body.contains("18:00"), "{}", sent[0].body);
    }

    /// A claim is permanent, so spending one while no browser is subscribed
    /// would silently destroy the reminder. This is the ordinary first-deploy
    /// sequence: the service starts before the phone has ever subscribed.
    #[tokio::test]
    async fn a_reminder_is_not_burned_while_nobody_is_subscribed() {
        let mut due = task("obj", "Купить хлеб");
        due.deadline = AnytypeDate::parse("2026-08-30T00:00:00+04:00");
        let (scheduler, sink, state, _directory) =
            build_scheduler(vec![SourceStep::Tasks(vec![due])]);
        sink.set_audience(0);
        let now = Utc.with_ymd_and_hms(2026, 8, 30, 5, 0, 10).unwrap();

        let report = scheduler.check_at(now).await.unwrap();
        assert_eq!(report.waiting, 1);
        assert_eq!(report.attempted, 0);
        assert!(sink.notifications().is_empty());

        // The phone subscribes a few minutes later, still inside the late window.
        sink.set_audience(1);
        scheduler
            .check_at(now + chrono::Duration::minutes(5))
            .await
            .unwrap();

        assert_eq!(sink.notifications().len(), 1);
        let trigger = Utc.with_ymd_and_hms(2026, 8, 30, 5, 0, 0).unwrap();
        assert!(
            !state
                .claim_reminder("obj", trigger, ReminderOutcome::Attempted)
                .unwrap(),
            "the delivered reminder must still be claimed exactly once"
        );
    }

    /// Each lead time is claimed and delivered on its own, so an early
    /// warning does not consume the reminder that matters.
    #[tokio::test]
    async fn two_lead_times_on_one_task_send_two_notifications() {
        let mut due = task("obj", "Сдать отчёт");
        due.deadline = AnytypeDate::parse("2026-09-03T18:00:00+04:00");
        due.reminder_leads = vec![chrono::Duration::hours(2), chrono::Duration::days(1)];
        let (scheduler, sink, _, _directory) = build_scheduler(vec![SourceStep::Tasks(vec![due])]);

        // Only the day-before reminder is due here.
        scheduler
            .check_at(Utc.with_ymd_and_hms(2026, 9, 2, 14, 0, 0).unwrap())
            .await
            .unwrap();
        assert_eq!(sink.notifications().len(), 1);

        // The two-hour one lands the next day, and the first is not repeated.
        scheduler
            .check_at(Utc.with_ymd_and_hms(2026, 9, 3, 12, 0, 0).unwrap())
            .await
            .unwrap();
        let sent = sink.notifications();
        assert_eq!(sent.len(), 2);
        // Both point at one deadline, but each says why it arrived when it did.
        assert_eq!(sent[0].body, "Дедлайн завтра в 18:00");
        assert_eq!(sent[1].body, "Дедлайн через 2 часа — сегодня в 18:00");
    }

    #[tokio::test]
    async fn one_hour_is_inclusive_but_older_is_expired() {
        let mut exact = task("exact", "Exact");
        exact.deadline = AnytypeDate::parse("2026-08-30T00:00:00+04:00");
        let (scheduler, sink, _, _directory) =
            build_scheduler(vec![SourceStep::Tasks(vec![exact])]);
        scheduler
            .check_at(Utc.with_ymd_and_hms(2026, 8, 30, 6, 0, 0).unwrap())
            .await
            .unwrap();
        assert_eq!(sink.notifications().len(), 1);

        let mut old = task("old", "Old");
        old.deadline = AnytypeDate::parse("2026-08-30T00:00:00+04:00");
        let (scheduler, sink, state, _directory) =
            build_scheduler(vec![SourceStep::Tasks(vec![old])]);
        let now =
            Utc.with_ymd_and_hms(2026, 8, 30, 6, 0, 0).unwrap() + chrono::Duration::milliseconds(1);
        scheduler.check_at(now).await.unwrap();
        assert!(sink.notifications().is_empty());
        let trigger = Utc.with_ymd_and_hms(2026, 8, 30, 5, 0, 0).unwrap();
        assert!(
            !state
                .claim_reminder("old", trigger, ReminderOutcome::Expired)
                .unwrap()
        );
    }

    #[tokio::test]
    async fn future_and_completed_tasks_are_not_claimed() {
        let mut future = task("future", "Future");
        future.deadline = AnytypeDate::parse("2026-08-31T00:00:00+04:00");
        let mut done = task("done", "Done");
        done.deadline = AnytypeDate::parse("2026-08-30T00:00:00+04:00");
        done.done = true;
        let (scheduler, sink, state, _directory) =
            build_scheduler(vec![SourceStep::Tasks(vec![future, done])]);

        scheduler
            .check_at(Utc.with_ymd_and_hms(2026, 8, 30, 5, 0, 10).unwrap())
            .await
            .unwrap();

        assert!(sink.notifications().is_empty());
        let done_trigger = Utc.with_ymd_and_hms(2026, 8, 30, 5, 0, 0).unwrap();
        assert!(
            state
                .claim_reminder("done", done_trigger, ReminderOutcome::Attempted)
                .unwrap()
        );
    }

    #[tokio::test]
    async fn an_edited_trigger_sends_again_but_source_failure_claims_nothing() {
        let mut before = task("obj", "Task");
        before.deadline = AnytypeDate::parse("2026-08-30T09:30:00+04:00");
        let mut after = before.clone();
        after.deadline = AnytypeDate::parse("2026-08-30T10:00:00+04:00");
        let (scheduler, sink, _, _directory) = build_scheduler(vec![
            SourceStep::Fail,
            SourceStep::Tasks(vec![before]),
            SourceStep::Tasks(vec![after]),
        ]);
        let now = Utc.with_ymd_and_hms(2026, 8, 30, 5, 30, 10).unwrap();

        assert!(scheduler.check_at(now).await.is_err());
        scheduler.check_at(now).await.unwrap();
        scheduler.check_at(now).await.unwrap();

        assert_eq!(sink.notifications().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn interval_loop_checks_immediately_and_again_after_poll_interval() {
        let directory = tempfile::tempdir().unwrap();
        let state = Arc::new(StateStore::open(&directory.path().join("state.sqlite3")).unwrap());
        let sink = Arc::new(RecordingSink::default());
        let source = Arc::new(ScriptedSource {
            steps: Mutex::new(vec![SourceStep::Tasks(vec![])]),
            calls: AtomicUsize::new(0),
        });
        let scheduler = Arc::new(PushScheduler::new(
            source.clone(),
            state,
            sink,
            calendar(),
            reminders(),
            Duration::from_secs(30),
            chrono::Duration::hours(1),
            Duration::from_secs(10),
        ));

        let handle = tokio::spawn(scheduler.run());
        tokio::task::yield_now().await;
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);

        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
        handle.abort();
    }

    /// Wording is relative to the moment of sending, so the same reminder
    /// reads differently depending on when it actually goes out.
    #[test]
    fn a_body_says_why_now_as_well_as_when() {
        let mut timed = task("timed", "Сдать отчёт");
        timed.deadline = AnytypeDate::parse("2026-09-03T18:00:00+04:00");
        let moment = reminders_for(&timed, &calendar(), &reminders())[0];

        // Two hours ahead, on the day itself.
        assert_eq!(
            describe(
                moment,
                Utc.with_ymd_and_hms(2026, 9, 3, 12, 0, 0).unwrap(),
                Saratov,
                Language::Ru
            ),
            "Дедлайн через 2 часа — сегодня в 18:00"
        );
        // The day before: the day itself already explains the push.
        assert_eq!(
            describe(
                moment,
                Utc.with_ymd_and_hms(2026, 9, 2, 12, 0, 0).unwrap(),
                Saratov,
                Language::Ru
            ),
            "Дедлайн завтра в 18:00"
        );
        // Further out, a plain date.
        assert_eq!(
            describe(
                moment,
                Utc.with_ymd_and_hms(2026, 8, 30, 12, 0, 0).unwrap(),
                Saratov,
                Language::Ru
            ),
            "Дедлайн 3 сентября в 18:00"
        );
        // Held back past the deadline: it must not still promise the future.
        assert_eq!(
            describe(
                moment,
                Utc.with_ymd_and_hms(2026, 9, 3, 15, 0, 0).unwrap(),
                Saratov,
                Language::Ru
            ),
            "Дедлайн был сегодня в 18:00"
        );
    }

    /// The same moments as above, worded in English.
    #[test]
    fn an_english_body_says_why_now_as_well_as_when() {
        let mut timed = task("timed", "Report");
        timed.deadline = AnytypeDate::parse("2026-09-03T18:00:00+04:00");
        let moment = reminders_for(&timed, &calendar(), &reminders())[0];
        let at = |month: u32, day: u32, hour: u32| {
            describe(
                moment,
                Utc.with_ymd_and_hms(2026, month, day, hour, 0, 0).unwrap(),
                Saratov,
                Language::En,
            )
        };

        assert_eq!(at(9, 3, 12), "Deadline in 2 hours — today at 18:00");
        assert_eq!(at(9, 2, 12), "Deadline tomorrow at 18:00");
        assert_eq!(at(8, 30, 12), "Deadline on 3 September at 18:00");
        assert_eq!(at(9, 3, 15), "Deadline was today at 18:00");
    }

    /// English has one form for every count but one; 21 is not singular.
    #[test]
    fn english_counts_are_singular_only_for_one() {
        let mut task = task("t", "T");
        // 19:00 UTC.
        task.deadline = AnytypeDate::parse("2026-08-30T23:00:00+04:00");
        let moment = reminders_for(&task, &calendar(), &reminders())[0];
        let at = |h: u32, m: u32, s: u32| {
            describe(
                moment,
                Utc.with_ymd_and_hms(2026, 8, 30, h, m, s).unwrap(),
                Saratov,
                Language::En,
            )
        };

        assert!(
            at(18, 59, 50).contains("in less than a minute"),
            "{}",
            at(18, 59, 50)
        );
        assert!(at(18, 59, 0).contains("in a minute"), "{}", at(18, 59, 0));
        assert!(at(18, 39, 0).contains("in 21 minutes"), "{}", at(18, 39, 0));
        assert!(at(18, 0, 0).contains("in an hour"), "{}", at(18, 0, 0));
        assert!(at(16, 0, 0).contains("in 3 hours"), "{}", at(16, 0, 0));
        assert!(at(4, 0, 0).contains("in 15 hours"), "{}", at(4, 0, 0));
    }

    #[test]
    fn an_all_day_task_names_the_day_and_nothing_else() {
        let mut task = task("all-day", "Купить хлеб");
        task.deadline = AnytypeDate::parse("2026-08-30T00:00:00+04:00");
        let moment = reminders_for(&task, &calendar(), &reminders())[0];

        assert_eq!(
            describe(
                moment,
                Utc.with_ymd_and_hms(2026, 8, 30, 5, 0, 0).unwrap(),
                Saratov,
                Language::Ru
            ),
            "Дедлайн сегодня"
        );
        assert_eq!(
            describe(
                moment,
                Utc.with_ymd_and_hms(2026, 8, 29, 5, 0, 0).unwrap(),
                Saratov,
                Language::Ru
            ),
            "Дедлайн завтра"
        );
        assert_eq!(
            describe(
                moment,
                Utc.with_ymd_and_hms(2026, 8, 31, 5, 0, 0).unwrap(),
                Saratov,
                Language::Ru
            ),
            "Дедлайн был вчера"
        );
    }

    /// Without a deadline the scheduled date is the anchor, and it is not a
    /// deadline, so it must not be worded as one.
    #[test]
    fn the_scheduled_fallback_is_worded_as_a_plan() {
        let mut scheduled = task("scheduled", "Сходить в зал");
        scheduled.scheduled = AnytypeDate::parse("2026-08-30T15:13:00+04:00");
        let moment = reminders_for(&scheduled, &calendar(), &reminders())[0];

        assert_eq!(
            describe(
                moment,
                Utc.with_ymd_and_hms(2026, 8, 30, 10, 58, 0).unwrap(),
                Saratov,
                Language::Ru
            ),
            "По плану через 15 минут — сегодня в 15:13"
        );
        assert_eq!(
            describe(
                moment,
                Utc.with_ymd_and_hms(2026, 8, 30, 12, 0, 0).unwrap(),
                Saratov,
                Language::Ru
            ),
            "По плану было сегодня в 15:13"
        );
    }

    /// Russian counts agree in three forms and "1" reads better without it.
    #[test]
    fn counts_agree_with_their_nouns() {
        let mut task = task("t", "T");
        task.deadline = AnytypeDate::parse("2026-08-30T23:00:00+04:00");
        let moment = reminders_for(&task, &calendar(), &reminders())[0];
        let at = |h: u32, m: u32| {
            describe(
                moment,
                Utc.with_ymd_and_hms(2026, 8, 30, h, m, 0).unwrap(),
                Saratov,
                Language::Ru,
            )
        };

        assert!(at(18, 59).contains("через минуту"), "{}", at(18, 59));
        assert!(at(18, 57).contains("через 3 минуты"), "{}", at(18, 57));
        assert!(at(18, 45).contains("через 15 минут"), "{}", at(18, 45));
        assert!(at(18, 0).contains("через час"), "{}", at(18, 0));
        assert!(at(16, 0).contains("через 3 часа"), "{}", at(16, 0));
        assert!(at(11, 0).contains("через 8 часов"), "{}", at(11, 0));
    }

    /// The scheduler wakes on a 30-second tick, so a reminder is always sent a
    /// little after its trigger. Truncating the remainder made an hour's lead
    /// arrive as "через 59 минут", which reads as an off-by-one bug to whoever
    /// picked that lead. Observed in production before the rounding was fixed.
    #[test]
    fn a_reminder_sent_seconds_late_still_names_the_lead_the_user_chose() {
        let mut task = task("t", "T");
        // 19:00 UTC.
        task.deadline = AnytypeDate::parse("2026-08-30T23:00:00+04:00");
        let moment = reminders_for(&task, &calendar(), &reminders())[0];
        let at = |h: u32, m: u32, s: u32| {
            describe(
                moment,
                Utc.with_ymd_and_hms(2026, 8, 30, h, m, s).unwrap(),
                Saratov,
                Language::Ru,
            )
        };

        // 59m40s left, from a lead of one hour.
        assert!(at(18, 0, 20).contains("через час"), "{}", at(18, 0, 20));
        // 14m40s left, from a lead of fifteen minutes.
        assert!(
            at(18, 45, 20).contains("через 15 минут"),
            "{}",
            at(18, 45, 20)
        );
        // 1h29m40s: rounding the hours off the already-rounded minutes would
        // reach 90 and answer "через 2 часа".
        assert!(at(17, 30, 20).contains("через час"), "{}", at(17, 30, 20));
    }
}

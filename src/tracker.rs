//! Per-app call lifecycle: which apps are waiting, backing off or recording, and when that
//! changes. All side effects go through `Host`, so the transitions are testable offline.
use crate::detect::AppStreams;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// What the tracker needs from the outside world.
pub trait Host {
    /// A running recording.
    type Rec;
    /// Some(label) if this app, which has mic + playback streams, is in a call now.
    fn call_label(&mut self, app: &AppStreams) -> Option<String>;
    /// None if the recorder could not be started; retried with backoff.
    fn start(&mut self, app: &AppStreams, label: &str) -> Option<Self::Rec>;
    /// False if a link command failed and needs a timed retry.
    fn sync_links(&mut self, rec: &Self::Rec, app: &AppStreams) -> bool;
    fn is_alive(&mut self, rec: &mut Self::Rec) -> bool;
    /// Takes over a recording that ended; `unexpected` if the recorder died on its own.
    fn finish(&mut self, key: &str, rec: Self::Rec, unexpected: bool);
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Retry {
    pub at: Instant,
    delay: Duration,
}

impl Retry {
    const MAX: Duration = Duration::from_secs(30);

    fn after_failure(previous: Option<Self>, now: Instant) -> Self {
        let delay = previous.map_or(Duration::from_secs(1), |r| (r.delay * 2).min(Self::MAX));
        Self {
            at: now + delay,
            delay,
        }
    }
}

enum State<R> {
    /// A browser with mic + playback but no call title yet. Titles change without
    /// PipeWire events, so the caller re-evaluates on a timer while any app is here.
    AwaitingTitle,
    /// Starting failed or the recorder died; no new attempt before `at`.
    Backoff(Retry),
    Recording(Active<R>),
}

struct Active<R> {
    rec: R,
    /// When the app stopped having both mic and playback streams; None while it has both.
    lost_at: Option<Instant>,
    /// Backoff this recording was started from, kept in case it dies again right away.
    start_retry: Option<Retry>,
    /// Pending retry of a failed link command.
    link_retry: Option<Retry>,
}

/// Apps without an entry are idle.
pub struct Tracker<R> {
    apps: BTreeMap<String, State<R>>,
    grace: Duration,
}

impl<R> Tracker<R> {
    /// A recording ends once its app has lacked mic or playback for at least `grace`.
    pub fn new(grace: Duration) -> Self {
        Self {
            apps: BTreeMap::new(),
            grace,
        }
    }

    pub fn awaiting_title(&self) -> bool {
        self.apps
            .values()
            .any(|s| matches!(s, State::AwaitingTitle))
    }

    pub fn is_recording(&self) -> bool {
        self.apps.values().any(|s| matches!(s, State::Recording(_)))
    }

    /// Earliest pending start or link retry.
    pub fn next_retry(&self) -> Option<Instant> {
        self.apps
            .values()
            .filter_map(|s| match s {
                State::AwaitingTitle => None,
                State::Backoff(r) => Some(r.at),
                State::Recording(a) => a.link_retry.map(|r| r.at),
            })
            .min()
    }

    pub fn next_grace_deadline(&self) -> Option<Instant> {
        self.apps
            .values()
            .filter_map(|state| match state {
                State::Recording(a) => a.lost_at?.checked_add(self.grace),
                _ => None,
            })
            .min()
    }

    /// Expire the old call before a reconnect in this wake can clear its loss timestamp.
    pub fn update<H: Host<Rec = R>>(
        &mut self,
        host: &mut H,
        apps: Option<&BTreeMap<String, AppStreams>>,
        now: Instant,
    ) {
        self.reap(host, now);
        if let Some(apps) = apps {
            self.evaluate(host, apps, now);
        }
    }

    /// Bring every app's state in line with `apps`, the current streams grouped by app.
    fn evaluate<H: Host<Rec = R>>(
        &mut self,
        host: &mut H,
        apps: &BTreeMap<String, AppStreams>,
        now: Instant,
    ) {
        self.apps.retain(|key, state| {
            let app = apps.get(key);
            let in_call = app.is_some_and(AppStreams::uses_mic_and_output);
            // Waiting and backoff states only exist while the app could be in a call.
            let State::Recording(a) = state else {
                return in_call;
            };
            // The title check is sticky once recording (the user may switch tabs).
            if in_call {
                a.lost_at = None;
            } else {
                a.lost_at.get_or_insert(now);
                a.link_retry = None;
            }
            if let Some(app) = app
                && a.link_retry.is_none_or(|r| now >= r.at)
            {
                let failed = !host.sync_links(&a.rec, app) && in_call;
                a.link_retry = failed.then(|| Retry::after_failure(a.link_retry, now));
            }
            true
        });
        for app in apps.values().filter(|a| a.uses_mic_and_output()) {
            let previous = match self.apps.get(&app.key) {
                Some(State::Recording(_)) => continue,
                Some(State::Backoff(r)) if now < r.at => continue,
                Some(State::Backoff(r)) => Some(*r),
                Some(State::AwaitingTitle) | None => None,
            };
            let state = match host.call_label(app) {
                None => State::AwaitingTitle,
                Some(label) => match host.start(app, &label) {
                    Some(rec) => State::Recording(Active {
                        rec,
                        lost_at: None,
                        start_retry: previous,
                        link_retry: None,
                    }),
                    None => State::Backoff(Retry::after_failure(previous, now)),
                },
            };
            self.apps.insert(app.key.clone(), state);
        }
    }

    /// Hand over recordings whose call ended or whose recorder died.
    fn reap<H: Host<Rec = R>>(&mut self, host: &mut H, now: Instant) {
        let grace = self.grace;
        let ended: Vec<(String, bool)> = self
            .apps
            .iter_mut()
            .filter_map(|(key, state)| {
                let State::Recording(a) = state else {
                    return None;
                };
                let died = !host.is_alive(&mut a.rec);
                (died || a.lost_at.is_some_and(|t| now.duration_since(t) >= grace))
                    .then(|| (key.clone(), died))
            })
            .collect();
        for (key, died) in ended {
            let Some(State::Recording(a)) = self.apps.remove(&key) else {
                unreachable!("collected above")
            };
            if died && a.lost_at.is_none() {
                // The call is still on: start again, backing off further if this recorder
                // was itself a recent retry.
                let previous = a
                    .start_retry
                    .filter(|r| now.duration_since(r.at) < Retry::MAX);
                self.apps.insert(
                    key.clone(),
                    State::Backoff(Retry::after_failure(previous, now)),
                );
            }
            host.finish(&key, a.rec, died);
        }
    }

    /// Give up all running recordings (shutdown).
    pub fn into_recordings(self) -> impl Iterator<Item = R> {
        self.apps.into_values().filter_map(|s| match s {
            State::Recording(a) => Some(a.rec),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRACE: Duration = Duration::from_secs(5);

    /// Scripted outside world. A recording is its start sequence number.
    #[derive(Default)]
    struct Fake {
        /// Label returned for every app; None models a browser without a call title.
        label: Option<&'static str>,
        start_fails: bool,
        link_fails: bool,
        dead: Vec<u32>,
        starts: u32,
        syncs: u32,
        finished: Vec<(String, u32, bool)>,
    }

    impl Host for Fake {
        type Rec = u32;
        fn call_label(&mut self, _: &AppStreams) -> Option<String> {
            self.label.map(String::from)
        }
        fn start(&mut self, _: &AppStreams, _: &str) -> Option<u32> {
            self.starts += 1;
            (!self.start_fails).then_some(self.starts)
        }
        fn sync_links(&mut self, _: &u32, _: &AppStreams) -> bool {
            self.syncs += 1;
            !self.link_fails
        }
        fn is_alive(&mut self, rec: &mut u32) -> bool {
            !self.dead.contains(rec)
        }
        fn finish(&mut self, key: &str, rec: u32, unexpected: bool) {
            self.finished.push((key.into(), rec, unexpected));
        }
    }

    fn streams(key: &str, mics: &[u32], players: &[u32]) -> (String, AppStreams) {
        let app = AppStreams {
            key: key.into(),
            mics: mics.into(),
            players: players.into(),
            ..Default::default()
        };
        (key.into(), app)
    }

    fn call(key: &str) -> BTreeMap<String, AppStreams> {
        BTreeMap::from([streams(key, &[1], &[2])])
    }

    fn host() -> Fake {
        Fake {
            label: Some("Call"),
            ..Default::default()
        }
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn repeated_failures_back_off_to_thirty_seconds() {
        let mut now = Instant::now();
        let mut previous = None;
        for seconds in [1, 2, 4, 8, 16, 30, 30] {
            let retry = Retry::after_failure(previous, now);
            assert_eq!(retry.at - now, secs(seconds));
            now = retry.at;
            previous = Some(retry);
        }
    }

    #[test]
    fn call_is_recorded_until_grace_expires() {
        let (mut t, mut h, t0) = (Tracker::new(GRACE), host(), Instant::now());
        // Mic only: nothing happens.
        t.evaluate(&mut h, &BTreeMap::from([streams("app", &[1], &[])]), t0);
        assert_eq!((h.starts, t.is_recording()), (0, false));

        t.evaluate(&mut h, &call("app"), t0);
        assert_eq!((h.starts, t.is_recording()), (1, true));
        // Playback drops and comes back within the grace period: same recording.
        t.evaluate(
            &mut h,
            &BTreeMap::from([streams("app", &[1], &[])]),
            t0 + secs(1),
        );
        t.reap(&mut h, t0 + secs(4));
        t.evaluate(&mut h, &call("app"), t0 + secs(4));
        t.reap(&mut h, t0 + secs(20));
        assert_eq!((h.starts, t.is_recording()), (1, true));
        // App gone entirely: ends only after the grace period, as an expected stop.
        t.evaluate(&mut h, &BTreeMap::new(), t0 + secs(20));
        t.reap(&mut h, t0 + secs(24));
        assert!(h.finished.is_empty());
        assert_eq!(t.next_grace_deadline(), Some(t0 + secs(25)));
        t.reap(&mut h, t0 + secs(25));
        assert_eq!(h.finished, [("app".into(), 1, false)]);
        assert!(!t.is_recording() && t.next_retry().is_none());
    }

    #[test]
    fn reconnect_on_a_late_wake_starts_a_new_recording() {
        let (mut t, mut h, t0) = (Tracker::new(GRACE), host(), Instant::now());
        t.update(&mut h, Some(&call("app")), t0);
        t.update(&mut h, Some(&BTreeMap::new()), t0 + secs(1));
        t.update(&mut h, Some(&call("app")), t0 + secs(7));
        assert_eq!(h.finished, [("app".into(), 1, false)]);
        assert_eq!(h.starts, 2);
        assert!(t.is_recording() && t.next_grace_deadline().is_none());
    }

    #[test]
    fn start_failure_backs_off_and_graph_noise_does_not_bypass_it() {
        let (mut t, mut h, t0) = (Tracker::<u32>::new(GRACE), host(), Instant::now());
        h.start_fails = true;
        t.evaluate(&mut h, &call("app"), t0);
        assert_eq!(t.next_retry(), Some(t0 + secs(1)));
        t.evaluate(&mut h, &call("app"), t0 + Duration::from_millis(500));
        assert_eq!(h.starts, 1);
        t.evaluate(&mut h, &call("app"), t0 + secs(1));
        assert_eq!((h.starts, t.next_retry()), (2, Some(t0 + secs(3))));
        // The call ending cancels the pending retry.
        t.evaluate(&mut h, &BTreeMap::new(), t0 + secs(2));
        assert!(t.next_retry().is_none());
        t.evaluate(&mut h, &BTreeMap::new(), t0 + secs(3));
        assert_eq!(h.starts, 2);
    }

    #[test]
    fn dead_recorder_restarts_with_backoff_that_keeps_growing_across_quick_deaths() {
        let (mut t, mut h, t0) = (Tracker::new(GRACE), host(), Instant::now());
        t.evaluate(&mut h, &call("app"), t0);
        h.dead.push(1);
        t.reap(&mut h, t0);
        assert_eq!(h.finished, [("app".into(), 1, true)]);
        assert_eq!(t.next_retry(), Some(t0 + secs(1)));
        // The restarted recorder dies at once too: the delay doubles instead of resetting.
        t.evaluate(&mut h, &call("app"), t0 + secs(1));
        h.dead.push(2);
        t.reap(&mut h, t0 + secs(1));
        assert_eq!(t.next_retry(), Some(t0 + secs(3)));
        // One that survived well past the retry starts over at one second.
        t.evaluate(&mut h, &call("app"), t0 + secs(3));
        h.dead.push(3);
        t.reap(&mut h, t0 + secs(60));
        assert_eq!(t.next_retry(), Some(t0 + secs(61)));
    }

    #[test]
    fn recorder_dying_after_the_call_ended_is_not_restarted() {
        let (mut t, mut h, t0) = (Tracker::new(GRACE), host(), Instant::now());
        t.evaluate(&mut h, &call("app"), t0);
        t.evaluate(&mut h, &BTreeMap::new(), t0 + secs(1));
        h.dead.push(1);
        t.reap(&mut h, t0 + secs(1));
        assert_eq!(h.finished, [("app".into(), 1, true)]);
        assert!(t.next_retry().is_none());
    }

    #[test]
    fn failed_link_is_retried_on_a_timer_and_cleared_on_success_or_call_loss() {
        let (mut t, mut h, t0) = (Tracker::new(GRACE), host(), Instant::now());
        t.evaluate(&mut h, &call("app"), t0);
        h.link_fails = true;
        t.evaluate(&mut h, &call("app"), t0);
        assert_eq!((h.syncs, t.next_retry()), (1, Some(t0 + secs(1))));
        // Not due yet: no command is run.
        t.evaluate(&mut h, &call("app"), t0 + Duration::from_millis(500));
        assert_eq!(h.syncs, 1);
        t.evaluate(&mut h, &call("app"), t0 + secs(1));
        assert_eq!((h.syncs, t.next_retry()), (2, Some(t0 + secs(3))));
        h.link_fails = false;
        t.evaluate(&mut h, &call("app"), t0 + secs(3));
        assert_eq!((h.syncs, t.next_retry()), (3, None));
        // A failure while the call is ending is not retried.
        h.link_fails = true;
        t.evaluate(
            &mut h,
            &BTreeMap::from([streams("app", &[1], &[])]),
            t0 + secs(4),
        );
        assert_eq!((h.syncs, t.next_retry()), (4, None));
    }

    #[test]
    fn browser_waits_for_title_then_keeps_recording_without_it() {
        let (mut t, mut h, t0) = (Tracker::new(GRACE), Fake::default(), Instant::now());
        t.evaluate(&mut h, &call("firefox"), t0);
        assert_eq!((t.awaiting_title(), h.starts), (true, 0));
        h.label = Some("Meet");
        t.evaluate(&mut h, &call("firefox"), t0 + secs(1));
        assert_eq!((t.awaiting_title(), t.is_recording()), (false, true));
        // Tab switched away: the title no longer matches, the recording continues.
        h.label = None;
        t.evaluate(&mut h, &call("firefox"), t0 + secs(2));
        t.reap(&mut h, t0 + secs(60));
        assert!(t.is_recording() && h.finished.is_empty());
        // Streams gone while still waiting for a title: back to idle.
        t.evaluate(&mut h, &call("chrome"), t0 + secs(60));
        assert!(t.awaiting_title());
        t.evaluate(&mut h, &BTreeMap::new(), t0 + secs(61));
        assert!(!t.awaiting_title());
    }

    #[test]
    fn shutdown_hands_back_only_running_recordings() {
        let (mut t, mut h, t0) = (Tracker::new(GRACE), host(), Instant::now());
        let mut apps = call("a");
        apps.extend(call("b"));
        t.evaluate(&mut h, &apps, t0);
        h.dead.push(1);
        t.reap(&mut h, t0);
        assert_eq!(t.into_recordings().collect::<Vec<_>>(), [2]);
    }
}

//! Docker events wake the daemon planner. They never delete anything.
//!
//! The event stream is a trigger only. Ownership, protection, age, and
//! authorization stay in the existing plan and executor path. A burst of
//! events becomes one wake after a quiet debounce. The configured interval
//! remains the backstop when events never go quiet.

use bollard::models::{EventMessage, EventMessageTypeEnum};
use bollard::query_parameters::EventsOptions;
use bollard::Docker;
use futures_util::StreamExt;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// Quiet time required after the last Docker event before a wake.
pub const DEFAULT_EVENT_DEBOUNCE: Duration = Duration::from_millis(500);

/// Pause between a dropped event stream and the next connect attempt.
pub const EVENT_RECONNECT_BACKOFF: Duration = Duration::from_secs(1);

/// How long a new event stream must stay open, once Docker answers, to count as
/// live. Docker's client reports a refused stream only through the stream.
const EVENT_STREAM_PROOF: Duration = Duration::from_millis(250);

/// Why the daemon left its wait and will run one planner pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonWake {
    Interval,
    Event { events: u64, reconnects: u64 },
    Reload,
    Terminate,
}

/// Coalesced Docker-event and reconnect ticks.
pub struct EventInbox {
    events: AtomicU64,
    reconnects: AtomicU64,
    notify: Notify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct TickCounts {
    events: u64,
    reconnects: u64,
}

impl EventInbox {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            events: AtomicU64::new(0),
            reconnects: AtomicU64::new(0),
            notify: Notify::new(),
        })
    }

    pub fn record_event(&self) {
        self.events.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_one();
    }

    pub fn record_reconnect(&self) {
        self.reconnects.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_one();
    }

    fn take(&self) -> TickCounts {
        TickCounts {
            events: self.events.swap(0, Ordering::SeqCst),
            reconnects: self.reconnects.swap(0, Ordering::SeqCst),
        }
    }

    async fn notified(&self) {
        self.notify.notified().await;
    }
}

/// Whether an event can change what the planner would decide.
///
/// This is an allowlist because Docker reports far more than changes. Every
/// container healthcheck emits three `exec_*` events, and the maid's own
/// build-cache prunes emit `builder prune` even when they free nothing, so an
/// unfiltered stream makes each pass wake the next one.
fn wakes_planner(event: &EventMessage) -> bool {
    let (Some(kind), Some(action)) = (event.typ, event.action.as_deref()) else {
        return false;
    };
    match kind {
        EventMessageTypeEnum::CONTAINER => matches!(
            action,
            "create" | "start" | "stop" | "die" | "pause" | "unpause" | "rename" | "destroy"
        ),
        EventMessageTypeEnum::IMAGE => matches!(
            action,
            "create" | "pull" | "load" | "import" | "tag" | "untag" | "delete"
        ),
        EventMessageTypeEnum::VOLUME => matches!(action, "create" | "destroy"),
        EventMessageTypeEnum::NETWORK => {
            matches!(
                action,
                "create" | "connect" | "disconnect" | "destroy" | "remove"
            )
        }
        _ => false,
    }
}

/// Follow the local Docker event stream and count changes that matter.
///
/// Only the event type and action are read. Labels, state, and actor identity
/// are not, so this path cannot infer ownership or inspect liveness.
#[must_use]
pub fn spawn_docker_event_listener(inbox: Arc<EventInbox>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(listen_event_streams(
        inbox,
        connect_docker_event_stream,
        EVENT_RECONNECT_BACKOFF,
    ))
}

/// Resolves only once the stream is live, so a caller may treat success as a
/// real connection.
async fn connect_docker_event_stream(
) -> Result<impl futures_util::Stream<Item = Result<(), ()>> + Unpin, ()> {
    let docker = Docker::connect_with_defaults().map_err(|_| ())?;
    let events = docker.events(None::<EventsOptions>).filter_map(|item| {
        std::future::ready(match item {
            Ok(event) => wakes_planner(&event).then_some(Ok(())),
            Err(_) => Some(Err(())),
        })
    });
    let engine_answers = async move {
        docker.ping().await.map_err(|_| ())?;
        tokio::time::sleep(EVENT_STREAM_PROOF).await;
        Ok(())
    };
    confirm_live(events, engine_answers).await
}

/// Return `stream` once it yields an event or outlasts `proof`, whichever is
/// first. A stream that fails or ends before then was never live.
async fn confirm_live<S>(
    stream: S,
    proof: impl Future<Output = Result<(), ()>>,
) -> Result<impl futures_util::Stream<Item = Result<(), ()>> + Unpin, ()>
where
    S: futures_util::Stream<Item = Result<(), ()>> + Unpin,
{
    let mut stream = stream.peekable();
    let first = tokio::select! {
        biased;
        first = std::pin::Pin::new(&mut stream).peek() => first.copied().unwrap_or(Err(())),
        proven = proof => proven,
    };
    first.map(|()| stream)
}

async fn listen_event_streams<S, F, Fut>(inbox: Arc<EventInbox>, mut connect: F, backoff: Duration)
where
    S: futures_util::Stream<Item = Result<(), ()>> + Unpin,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<S, ()>>,
{
    // Any earlier attempt, failed or dropped, may have hidden changes from the
    // passes that ran meanwhile.
    let mut attempted = false;
    loop {
        if let Ok(mut stream) = connect().await {
            if attempted {
                inbox.record_reconnect();
            }
            while let Some(Ok(())) = stream.next().await {
                inbox.record_event();
            }
        }
        attempted = true;
        tokio::time::sleep(backoff).await;
    }
}

/// Wait until the interval, a debounced event burst, or `extra` (signals).
///
/// Events that arrive during the previous pass sit in `inbox` and start the
/// debounce as soon as this wait begins. A flood that never goes quiet still
/// wakes at `interval`; those ticks are dropped because the planner inventories
/// the whole daemon on every pass.
pub async fn next_wake<F>(
    inbox: &EventInbox,
    interval: Duration,
    debounce: Duration,
    extra: F,
) -> DaemonWake
where
    F: Future<Output = DaemonWake>,
{
    tokio::pin!(extra);
    let interval_deadline = Instant::now() + interval;
    let mut pending = inbox.take();
    let mut debounce_deadline = nonempty_deadline(pending, debounce);

    loop {
        let now = Instant::now();
        if now >= interval_deadline {
            return DaemonWake::Interval;
        }
        if let Some(deadline) = debounce_deadline {
            if now >= deadline && pending.has_ticks() {
                return DaemonWake::Event {
                    events: pending.events,
                    reconnects: pending.reconnects,
                };
            }
        }

        let sleep_until = match debounce_deadline {
            Some(deadline) => deadline.min(interval_deadline),
            None => interval_deadline,
        };

        tokio::select! {
            other = &mut extra => return other,
            () = inbox.notified() => {
                pending.add(inbox.take());
                debounce_deadline = nonempty_deadline(pending, debounce);
            }
            () = tokio::time::sleep_until(sleep_until) => {}
        }
    }
}

impl TickCounts {
    fn has_ticks(self) -> bool {
        self.events > 0 || self.reconnects > 0
    }

    fn add(&mut self, other: Self) {
        self.events = self.events.saturating_add(other.events);
        self.reconnects = self.reconnects.saturating_add(other.reconnects);
    }
}

fn nonempty_deadline(pending: TickCounts, debounce: Duration) -> Option<Instant> {
    pending.has_ticks().then(|| Instant::now() + debounce)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{stream, StreamExt};
    use std::future::pending;
    use std::sync::atomic::AtomicUsize;

    async fn wake(inbox: &EventInbox, interval: Duration, debounce: Duration) -> DaemonWake {
        next_wake(inbox, interval, debounce, pending()).await
    }

    fn event(kind: EventMessageTypeEnum, action: &str) -> EventMessage {
        EventMessage {
            typ: Some(kind),
            action: Some(action.to_owned()),
            ..EventMessage::default()
        }
    }

    #[test]
    fn inventory_changes_wake_the_planner() {
        for (kind, action) in [
            (EventMessageTypeEnum::CONTAINER, "stop"),
            (EventMessageTypeEnum::CONTAINER, "die"),
            (EventMessageTypeEnum::CONTAINER, "destroy"),
            (EventMessageTypeEnum::IMAGE, "untag"),
            (EventMessageTypeEnum::VOLUME, "create"),
            (EventMessageTypeEnum::NETWORK, "disconnect"),
        ] {
            assert!(wakes_planner(&event(kind, action)), "{kind} {action}");
        }
    }

    #[test]
    fn events_that_change_no_decision_do_not_wake_the_planner() {
        for (kind, action) in [
            (EventMessageTypeEnum::BUILDER, "prune"),
            (EventMessageTypeEnum::CONTAINER, "exec_create: /bin/true"),
            (EventMessageTypeEnum::CONTAINER, "exec_start: /bin/true"),
            (EventMessageTypeEnum::CONTAINER, "exec_die"),
            (EventMessageTypeEnum::CONTAINER, "health_status: healthy"),
            (EventMessageTypeEnum::VOLUME, "mount"),
        ] {
            assert!(!wakes_planner(&event(kind, action)), "{kind} {action}");
        }
        assert!(!wakes_planner(&EventMessage::default()));
    }

    #[tokio::test]
    async fn a_burst_of_events_is_one_wake() {
        let inbox = EventInbox::new();
        let waiter = inbox.clone();
        let handle = tokio::spawn(async move {
            wake(
                &waiter,
                Duration::from_millis(400),
                Duration::from_millis(30),
            )
            .await
        });

        for _ in 0..20 {
            inbox.record_event();
        }
        assert_eq!(
            handle.await.expect("join waiter"),
            DaemonWake::Event {
                events: 20,
                reconnects: 0
            }
        );
    }

    #[tokio::test]
    async fn events_that_keep_arriving_reset_the_debounce() {
        let inbox = EventInbox::new();
        let waiter = inbox.clone();
        let handle = tokio::spawn(async move {
            wake(
                &waiter,
                Duration::from_millis(400),
                Duration::from_millis(40),
            )
            .await
        });

        inbox.record_event();
        tokio::time::sleep(Duration::from_millis(20)).await;
        inbox.record_event();
        assert_eq!(
            handle.await.expect("join waiter"),
            DaemonWake::Event {
                events: 2,
                reconnects: 0
            }
        );
    }

    #[tokio::test]
    async fn quiet_hosts_wake_on_the_interval() {
        let inbox = EventInbox::new();
        assert_eq!(
            wake(&inbox, Duration::from_millis(20), Duration::from_millis(50)).await,
            DaemonWake::Interval
        );
    }

    #[tokio::test]
    async fn a_flood_that_never_goes_quiet_still_hits_the_interval() {
        let inbox = EventInbox::new();
        let waiter = inbox.clone();
        let handle = tokio::spawn(async move {
            wake(
                &waiter,
                Duration::from_millis(60),
                Duration::from_millis(40),
            )
            .await
        });

        let pumper = inbox.clone();
        tokio::spawn(async move {
            loop {
                pumper.record_event();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });

        assert_eq!(handle.await.expect("join waiter"), DaemonWake::Interval);
    }

    #[tokio::test]
    async fn reconnects_coalesce_with_events_into_one_wake() {
        let inbox = EventInbox::new();
        let waiter = inbox.clone();
        let handle = tokio::spawn(async move {
            wake(
                &waiter,
                Duration::from_millis(400),
                Duration::from_millis(20),
            )
            .await
        });

        inbox.record_event();
        inbox.record_reconnect();
        inbox.record_event();
        assert_eq!(
            handle.await.expect("join waiter"),
            DaemonWake::Event {
                events: 2,
                reconnects: 1
            }
        );
    }

    #[tokio::test]
    async fn extra_signal_wins_over_a_pending_debounce() {
        let inbox = EventInbox::new();
        inbox.record_event();
        let wake = next_wake(
            &inbox,
            Duration::from_secs(30),
            Duration::from_millis(500),
            async { DaemonWake::Terminate },
        )
        .await;
        assert_eq!(wake, DaemonWake::Terminate);
    }

    #[tokio::test]
    async fn only_a_stream_that_outlasts_the_proof_or_yields_is_live() {
        let proven = || std::future::ready(Ok(()));
        let unproven = || std::future::ready(Err(()));
        let refused = stream::iter([Err(())]).boxed();
        let ended = stream::empty().boxed();
        let quiet = || stream::pending().boxed();

        assert!(confirm_live(refused, proven()).await.is_err());
        assert!(confirm_live(ended, proven()).await.is_err());
        assert!(confirm_live(quiet(), unproven()).await.is_err());
        assert!(confirm_live(quiet(), proven()).await.is_ok());

        let mut live = confirm_live(stream::iter([Ok(())]).boxed(), pending())
            .await
            .expect("a stream with an event is live");
        assert_eq!(live.next().await, Some(Ok(())), "the event is not lost");
    }

    #[tokio::test]
    async fn failed_attempts_record_nothing_until_a_stream_is_live() {
        let inbox = EventInbox::new();
        let connects = Arc::new(AtomicUsize::new(0));
        let factory_connects = connects.clone();
        let handle = tokio::spawn(listen_event_streams(
            inbox.clone(),
            move || {
                let n = factory_connects.fetch_add(1, Ordering::SeqCst);
                std::future::ready(if n < 5 {
                    Err(())
                } else {
                    Ok(stream::pending().boxed())
                })
            },
            Duration::from_millis(1),
        ));

        tokio::time::timeout(Duration::from_secs(5), inbox.notified())
            .await
            .expect("the live stream is reported");
        assert_eq!(connects.load(Ordering::SeqCst), 6);
        assert_eq!(inbox.take().reconnects, 1);
        handle.abort();
    }

    #[tokio::test]
    async fn a_second_successful_stream_records_one_reconnect() {
        let inbox = EventInbox::new();
        let connects = Arc::new(AtomicUsize::new(0));
        let factory_connects = connects.clone();
        let handle = tokio::spawn(listen_event_streams(
            inbox.clone(),
            move || {
                let n = factory_connects.fetch_add(1, Ordering::SeqCst);
                async move {
                    match n {
                        0 => Ok(stream::iter([Ok(())]).boxed()),
                        1 => Ok(stream::pending().boxed()),
                        _ => Err(()),
                    }
                }
            },
            Duration::from_millis(10),
        ));

        let deadline = Instant::now() + Duration::from_millis(200);
        loop {
            let seen = TickCounts {
                events: inbox.events.load(Ordering::SeqCst),
                reconnects: inbox.reconnects.load(Ordering::SeqCst),
            };
            if seen.events == 1 && seen.reconnects == 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "did not observe reconnect tick: events={} reconnects={}",
                seen.events,
                seen.reconnects
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(connects.load(Ordering::SeqCst) >= 2);
        handle.abort();
    }
}

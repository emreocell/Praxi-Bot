//! What every bridge does with the daemon's owner notices, so Telegram and Discord behave the
//! same: follow the notice stream (reconnecting, without losing or repeating a notice), and
//! remember the newest open question so `/answer` has something to answer.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use channel_api::notice::{NoticeKind, OwnerNotice};
use futures::future::BoxFuture;
use futures_util::StreamExt;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::daemon_client::{DaemonClient, NoticeEvent};

/// Longest wait between two connection attempts.
const MAX_RECONNECT: Duration = Duration::from_secs(30);
/// A notice the handler keeps refusing for this long is given up on, so one that can never be
/// shown (a message the chat service rejects for good) does not hold back every later one. A
/// plain outage is far shorter than this and loses nothing.
const GIVE_UP_AFTER: Duration = Duration::from_secs(60 * 60);
/// Notices the book keeps.
const BOOK_MAX: usize = 32;

/// Follow the daemon's owner-notice stream until `cancel`, calling `on_notice` for each notice
/// in order. `on_notice` says whether the notice was handled (shown, or deliberately not shown:
/// nobody to show it to).
///
/// * A handled notice is acknowledged to the daemon (`ack_notice`), and only then does the
///   daemon's delivery cursor for this bridge move. The daemon never counts "the event was
///   written to the connection": it may sit in a buffer when either side dies. A failed
///   acknowledgement costs a duplicate after a restart, never a lost notice.
/// * A notice the handler could not handle is neither acknowledged nor skipped: the stream is
///   reopened after a growing wait and the notice comes again, with all that follows it. After
///   [`GIVE_UP_AFTER`] of refusals it is given up on.
/// * A dropped connection is reopened with the last `seq` handled, so a notice pushed in between
///   is replayed once. Before the first notice the daemon decides what a (re)connecting bridge
///   has not acknowledged yet, from the delivery cursor it keeps for it.
///
/// `retry` is the first wait after a failed connection (it doubles up to 30 s).
pub async fn follow_notices<F>(
    client: Arc<dyn DaemonClient>,
    cancel: CancellationToken,
    retry: Duration,
    mut on_notice: F,
) where
    F: FnMut(OwnerNotice) -> BoxFuture<'static, bool> + Send,
{
    let mut after: Option<u64> = None;
    let mut failures = 0u32;
    // The notice the handler refused, since when, and how often in a row.
    let mut refused: Option<(u64, tokio::time::Instant, u32)> = None;
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let subscribed = tokio::select! {
            () = cancel.cancelled() => return,
            r = client.subscribe_notices(after) => r,
        };
        match subscribed {
            Ok(mut stream) => {
                failures = 0;
                loop {
                    let ev = tokio::select! {
                        () = cancel.cancelled() => return,
                        ev = stream.next() => ev,
                    };
                    match ev {
                        None | Some(NoticeEvent::Lagged) => break,
                        // Not a cursor: the newest `seq` says nothing of the replay that comes
                        // after it. A connection that drops before the replay arrived must ask
                        // again as before, so only a notice that was handled moves `after`.
                        Some(NoticeEvent::Hello { .. }) => {}
                        Some(NoticeEvent::Notice(n)) => {
                            let seq = n.seq;
                            if on_notice(*n).await {
                                refused = None;
                                after = Some(after.map_or(seq, |a| a.max(seq)));
                                // The notice is shown; if the daemon does not hear of it the
                                // worst case is a repeat after a restart.
                                let _ = client.ack_notice(seq).await;
                                continue;
                            }
                            let (_, since, times) = match refused {
                                Some((s, since, times)) if s == seq => (s, since, times + 1),
                                _ => (seq, tokio::time::Instant::now(), 1),
                            };
                            if since.elapsed() >= GIVE_UP_AFTER {
                                // Never acknowledged: only a later notice's acknowledgement
                                // moves the daemon's cursor past it.
                                refused = None;
                                after = Some(after.map_or(seq, |a| a.max(seq)));
                                continue;
                            }
                            refused = Some((seq, since, times));
                            break;
                        }
                    }
                }
            }
            Err(_) => failures = failures.saturating_add(1),
        }
        let streak = failures.max(refused.map_or(0, |(_, _, times)| times));
        let shift = streak.saturating_sub(1).min(8);
        let wait = retry.saturating_mul(1u32 << shift).min(MAX_RECONNECT);
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(wait) => {}
        }
    }
}

struct Entry {
    notice: OwnerNotice,
    /// Whom the notice was shown to (a Telegram user id, a Discord user id): nobody else can
    /// answer or retry it through this bridge.
    owner: String,
    answered: bool,
}

/// The newest notices a bridge showed, so `/answer` knows which question list it answers and
/// whose it is.
#[derive(Default)]
pub struct NoticeBook {
    items: Mutex<VecDeque<Entry>>,
}

impl NoticeBook {
    /// Remember a notice that was shown to `owner`.
    pub fn remember(&self, notice: &OwnerNotice, owner: &str) {
        let mut items = self.items.lock();
        items.push_back(Entry {
            notice: notice.clone(),
            owner: owner.to_owned(),
            answered: false,
        });
        while items.len() > BOOK_MAX {
            items.pop_front();
        }
    }

    /// The newest blocked notice shown to `owner` that still has questions nobody answered.
    #[must_use]
    pub fn open_question(&self, owner: &str) -> Option<OwnerNotice> {
        self.items
            .lock()
            .iter()
            .rev()
            .find(|e| {
                e.owner == owner
                    && !e.answered
                    && e.notice.kind == NoticeKind::Blocked
                    && !e.notice.questions.is_empty()
            })
            .map(|e| e.notice.clone())
    }

    /// Forget everything (a replacement owner must not inherit open questions).
    pub fn clear(&self) {
        self.items.lock().clear();
    }

    /// The questions of `id`, shown to `owner`, were taken.
    pub fn mark_answered(&self, id: &str, owner: &str) {
        for e in self
            .items
            .lock()
            .iter_mut()
            .filter(|e| e.notice.id == id && e.owner == owner)
        {
            e.answered = true;
        }
    }

    /// Whether `id` is a notice this bridge showed to `owner` (a retry button may only name one).
    #[must_use]
    pub fn knows(&self, id: &str, owner: &str) -> bool {
        self.items
            .lock()
            .iter()
            .any(|e| e.notice.id == id && e.owner == owner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use channel_api::notice::{NoticeItem, NoticeSource};
    use futures::stream::BoxStream;

    use crate::daemon_client::{
        ApprovalDecision, ApprovalScope, BotSummary, ChatSummary, DaemonStatus, SendOutcome,
    };
    use crate::error::{Result, TelegramError};
    use protocol::{BotId, ChatId, Envelope, RunId, ToolCallId};

    pub(crate) fn notice(seq: u64, kind: NoticeKind) -> OwnerNotice {
        OwnerNotice {
            seq,
            id: format!("00000000-0000-0000-0000-{seq:012}"),
            at_ms: 1,
            kind,
            source: NoticeSource::Mission,
            title: "Backlinks".into(),
            bot_name: "Scout".into(),
            bot_id: None,
            mission_id: Some("m".into()),
            run_id: None,
            chat_id: None,
            reason: None,
            progress: None,
            done: vec![],
            failed: vec![],
            questions: vec![],
            app_only: vec![],
            can_retry: false,
            late: false,
        }
    }

    /// Each `subscribe_notices` call pops the next scripted connection.
    struct Scripted {
        connections: Mutex<VecDeque<Result<Vec<NoticeEvent>>>>,
        afters: Mutex<Vec<Option<u64>>>,
        /// What happened, in order: `handle N` (the handler ran) and `ack N`.
        log: Arc<Mutex<Vec<String>>>,
    }

    impl Scripted {
        fn new(connections: Vec<Result<Vec<NoticeEvent>>>) -> Arc<Self> {
            Arc::new(Self {
                connections: Mutex::new(connections.into()),
                afters: Mutex::new(vec![]),
                log: Arc::default(),
            })
        }
    }

    #[async_trait]
    impl DaemonClient for Scripted {
        async fn list_bots(&self) -> Result<Vec<BotSummary>> {
            Ok(vec![])
        }
        async fn create_chat(&self, _: BotId, _: Option<&str>) -> Result<ChatSummary> {
            Err(TelegramError::Daemon("unused".into()))
        }
        async fn send_message(&self, _: ChatId, _: &str) -> Result<SendOutcome> {
            Err(TelegramError::Daemon("unused".into()))
        }
        async fn decide_approval(
            &self,
            _: ToolCallId,
            _: ApprovalDecision,
            _: ApprovalScope,
            _: Option<&str>,
        ) -> Result<()> {
            Ok(())
        }
        async fn answer_question(&self, _: ToolCallId, _: &str) -> Result<()> {
            Ok(())
        }
        async fn cancel_run(&self, _: RunId) -> Result<()> {
            Ok(())
        }
        async fn status(&self) -> Result<DaemonStatus> {
            Err(TelegramError::Daemon("unused".into()))
        }
        async fn subscribe_run(&self, _: RunId) -> Result<BoxStream<'static, Envelope>> {
            Ok(Box::pin(futures::stream::empty()))
        }
        async fn ack_notice(&self, seq: u64) -> Result<()> {
            self.log.lock().push(format!("ack {seq}"));
            Ok(())
        }
        async fn subscribe_notices(
            &self,
            after: Option<u64>,
        ) -> Result<BoxStream<'static, NoticeEvent>> {
            self.afters.lock().push(after);
            match self.connections.lock().pop_front() {
                Some(Ok(events)) => Ok(Box::pin(futures::stream::iter(events))),
                Some(Err(e)) => Err(e),
                None => Ok(Box::pin(futures::stream::pending())),
            }
        }
    }

    #[tokio::test]
    async fn a_dropped_connection_reconnects_with_the_last_seq_and_repeats_nothing() {
        let client = Arc::new(Scripted {
            connections: Mutex::new(VecDeque::from([
                Ok(vec![
                    NoticeEvent::Hello { latest_seq: 4 },
                    NoticeEvent::Notice(Box::new(notice(5, NoticeKind::Finished))),
                ]),
                Err(TelegramError::Daemon("down".into())),
                Ok(vec![
                    NoticeEvent::Hello { latest_seq: 6 },
                    NoticeEvent::Notice(Box::new(notice(6, NoticeKind::Blocked))),
                    NoticeEvent::Lagged,
                ]),
            ])),
            afters: Mutex::new(vec![]),
            log: Arc::default(),
        });
        let seen = Arc::new(Mutex::new(Vec::<u64>::new()));
        let cancel = CancellationToken::new();
        let task = {
            let (client, cancel, seen) = (client.clone(), cancel.clone(), seen.clone());
            tokio::spawn(async move {
                follow_notices(client, cancel, Duration::from_millis(5), move |n| {
                    let seen = seen.clone();
                    Box::pin(async move {
                        seen.lock().push(n.seq);
                        true
                    })
                })
                .await;
            })
        };
        for _ in 0..200 {
            if client.afters.lock().len() >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cancel.cancel();
        task.await.unwrap();
        assert_eq!(*seen.lock(), vec![5, 6], "every notice once, in order");
        let afters = client.afters.lock().clone();
        assert_eq!(
            &afters[..4],
            &[None, Some(5), Some(5), Some(6)],
            "a new bridge starts fresh, then always asks after the last seq"
        );
    }

    const SHORT: Duration = Duration::from_secs(20);

    /// Run `follow_notices` on `client` until `done` says the log is complete (or 20 s pass).
    async fn follow_until(
        client: &Arc<Scripted>,
        refuse: impl Fn(u64, u32) -> bool + Send + 'static,
        done: impl Fn(&[String]) -> bool,
        limit: Duration,
    ) {
        let cancel = CancellationToken::new();
        let attempts = Arc::new(Mutex::new(std::collections::HashMap::<u64, u32>::new()));
        let task = {
            let (client, cancel) = (client.clone(), cancel.clone());
            tokio::spawn(async move {
                let log = client.log.clone();
                let dyn_client: Arc<dyn DaemonClient> = client;
                follow_notices(dyn_client, cancel, Duration::from_millis(5), move |n| {
                    let (log, attempts) = (log.clone(), attempts.clone());
                    let tries = {
                        let mut a = attempts.lock();
                        let t = a.entry(n.seq).or_insert(0);
                        *t += 1;
                        *t
                    };
                    let refused = refuse(n.seq, tries);
                    Box::pin(async move {
                        // (a handler that takes a moment: the acknowledgement must wait for it)
                        tokio::time::sleep(Duration::from_millis(2)).await;
                        log.lock().push(format!(
                            "{} {}",
                            if refused { "refuse" } else { "handle" },
                            n.seq
                        ));
                        !refused
                    })
                })
                .await;
            })
        };
        let began = tokio::time::Instant::now();
        let step = (limit / 2000).max(Duration::from_millis(5));
        while began.elapsed() < limit && !done(&client.log.lock()) {
            tokio::time::sleep(step).await;
        }
        cancel.cancel();
        task.await.unwrap();
    }

    fn hello_and(seqs: &[u64]) -> Vec<NoticeEvent> {
        let mut events = vec![NoticeEvent::Hello { latest_seq: 9 }];
        events.extend(
            seqs.iter()
                .map(|s| NoticeEvent::Notice(Box::new(notice(*s, NoticeKind::Finished)))),
        );
        events
    }

    #[tokio::test]
    async fn a_notice_is_acknowledged_only_after_it_was_handled() {
        let client = Scripted::new(vec![Ok(hello_and(&[5, 6]))]);
        follow_until(&client, |_, _| false, |l| l.len() >= 4, SHORT).await;
        assert_eq!(
            *client.log.lock(),
            vec!["handle 5", "ack 5", "handle 6", "ack 6"],
            "each acknowledgement follows its notice, in order"
        );
    }

    #[tokio::test]
    async fn a_notice_the_handler_could_not_show_is_not_acknowledged_and_comes_again() {
        // Notice 5 is shown, notice 6 fails once (the chat service is down for a moment).
        let client = Scripted::new(vec![Ok(hello_and(&[5, 6, 7])), Ok(hello_and(&[6, 7]))]);
        follow_until(
            &client,
            |seq, tries| seq == 6 && tries == 1,
            |l| l.contains(&"ack 7".to_owned()),
            SHORT,
        )
        .await;
        assert_eq!(
            *client.log.lock(),
            vec![
                "handle 5", "ack 5", "refuse 6", // 7 is not handled before 6 is
                "handle 6", "ack 6", "handle 7", "ack 7"
            ]
        );
        let afters = client.afters.lock().clone();
        assert_eq!(
            &afters[..2],
            &[None, Some(5)],
            "the reconnect asks after the last notice that was handled, not the failed one"
        );
    }

    #[tokio::test]
    async fn a_first_notice_that_fails_is_asked_for_again_without_a_cursor() {
        let client = Scripted::new(vec![Ok(hello_and(&[5])), Ok(hello_and(&[5]))]);
        follow_until(
            &client,
            |_, tries| tries == 1,
            |l| l.contains(&"ack 5".to_owned()),
            SHORT,
        )
        .await;
        assert_eq!(*client.log.lock(), vec!["refuse 5", "handle 5", "ack 5"]);
        assert_eq!(&client.afters.lock()[..2], &[None, None]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_notice_that_can_never_be_shown_does_not_hold_back_the_next_ones_for_ever() {
        // Notice 5 is refused every time; 6 would be fine. Many connections (a few seconds apart
        // with this test's retry delay): after an hour of refusals 5 is given up on and 6 gets
        // through.
        let connections = (0..8000).map(|_| Ok(hello_and(&[5, 6]))).collect();
        let client = Scripted::new(connections);
        follow_until(
            &client,
            |seq, _| seq == 5,
            |l| l.contains(&"ack 6".to_owned()),
            Duration::from_secs(4 * 60 * 60),
        )
        .await;
        let log = client.log.lock().clone();
        assert!(log.len() > 100, "it was retried many times: {}", log.len());
        assert!(
            log.contains(&"ack 6".to_owned()),
            "the next notice got through"
        );
        assert!(
            !log.contains(&"ack 5".to_owned()),
            "a given-up notice is never acknowledged"
        );
        assert!(!log.contains(&"handle 5".to_owned()));
    }

    #[tokio::test]
    async fn a_connection_dropped_after_hello_does_not_skip_the_replay() {
        // The daemon says "latest 9" and would replay 7..=9, but the connection breaks first.
        let client = Arc::new(Scripted {
            connections: Mutex::new(VecDeque::from([
                Ok(vec![NoticeEvent::Hello { latest_seq: 9 }]),
                Ok(vec![
                    NoticeEvent::Hello { latest_seq: 9 },
                    NoticeEvent::Notice(Box::new(notice(7, NoticeKind::Finished))),
                    NoticeEvent::Notice(Box::new(notice(9, NoticeKind::Failed))),
                ]),
            ])),
            afters: Mutex::new(vec![]),
            log: Arc::default(),
        });
        let seen = Arc::new(Mutex::new(Vec::<u64>::new()));
        let cancel = CancellationToken::new();
        let task = {
            let (client, cancel, seen) = (client.clone(), cancel.clone(), seen.clone());
            tokio::spawn(async move {
                follow_notices(client, cancel, Duration::from_millis(5), move |n| {
                    let seen = seen.clone();
                    Box::pin(async move {
                        seen.lock().push(n.seq);
                        true
                    })
                })
                .await;
            })
        };
        for _ in 0..200 {
            if client.afters.lock().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cancel.cancel();
        task.await.unwrap();
        assert_eq!(*seen.lock(), vec![7, 9]);
        let afters = client.afters.lock().clone();
        assert_eq!(
            &afters[..3],
            &[None, None, Some(9)],
            "Hello is not a cursor: the reconnect asks again as a fresh bridge"
        );
    }

    #[test]
    fn the_book_offers_the_newest_open_question_and_forgets_answered_ones() {
        let book = NoticeBook::default();
        assert!(book.open_question("me").is_none());
        let mut a = notice(1, NoticeKind::Blocked);
        a.questions = vec![NoticeItem {
            key: "k".into(),
            title: "t".into(),
            text: None,
        }];
        let mut b = notice(2, NoticeKind::Blocked);
        b.questions = a.questions.clone();
        let done = notice(3, NoticeKind::Finished);
        for n in [&a, &b, &done] {
            book.remember(n, "me");
        }
        assert_eq!(
            book.open_question("me").unwrap().id,
            b.id,
            "newest question first"
        );
        book.mark_answered(&b.id, "me");
        assert_eq!(book.open_question("me").unwrap().id, a.id);
        book.mark_answered(&a.id, "me");
        assert!(book.open_question("me").is_none());
        assert!(book.knows(&done.id, "me") && !book.knows("nope", "me"));
    }

    #[test]
    fn a_notice_belongs_to_the_user_it_was_shown_to() {
        let book = NoticeBook::default();
        let mut a = notice(1, NoticeKind::Blocked);
        a.questions = vec![NoticeItem {
            key: "k".into(),
            title: "t".into(),
            text: None,
        }];
        book.remember(&a, "alice");
        assert!(book.open_question("bob").is_none());
        assert!(!book.knows(&a.id, "bob"));
        book.mark_answered(&a.id, "bob");
        assert!(
            book.open_question("alice").is_some(),
            "someone else's answer closes nothing"
        );
        assert!(book.knows(&a.id, "alice"));
    }
}

//! Chat replies that outlive the socket that asked for them
//!
//! A phone drops its connection whenever the app leaves the screen, so a turn
//! runs in a task of its own and records every frame it produces. A socket
//! only follows a turn: closing it stops nothing, and a client that comes
//! back names the turn to get everything it missed. Turns are kept in memory
//! for a day, always under the user and conversation they ran as

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;

use super::websocket::{WsOutgoing, turn_broke_off};

/// How long a finished turn can still be picked up
const KEEP_FINISHED: Duration = Duration::from_secs(24 * 60 * 60);

/// Most finished turns kept at once, oldest dropped first
const MAX_FINISHED: usize = 200;

/// How often a waiting client hears that its turn is still running, which
/// also keeps proxies from closing a quiet connection
const HEARTBEAT: Duration = Duration::from_secs(20);

/// Which turn, and who may follow it
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TurnKey {
    /// The user the turn runs as
    pub user: String,
    pub conversation: String,
    /// Chosen by the client, so it can ask for the turn again
    pub turn: String,
}

/// One turn's frames so far
#[derive(Default)]
struct Log {
    frames: Vec<WsOutgoing>,
    finished_at: Option<Instant>,
}

/// A turn, running or finished
pub(crate) struct Turn {
    log: Mutex<Log>,
    changed: watch::Sender<()>,
    task: Mutex<Option<AbortHandle>>,
    /// Cancelled when the user stops the reply
    stop: CancellationToken,
}

/// Lock, taking over from a holder that panicked
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Turn {
    fn new() -> Self {
        Self {
            log: Mutex::default(),
            changed: watch::Sender::new(()),
            task: Mutex::default(),
            stop: CancellationToken::new(),
        }
    }

    fn push(&self, frame: WsOutgoing) {
        lock(&self.log).frames.push(frame);
        self.changed.send_replace(());
    }

    /// Mark the turn over. One that stopped without an outcome (it panicked
    /// or was ended) gets an error, so nobody waits on it forever
    fn finish(&self) {
        {
            let mut log = lock(&self.log);
            if !log.frames.last().is_some_and(WsOutgoing::ends_turn) {
                log.frames.push(turn_broke_off());
            }
            log.finished_at = Some(Instant::now());
        }
        self.changed.send_replace(());
    }

    fn finished_at(&self) -> Option<Instant> {
        lock(&self.log).finished_at
    }

    /// The frames after the first `seen`, and whether the turn is over
    fn since(&self, seen: usize) -> (Vec<WsOutgoing>, bool) {
        let log = lock(&self.log);
        (
            log.frames.get(seen..).unwrap_or_default().to_vec(),
            log.finished_at.is_some(),
        )
    }

    /// Wait for the turn to be over
    async fn finished(&self) {
        let mut changed = self.changed.subscribe();
        while self.finished_at().is_none() {
            if changed.changed().await.is_err() {
                return;
            }
        }
    }

    /// Send a client everything the turn has produced and will produce,
    /// until the turn is over or the client is gone
    pub(crate) async fn follow(&self, client: &mpsc::Sender<WsOutgoing>) {
        let mut changed = self.changed.subscribe();
        let mut heartbeat =
            tokio::time::interval_at(tokio::time::Instant::now() + HEARTBEAT, HEARTBEAT);
        let mut seen = 0;
        loop {
            let (frames, finished) = self.since(seen);
            seen += frames.len();
            for frame in frames {
                if client.send(frame).await.is_err() {
                    return;
                }
            }
            if finished {
                return;
            }
            tokio::select! {
                changed = changed.changed() => if changed.is_err() { return },
                _ = heartbeat.tick() => {
                    let waiting = WsOutgoing::Progress {
                        label: "thinking".to_string(),
                        percent: None,
                    };
                    if client.send(waiting).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

/// Marks its turn over however the turn's task ends
struct FinishOnDrop(Arc<Turn>);

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        self.0.finish();
    }
}

/// Every chat turn that is running or can still be picked up
#[derive(Clone, Default)]
pub struct ChatTurns(Arc<Mutex<HashMap<TurnKey, Arc<Turn>>>>);

impl ChatTurns {
    /// Start a turn, or return the one already started under `key`, so a
    /// message sent twice is answered (and charged) once. Turns in one
    /// conversation run one after another, each seeing the last one's reply.
    /// `run` gets the sender for its frames and the token that stops it
    pub(crate) fn start<F, Fut>(&self, key: TurnKey, run: F) -> Arc<Turn>
    where
        F: FnOnce(mpsc::Sender<WsOutgoing>, CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut turns = lock(&self.0);
        if let Some(turn) = turns.get(&key) {
            return Arc::clone(turn);
        }
        prune(&mut turns);
        let earlier: Vec<Arc<Turn>> = turns
            .iter()
            .filter(|(other, turn)| {
                other.user == key.user
                    && other.conversation == key.conversation
                    && turn.finished_at().is_none()
            })
            .map(|(_, turn)| Arc::clone(turn))
            .collect();

        let turn = Arc::new(Turn::new());
        let finish = FinishOnDrop(Arc::clone(&turn));
        let task = tokio::spawn(async move {
            for turn in earlier {
                turn.finished().await;
            }
            record(&finish.0, run).await;
        });
        *lock(&turn.task) = Some(task.abort_handle());
        turns.insert(key, Arc::clone(&turn));
        turn
    }

    /// The turn under `key`, if it can still be picked up
    pub(crate) fn find(&self, key: &TurnKey) -> Option<Arc<Turn>> {
        lock(&self.0).get(key).map(Arc::clone)
    }

    /// Ask the turn under `key` to stop. It ends as soon as it can, keeping
    /// what it said
    pub(crate) fn stop(&self, key: &TurnKey) {
        if let Some(turn) = self.find(key) {
            turn.stop.cancel();
        }
    }

    /// Stop every turn of a user whose account is closed, keeping none
    pub(crate) fn end_user(&self, user_id: &str) {
        lock(&self.0).retain(|key, turn| {
            if key.user != user_id {
                return true;
            }
            if let Some(task) = lock(&turn.task).as_ref() {
                task.abort();
            }
            false
        });
    }

    /// Forget the turns of deleted conversations. One still running keeps
    /// nothing either, since its conversation is gone when it ends
    pub(crate) fn forget(&self, deleted: impl Fn(&str, &str) -> bool) {
        lock(&self.0).retain(|key, _| !deleted(&key.user, &key.conversation));
    }
}

/// Run a turn, recording what it sends until it is done
async fn record<F, Fut>(turn: &Turn, run: F)
where
    F: FnOnce(mpsc::Sender<WsOutgoing>, CancellationToken) -> Fut,
    Fut: Future<Output = ()>,
{
    let (tx, mut rx) = mpsc::channel(32);
    let running = run(tx, turn.stop.clone());
    tokio::pin!(running);
    loop {
        tokio::select! {
            biased;
            Some(frame) = rx.recv() => turn.push(frame),
            () = &mut running => break,
        }
    }
    while let Ok(frame) = rx.try_recv() {
        turn.push(frame);
    }
}

/// Put a reply that was sent piece by piece back together
fn join_text(frames: &mut Vec<WsOutgoing>) {
    frames.dedup_by(|next, kept| match (next, kept) {
        (WsOutgoing::ChatChunk { content: more }, WsOutgoing::ChatChunk { content }) => {
            content.push_str(more);
            true
        }
        _ => false,
    });
}

/// Drop finished turns that are too old or too many, and the tool output of
/// the rest, which can be large and is only shown while a turn runs
fn prune(turns: &mut HashMap<TurnKey, Arc<Turn>>) {
    turns.retain(|_, turn| {
        turn.finished_at()
            .is_none_or(|at| at.elapsed() < KEEP_FINISHED)
    });
    let mut finished: Vec<(Instant, TurnKey)> = turns
        .iter()
        .filter_map(|(key, turn)| Some((turn.finished_at()?, key.clone())))
        .collect();
    finished.sort_by_key(|(at, _)| *at);
    let excess = finished.len().saturating_sub(MAX_FINISHED);
    for (_, key) in finished.drain(..excess) {
        turns.remove(&key);
    }
    for (_, key) in finished {
        if let Some(turn) = turns.get(&key) {
            let mut log = lock(&turn.log);
            // Nobody else holds the turn, so nobody counts its frames
            if Arc::strong_count(turn) == 1 {
                join_text(&mut log.frames);
            }
            for frame in &mut log.frames {
                if let WsOutgoing::ToolResult { output, .. } = frame {
                    // clearing would keep the memory
                    drop(std::mem::take(output));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(user_id: &str, conversation_id: &str, turn_id: &str) -> TurnKey {
        TurnKey {
            user: user_id.to_string(),
            conversation: conversation_id.to_string(),
            turn: turn_id.to_string(),
        }
    }

    fn chunk(content: &str) -> WsOutgoing {
        WsOutgoing::ChatChunk {
            content: content.to_string(),
        }
    }

    fn complete() -> WsOutgoing {
        WsOutgoing::ChatComplete {
            message_id: "m1".to_string(),
        }
    }

    /// Everything a client following `turn` is sent, as JSON
    async fn followed(turn: &Turn) -> Vec<serde_json::Value> {
        let (tx, mut rx) = mpsc::channel(32);
        turn.follow(&tx).await;
        drop(tx);
        let mut frames = Vec::new();
        while let Some(frame) = rx.recv().await {
            frames.push(serde_json::to_value(frame).unwrap());
        }
        frames
    }

    #[tokio::test]
    async fn a_turn_finishes_with_nobody_following_and_replays_in_full() {
        let turns = ChatTurns::default();
        let turn = turns.start(key("u", "c", "t"), |tx, _| async move {
            tx.send(chunk("Hello")).await.unwrap();
            tx.send(complete()).await.unwrap();
        });
        turn.finished().await;

        let turn = turns.find(&key("u", "c", "t")).unwrap();
        for _ in 0..2 {
            let frames = followed(&turn).await;
            assert_eq!(frames.len(), 2);
            assert_eq!(frames[0]["content"], "Hello");
            assert_eq!(frames[1]["type"], "chat_complete");
        }
    }

    #[tokio::test]
    async fn the_same_turn_never_runs_twice() {
        let turns = ChatTurns::default();
        let first = turns.start(key("u", "c", "t"), |tx, _| async move {
            tx.send(complete()).await.unwrap();
        });
        let again = turns.start(key("u", "c", "t"), |_, _| async {
            panic!("ran a second time");
        });
        assert!(Arc::ptr_eq(&first, &again));
    }

    #[tokio::test]
    async fn turns_in_one_conversation_run_in_order() {
        let turns = ChatTurns::default();
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let order = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&order);
        turns.start(key("u", "c", "1"), |tx, _| async move {
            held.await.unwrap();
            log.lock().unwrap().push(1);
            tx.send(complete()).await.unwrap();
        });
        let log = Arc::clone(&order);
        let second = turns.start(key("u", "c", "2"), |tx, _| async move {
            log.lock().unwrap().push(2);
            tx.send(complete()).await.unwrap();
        });
        // Another conversation does not wait
        turns
            .start(key("u", "other", "3"), |tx, _| async move {
                tx.send(complete()).await.unwrap();
            })
            .finished()
            .await;
        assert!(second.finished_at().is_none());
        release.send(()).unwrap();
        second.finished().await;
        assert_eq!(*order.lock().unwrap(), [1, 2]);
    }

    #[tokio::test]
    async fn a_turn_that_breaks_off_ends_with_an_error() {
        let turns = ChatTurns::default();
        let turn = turns.start(key("u", "c", "t"), |_tx, _| async { panic!("broke") });
        assert_eq!(followed(&turn).await[0]["type"], "error");
    }

    #[tokio::test]
    async fn only_the_same_user_and_conversation_find_a_turn() {
        let turns = ChatTurns::default();
        turns.start(key("u", "c", "t"), |tx, _| async move {
            tx.send(complete()).await.unwrap();
        });
        assert!(turns.find(&key("someone-else", "c", "t")).is_none());
        assert!(turns.find(&key("u", "another", "t")).is_none());
    }

    #[tokio::test]
    async fn closing_an_account_stops_its_turns_and_a_deleted_chat_is_forgotten() {
        let turns = ChatTurns::default();
        let running = turns.start(key("gone", "c", "t"), |_tx, _| std::future::pending());
        turns.start(key("u", "deleted", "t"), |tx, _| async move {
            tx.send(complete()).await.unwrap();
        });
        turns.start(key("u", "kept", "t"), |tx, _| async move {
            tx.send(complete()).await.unwrap();
        });

        turns.end_user("gone");
        running.finished().await;
        assert!(turns.find(&key("gone", "c", "t")).is_none());

        turns.forget(|user_id, conversation_id| user_id == "u" && conversation_id == "deleted");
        assert!(turns.find(&key("u", "deleted", "t")).is_none());
        assert!(turns.find(&key("u", "kept", "t")).is_some());
    }

    #[tokio::test]
    async fn a_turn_is_told_to_stop_and_ends_its_own_way() {
        let turns = ChatTurns::default();
        let turn = turns.start(key("u", "c", "t"), |tx, stop| async move {
            tx.send(chunk("So far")).await.unwrap();
            stop.cancelled().await;
            tx.send(complete()).await.unwrap();
        });
        turns.stop(&key("u", "c", "another"));
        turns.stop(&key("someone-else", "c", "t"));
        assert!(!turn.stop.is_cancelled());
        turns.stop(&key("u", "c", "t"));
        let frames = followed(&turn).await;
        assert_eq!(frames[0]["content"], "So far");
        assert_eq!(frames[1]["type"], "chat_complete");
    }

    #[tokio::test]
    async fn a_reply_sent_in_pieces_is_put_back_together_once_kept() {
        let turns = ChatTurns::default();
        turns
            .start(key("u", "c", "1"), |tx, _| async move {
                for piece in ["Hel", "lo", " there"] {
                    tx.send(chunk(piece)).await.unwrap();
                }
                tx.send(complete()).await.unwrap();
            })
            .finished()
            .await;
        // The turn's own task lets go of it just after it finishes
        tokio::time::sleep(Duration::from_millis(20)).await;
        turns.start(key("u", "c", "2"), |tx, _| async move {
            tx.send(complete()).await.unwrap();
        });
        let frames = followed(&turns.find(&key("u", "c", "1")).unwrap()).await;
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["content"], "Hello there");
    }

    #[tokio::test]
    async fn only_so_many_finished_turns_are_kept() {
        let turns = ChatTurns::default();
        for n in 0..=MAX_FINISHED + 5 {
            turns
                .start(key("u", "c", &n.to_string()), |tx, _| async move {
                    tx.send(complete()).await.unwrap();
                })
                .finished()
                .await;
        }
        assert!(turns.find(&key("u", "c", "0")).is_none());
        assert!(lock(&turns.0).len() <= MAX_FINISHED + 1);
    }
}

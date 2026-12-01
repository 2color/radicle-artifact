//! Keep the artifact cache fresh from node events, so cache-only lookups such
//! as [`Index::cached_locations_by_cid`] stay current without a per-request
//! walk over every repository.
//!
//! Two background threads share a set of pending work:
//!
//! - the *drain* thread reads the node's event stream and marks a repository
//!   dirty when a `RefsFetched` event [`touches_releases`], or on any
//!   `LocalRefsAnnounced` event, since local release writes do not update the
//!   cache. It does nothing slow, so it keeps up with the stream: the node
//!   drops a subscriber whose buffer fills.
//! - the *worker* thread refreshes dirty repositories, and runs an
//!   [`Index::sweep`] at start, after the event stream is regained (events
//!   were lost meanwhile), and on a fixed interval as a safety net.
//!
//! The worker is the only long-running writer and has its own connection.
//! Readers keep their own connections; WAL lets them read while it writes.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use radicle::node::{Event, Handle, LineIter, Node};
use radicle::prelude::RepoId;
use radicle::Storage;

use super::{touches_releases, Index, RefreshError};
use crate::cache;
use crate::queue::Queue;

/// How long the drain thread waits before resubscribing to a lost stream.
const RECONNECT_DELAY: Duration = Duration::from_secs(5);

/// Read timeout on the event stream. A timeout is not an error: the drain
/// keeps reading. It only bounds how long a dead socket goes unnoticed.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the worker waits before it retries a failed sweep.
const SWEEP_RETRY_DELAY: Duration = Duration::from_secs(30);

/// A handle to the background threads that keep the artifact cache fresh.
///
/// The threads run for the life of the process. They are plain threads, not
/// async tasks, because the node's event API blocks.
#[derive(Clone)]
pub struct Refresher {
    ready: Arc<AtomicBool>,
}

impl Refresher {
    /// Start refreshing the cache at `cache_path` for every repository in
    /// `storage`, driven by the events of `node`. A full sweep runs at once and
    /// then every `interval`.
    ///
    /// Fails only if the cache cannot be opened, since without it there is
    /// nothing to keep fresh.
    pub fn spawn(
        storage: Storage,
        cache_path: impl AsRef<Path>,
        node: Node,
        interval: Duration,
    ) -> Result<Self, RefreshError> {
        let cache =
            cache::open_writer(cache_path).map_err(|err| RefreshError::Cache(err.to_string()))?;
        let queue = Arc::new(Queue::default());
        let ready = Arc::new(AtomicBool::new(false));

        // Subscribe before the start-up sweep starts, so that sweep covers every
        // change made before the stream begins. If this fails, `listen` asks
        // for another sweep once it subscribes.
        let events = node
            .subscribe(READ_TIMEOUT)
            .map_err(
                |err| log::debug!(target: "artifact", "cannot subscribe to node events: {err}"),
            )
            .ok();

        let (worker, done) = (queue.clone(), ready.clone());
        thread::Builder::new()
            .name("artifact-cache-worker".into())
            .spawn(move || {
                let index = Index {
                    storage: &storage,
                    cache: Some(cache),
                };
                work(&index, &worker, &done, interval)
            })
            .map_err(|err| RefreshError::Cache(format!("spawning worker: {err}")))?;

        thread::Builder::new()
            .name("artifact-cache-events".into())
            .spawn(move || listen(&node, events, &queue))
            .map_err(|err| RefreshError::Cache(format!("spawning event reader: {err}")))?;

        Ok(Self { ready })
    }

    /// Whether the first sweep has finished. Until then the cache may be
    /// missing repositories, so cache-only lookups can be incomplete.
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
}

/// Drain `events`, then resubscribe to the node's events forever whenever the
/// stream is lost. Each regained stream requests a sweep, to cover the events
/// missed while it was down. The start-up sweep covers `events`.
fn listen(node: &Node, mut events: Option<LineIter<Event>>, queue: &Queue) -> ! {
    loop {
        if let Some(events) = events.take() {
            drain(events, queue);
            log::warn!(target: "artifact", "lost the node's event stream; resubscribing");
        }
        thread::sleep(RECONNECT_DELAY);
        match node.subscribe(READ_TIMEOUT) {
            Ok(stream) => {
                queue.request_sweep();
                events = Some(stream);
            }
            Err(err) => log::debug!(target: "artifact", "cannot subscribe to node events: {err}"),
        }
    }
}

/// Mark the repositories whose release refs changed as dirty, until the stream
/// ends or fails.
fn drain(events: impl IntoIterator<Item = Result<Event, radicle::node::Error>>, queue: &Queue) {
    for event in events {
        match event {
            Ok(Event::RefsFetched { rid, updated, .. }) if touches_releases(&updated) => {
                queue.mark_dirty(rid);
            }
            // Local release writes do not update the cache, and the event
            // names no refs, so refresh on any local announcement. It is rare,
            // and a refresh with nothing changed is cheap.
            Ok(Event::LocalRefsAnnounced { rid, .. }) => queue.mark_dirty(rid),
            Ok(_) | Err(radicle::node::Error::TimedOut) => {}
            Err(radicle::node::Error::InvalidJson { error, .. }) => {
                log::warn!(target: "artifact", "skipping unreadable node event: {error}");
            }
            Err(err) => {
                log::warn!(target: "artifact", "node event stream failed: {err}");
                return;
            }
        }
    }
}

/// Refresh dirty repositories and run sweeps, forever.
fn work(index: &Index<'_, Storage>, queue: &Queue, ready: &AtomicBool, interval: Duration) -> ! {
    // Sweep at once: the cache may be empty or stale.
    let mut next_sweep = Instant::now();
    loop {
        let pending = queue.wait(next_sweep);
        if pending.sweep {
            if sweep(index, ready) {
                next_sweep = Instant::now() + interval;
                continue; // The sweep covered the dirty repositories.
            }
            next_sweep = Instant::now() + interval.min(SWEEP_RETRY_DELAY);
        }
        step(index, pending.repos);
    }
}

/// Sweep every repository. A sweep also covers any dirty repositories taken
/// with it.
fn sweep(index: &Index<'_, Storage>, ready: &AtomicBool) -> bool {
    let start = Instant::now();
    match index.sweep() {
        Ok(sweep) => {
            log::info!(
                target: "artifact",
                "artifact cache sweep: {} refreshed, {} failed, {} pruned in {:?}",
                sweep.refreshed, sweep.failed, sweep.pruned, start.elapsed()
            );
            ready.store(true, Ordering::Release);
            true
        }
        Err(err) => {
            log::warn!(target: "artifact", "artifact cache sweep failed: {err}");
            false
        }
    }
}

/// Refresh each dirty repository; a failure is logged and the next sweep
/// retries it.
fn step(index: &Index<'_, Storage>, repos: BTreeSet<RepoId>) {
    for rid in repos {
        if let Err(err) = index.refresh(rid) {
            log::warn!(target: "artifact", "cannot refresh artifact cache for {rid}: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr as _;

    use radicle::git::fmt::RefString;
    use radicle::git::Oid;
    use radicle::storage::RefUpdate;

    use super::*;
    use crate::TYPENAME;

    const NID: &str = "z6MkiTBz1ymuepAQ4HEHYSF1H8quG5GLVVQR3djdX3mDooWp";

    fn rid(n: u8) -> RepoId {
        RepoId::from(Oid::from_sha1([n; 20]))
    }

    fn fetched(rid: RepoId, cob_type: &str) -> Result<Event, radicle::node::Error> {
        let name = format!(
            "refs/namespaces/{NID}/refs/cobs/{cob_type}/0000000000000000000000000000000000000001"
        );
        Ok(Event::RefsFetched {
            remote: radicle::node::NodeId::from_str(NID).unwrap(),
            rid,
            updated: vec![RefUpdate::Created {
                name: RefString::try_from(name).unwrap(),
                oid: Oid::from_sha1([1; 20]),
            }],
        })
    }

    /// Take the dirty repositories without blocking.
    fn dirty(queue: &Queue) -> BTreeSet<RepoId> {
        queue.wait(Instant::now()).repos
    }

    #[test]
    fn drain_marks_release_fetches_and_local_announces_dirty() {
        let queue = Queue::default();

        let events = vec![
            fetched(rid(1), &TYPENAME.to_string()),
            fetched(rid(2), "xyz.radicle.issue"),
            Err(radicle::node::Error::TimedOut),
            fetched(rid(1), &TYPENAME.to_string()),
            fetched(rid(3), &TYPENAME.to_string()),
            Ok(Event::LocalRefsAnnounced {
                rid: rid(4),
                refs: radicle::storage::refs::RefsAt {
                    remote: radicle::node::NodeId::from_str(NID).unwrap(),
                    at: Oid::from_sha1([2; 20]),
                },
                timestamp: radicle::node::Timestamp::EPOCH,
            }),
        ];
        drain(events, &queue);

        assert_eq!(dirty(&queue), [rid(1), rid(3), rid(4)].into());
    }

    #[test]
    fn drain_stops_when_the_stream_fails() {
        let queue = Queue::default();

        let events = vec![
            Err(radicle::node::Error::EmptyResponse),
            fetched(rid(1), &TYPENAME.to_string()),
        ];
        drain(events, &queue);

        assert!(dirty(&queue).is_empty());
    }
}

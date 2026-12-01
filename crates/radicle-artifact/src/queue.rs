//! A set of repositories that wait for work, filled by a node event reader and
//! emptied by a worker.
//!
//! A host that reacts to node events uses two threads. One reads the event
//! stream and only marks repositories dirty, so it keeps up with the stream:
//! the node drops a subscriber whose buffer fills. The other does the slow
//! work. A [`Queue`] connects them.

use std::collections::BTreeSet;
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use radicle::prelude::RepoId;

/// Work that waits for the worker, shared between threads.
#[derive(Default)]
pub struct Queue {
    pending: Mutex<Pending>,
    wake: Condvar,
}

/// Work the worker has yet to do. Repeated events for one repository collapse
/// into one entry.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pending {
    /// Repositories to process.
    pub repos: BTreeSet<RepoId>,
    /// Whether to process every repository: requested, or due.
    pub sweep: bool,
}

impl Queue {
    /// Ask the worker to process `rid`.
    pub fn mark_dirty(&self, rid: RepoId) {
        self.pending
            .lock()
            .expect("lock poisoned")
            .repos
            .insert(rid);
        self.wake.notify_one();
    }

    /// Ask the worker to process every repository, e.g. after events were lost.
    pub fn request_sweep(&self) {
        self.pending.lock().expect("lock poisoned").sweep = true;
        self.wake.notify_one();
    }

    /// Block until there is work or `next_sweep` is reached, and take the work.
    /// Once `next_sweep` is reached, the work includes a sweep.
    pub fn wait(&self, next_sweep: Instant) -> Pending {
        let mut pending = self.pending.lock().expect("lock poisoned");
        while pending.repos.is_empty() && !pending.sweep {
            let left = next_sweep.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            pending = self
                .wake
                .wait_timeout(pending, left)
                .expect("lock poisoned")
                .0;
        }
        if Instant::now() >= next_sweep {
            pending.sweep = true;
        }
        std::mem::take(&mut *pending)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use radicle::git::Oid;

    use super::*;

    fn rid(n: u8) -> RepoId {
        RepoId::from(Oid::from_sha1([n; 20]))
    }

    #[test]
    fn wait_returns_pending_work_or_a_due_sweep() {
        let queue = Queue::default();
        let far = Instant::now() + Duration::from_secs(3600);

        // A requested sweep wakes the worker.
        queue.request_sweep();
        assert!(queue.wait(far).sweep);

        // Dirty repositories wake the worker, and repeats collapse.
        queue.mark_dirty(rid(1));
        queue.mark_dirty(rid(1));
        assert_eq!(queue.wait(far).repos, [rid(1)].into());

        // With nothing pending, it returns a sweep once it falls due.
        assert_eq!(
            queue.wait(Instant::now()),
            Pending {
                repos: BTreeSet::new(),
                sweep: true,
            }
        );
    }

    #[test]
    fn wait_wakes_on_work_from_another_thread() {
        let queue = std::sync::Arc::new(Queue::default());

        let sender = queue.clone();
        let handle = std::thread::spawn(move || sender.mark_dirty(rid(2)));
        let far = Instant::now() + Duration::from_secs(3600);
        assert_eq!(queue.wait(far).repos, [rid(2)].into());
        handle.join().unwrap();
    }
}

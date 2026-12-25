//! The queue of the GPU thread (`docs/gpu-thread.md`): a FIFO with several producers and one consumer. Items are
//! numbered from 1 in push order; `completed` is the number of the last item the consumer finished, which anybody
//! may wait for. Generic over the item so that its bookkeeping is tested without a guest.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How many presents may be pending (queued or running) when [`Queue::push_present`] returns: the new one and
/// one earlier.
const PRESENTS_PENDING: usize = 2;

struct Inner<T> {
    items: VecDeque<(u64, T)>,
    /// Numbers of the presents that may still be pending, oldest first.
    presents: VecDeque<u64>,
    /// The consumer sleeps in [`Queue::pop`].
    consumer_waiting: bool,
    /// Threads sleeping until an item completes or leaves the queue.
    waiters: u32,
}

pub struct Queue<T> {
    inner: Mutex<Inner<T>>,
    /// Signalled when an item arrives.
    arrived: Condvar,
    /// Signalled when an item leaves the queue or completes.
    progress: Condvar,
    /// Number of the last item pushed.
    enqueued: AtomicU64,
    completed: AtomicU64,
    /// A push blocks while this many items are queued.
    limit: usize,
    /// Time the consumer slept, in nanoseconds.
    idle: AtomicU64,
}

impl<T> Queue<T> {
    pub fn new(limit: usize) -> Self {
        Queue {
            inner: Mutex::new(Inner { items: VecDeque::new(), presents: VecDeque::new(), consumer_waiting: false, waiters: 0 }),
            arrived: Condvar::new(),
            progress: Condvar::new(),
            enqueued: AtomicU64::new(0),
            completed: AtomicU64::new(0),
            limit: limit.max(1),
            idle: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner<T>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sleep<'a>(&self, mut g: MutexGuard<'a, Inner<T>>) -> MutexGuard<'a, Inner<T>> {
        g.waiters += 1;
        let mut g = self.progress.wait(g).unwrap_or_else(|e| e.into_inner());
        g.waiters -= 1;
        g
    }

    /// Appends an item, after waiting for room. Returns its number and the time waited.
    pub fn push(&self, item: T) -> (u64, Duration) {
        let mut g = self.lock();
        let mut waited = Duration::ZERO;
        if g.items.len() >= self.limit {
            let t0 = Instant::now();
            while g.items.len() >= self.limit {
                g = self.sleep(g);
            }
            waited = t0.elapsed();
        }
        let seq = self.enqueued.load(Ordering::Relaxed) + 1;
        g.items.push_back((seq, item));
        self.enqueued.store(seq, Ordering::SeqCst);
        if g.consumer_waiting {
            self.arrived.notify_one();
        }
        (seq, waited)
    }

    /// [`Queue::push`] for a present: returns once at most one earlier present is still pending.
    pub fn push_present(&self, item: T) -> (u64, Duration) {
        let (seq, mut waited) = self.push(item);
        loop {
            let oldest = {
                let mut g = self.lock();
                if !g.presents.contains(&seq) && seq > self.completed() {
                    g.presents.push_back(seq);
                }
                let done = self.completed();
                g.presents.retain(|&p| p > done);
                if g.presents.len() <= PRESENTS_PENDING {
                    break;
                }
                g.presents[0]
            };
            waited += self.wait(oldest);
        }
        (seq, waited)
    }

    /// The consumer's side: the next item and its number, waiting for one.
    pub fn pop(&self) -> (u64, T) {
        let mut g = self.lock();
        let mut since = None;
        loop {
            if let Some(x) = g.items.pop_front() {
                if let Some(t0) = since {
                    self.idle.fetch_add(Instant::elapsed(&t0).as_nanos() as u64, Ordering::Relaxed);
                }
                if g.waiters > 0 {
                    self.progress.notify_all();
                }
                return x;
            }
            since.get_or_insert_with(Instant::now);
            g.consumer_waiting = true;
            g = self.arrived.wait(g).unwrap_or_else(|e| e.into_inner());
            g.consumer_waiting = false;
        }
    }

    /// The consumer finished item `seq` (and so every item before it).
    pub fn done(&self, seq: u64) {
        let g = self.lock();
        self.completed.store(seq, Ordering::SeqCst);
        if g.waiters > 0 {
            self.progress.notify_all();
        }
    }

    /// Number of the last item pushed.
    pub fn enqueued(&self) -> u64 {
        self.enqueued.load(Ordering::SeqCst)
    }

    pub fn completed(&self) -> u64 {
        self.completed.load(Ordering::SeqCst)
    }

    /// Waits until item `seq` is finished; returns the time waited.
    pub fn wait(&self, seq: u64) -> Duration {
        if self.completed() >= seq {
            return Duration::ZERO;
        }
        let t0 = Instant::now();
        let mut g = self.lock();
        while self.completed() < seq {
            g = self.sleep(g);
        }
        drop(g);
        t0.elapsed()
    }

    /// [`Queue::wait`] for at most `timeout`: whether item `seq` is finished, and the time waited.
    pub fn wait_timeout(&self, seq: u64, timeout: Duration) -> (bool, Duration) {
        if self.completed() >= seq {
            return (true, Duration::ZERO);
        }
        let t0 = Instant::now();
        let mut g = self.lock();
        while self.completed() < seq {
            let Some(left) = timeout.checked_sub(t0.elapsed()).filter(|d| !d.is_zero()) else { break };
            g.waiters += 1;
            g = self.progress.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
            g.waiters -= 1;
        }
        drop(g);
        (self.completed() >= seq, t0.elapsed())
    }

    /// The time the consumer slept since the last call.
    pub fn take_idle(&self) -> Duration {
        Duration::from_nanos(self.idle.swap(0, Ordering::Relaxed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const SHORT: Duration = Duration::from_millis(50);

    /// Runs `f` on a thread and returns a flag set when it returns.
    fn spawn(f: impl FnOnce() + Send + 'static) -> (std::thread::JoinHandle<()>, Arc<std::sync::atomic::AtomicBool>) {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d = done.clone();
        let t = std::thread::spawn(move || {
            f();
            d.store(true, Ordering::SeqCst);
        });
        (t, done)
    }

    #[test]
    fn items_come_out_in_push_order() {
        let q = Queue::new(16);
        for i in 0..5 {
            assert_eq!(q.push(i).0, i + 1);
        }
        assert_eq!(q.enqueued(), 5);
        for i in 0..5 {
            assert_eq!(q.pop(), (i + 1, i));
            q.done(i + 1);
        }
        assert_eq!(q.completed(), 5);
    }

    #[test]
    fn a_wait_ends_when_its_number_completes() {
        let q = Arc::new(Queue::new(16));
        q.push(1);
        q.push(2);
        let w = q.clone();
        let (t, done) = spawn(move || {
            w.wait(2);
        });
        q.pop();
        q.done(1);
        std::thread::sleep(SHORT);
        assert!(!done.load(Ordering::SeqCst));
        q.pop();
        q.done(2);
        t.join().unwrap();
        assert_eq!(q.wait(2), Duration::ZERO);
    }

    #[test]
    fn a_timed_wait_gives_up_and_later_succeeds() {
        let q = Queue::new(16);
        q.push(1);
        assert!(!q.wait_timeout(1, SHORT).0);
        q.pop();
        q.done(1);
        assert_eq!(q.wait_timeout(1, SHORT), (true, Duration::ZERO));
    }

    #[test]
    fn a_present_waits_for_the_one_two_before() {
        let q = Arc::new(Queue::new(16));
        q.push_present("a");
        q.push("draw");
        q.push_present("b");
        let p = q.clone();
        let (t, done) = spawn(move || {
            p.push_present("c");
        });
        std::thread::sleep(SHORT);
        assert!(!done.load(Ordering::SeqCst), "two earlier presents are pending");
        let (seq, x) = q.pop();
        assert_eq!(x, "a");
        q.done(seq);
        t.join().unwrap();
        assert_eq!(q.completed(), 1);
    }

    #[test]
    fn a_full_queue_blocks_the_push() {
        let q = Arc::new(Queue::new(2));
        q.push(1);
        q.push(2);
        let p = q.clone();
        let (t, done) = spawn(move || {
            p.push(3);
        });
        std::thread::sleep(SHORT);
        assert!(!done.load(Ordering::SeqCst));
        assert_eq!(q.pop().1, 1);
        t.join().unwrap();
        assert_eq!((q.pop().1, q.pop().1), (2, 3));
    }

    #[test]
    fn several_producers_keep_their_own_order() {
        let q = Arc::new(Queue::new(4));
        let producers: Vec<_> = (0..4)
            .map(|p| {
                let q = q.clone();
                std::thread::spawn(move || {
                    for i in 0..200 {
                        q.push((p, i));
                    }
                })
            })
            .collect();
        let mut next = [0; 4];
        for n in 1..=800 {
            let (seq, (p, i)) = q.pop();
            assert_eq!(seq, n);
            assert_eq!(i, next[p]);
            next[p] += 1;
            q.done(seq);
        }
        producers.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!((q.enqueued(), q.completed()), (800, 800));
    }
}

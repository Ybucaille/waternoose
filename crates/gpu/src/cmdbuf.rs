//! Command buffers (`BeginCommandBuffer` / `EndCommandBuffer` / `RunCommandBuffers`): what a context device
//! records between Begin and End is kept as a list of operations and replayed when a device runs the buffer.
//!
//! Far Cry 3 creates eight context devices (`CreateDevice` with device type 2) next to the main one; its render
//! jobs record the scene on them, from worker threads, into command buffers. Each job then appends its buffer to a
//! parent buffer (`RunCommandBuffers(parent, children, ...)`: the parent's child list is replaced), and the main
//! thread submits the parents to the main device in order (`SubmitCommandBuffer(dev, parent, ...)`), which is where
//! the work executes: in the order of the main thread's own calls, not of the jobs' completion. The main thread
//! usually submits a parent before its job has run its children into it (the console's GPU waits for the job in
//! the ring), so a submit waits for the parent's run ([`submit_when_run`]). Where the game holds the job's lock
//! around the submit, the lock the job's run needs, the wait is made before the lock is taken ([`wait_fresh`]).
//! Each context keeps its own full state (Begin is called with no inherited or persistent state tags, so the
//! buffer re-emits everything on its first draw). The operations carry a snapshot of that state, so a replay never
//! reads the context or the main device as they are by then.
//!
//! The recorder is generic over the operation type so that its bookkeeping is tested without a guest.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// The operations of one recorded buffer (shared: a replay in progress keeps its list alive while the guest
/// records the next one).
pub struct Buffer<E> {
    pub ops: Vec<E>,
    /// Set when a `Run` gave this buffer to a parent (a buffer dropped without it was never executed).
    pub ran: std::sync::atomic::AtomicBool,
}

/// How many finished buffers are kept. Far Cry 3 runs a buffer right after recording it, but never says when it is
/// done with one, so the oldest go first.
pub const KEPT: usize = 128;

/// A buffer being recorded on a device.
pub struct Recording<E> {
    pub cb: u32,
    pub ops: Vec<E>,
    /// The last device snapshot taken, shared by the operations that follow it while the device does not change.
    pub last_snapshot: Option<std::sync::Arc<Vec<u8>>>,
}

struct Parent<E> {
    children: Vec<Arc<Buffer<E>>>,
    /// Set by `run`, cleared by the submit that executes the children: a submit needs a run of its own.
    fresh: bool,
}

pub struct Recorder<E> {
    /// Devices created as command-buffer contexts or seen in a `Begin`: their texture bindings are theirs.
    contexts: HashSet<u32>,
    textures: HashMap<u32, [u32; 16]>,
    recording: HashMap<u32, Recording<E>>,
    /// Finished buffers by their guest object.
    buffers: HashMap<u32, Arc<Buffer<E>>>,
    /// Buffer objects by age of their last `End`, oldest first.
    order: std::collections::VecDeque<u32>,
    /// Parent buffers: the children each was last given (`run`), by parent object.
    parents: HashMap<u32, Parent<E>>,
    parent_order: std::collections::VecDeque<u32>,
    /// Finished buffers dropped (evicted or replaced) before any `Run` took them; ops in them.
    pub lost_unrun: (u64, u64),
    /// Runs that replaced a run the parent had not been submitted for (children never executed), and ops lost so.
    pub run_overwritten: (u64, u64),
}

impl<E> Default for Recorder<E> {
    fn default() -> Self {
        Recorder { contexts: HashSet::new(), textures: HashMap::new(), recording: HashMap::new(), buffers: HashMap::new(), order: Default::default(), parents: HashMap::new(), parent_order: Default::default(), lost_unrun: (0, 0), run_overwritten: (0, 0) }
    }
}

impl<E> Recorder<E> {
    pub fn register_context(&mut self, dev: u32) {
        self.contexts.insert(dev);
    }
    pub fn is_context(&self, dev: u32) -> bool {
        self.contexts.contains(&dev)
    }
    pub fn is_recording(&self, dev: u32) -> bool {
        self.recording.contains_key(&dev)
    }
    /// `SetTexture` on a context device.
    pub fn set_texture(&mut self, dev: u32, slot: u32, tex: u32) {
        if let Some(t) = self.textures.entry(dev).or_default().get_mut(slot as usize) {
            *t = tex;
        }
    }
    /// The device's texture bindings (all empty before its first `SetTexture`).
    pub fn textures(&self, dev: u32) -> [u32; 16] {
        self.textures.get(&dev).copied().unwrap_or_default()
    }
    /// `Begin(dev, cb)`: starts a recording (a recording left open on the device is dropped).
    pub fn begin(&mut self, dev: u32, cb: u32) {
        self.contexts.insert(dev);
        self.recording.insert(dev, Recording { cb, ops: Vec::new(), last_snapshot: None });
    }
    /// The open recording of a device.
    pub fn recording_mut(&mut self, dev: u32) -> Option<&mut Recording<E>> {
        self.recording.get_mut(&dev)
    }
    /// Appends an operation to the device's recording; false (the operation is not kept) when it records nothing.
    pub fn push(&mut self, dev: u32, op: E) -> bool {
        match self.recording.get_mut(&dev) {
            Some(r) => {
                r.ops.push(op);
                true
            }
            None => false,
        }
    }
    /// `End(dev)`: the recording becomes the buffer's list, replacing the one it had. Returns the operation count.
    pub fn end(&mut self, dev: u32) -> Option<usize> {
        let r = self.recording.remove(&dev)?;
        let n = r.ops.len();
        if let Some(old) = self.buffers.insert(r.cb, Arc::new(Buffer { ops: r.ops, ran: Default::default() })) {
            self.note_drop(&old);
            self.order.retain(|&c| c != r.cb);
        }
        self.order.push_back(r.cb);
        while self.order.len() > KEPT {
            if let Some(old) = self.order.pop_front() {
                if let Some(b) = self.buffers.remove(&old) {
                    self.note_drop(&b);
                }
            }
        }
        Some(n)
    }
    fn note_drop(&mut self, b: &Buffer<E>) {
        if !b.ran.load(std::sync::atomic::Ordering::Relaxed) {
            self.lost_unrun.0 += 1;
            self.lost_unrun.1 += b.ops.len() as u64;
        }
    }
    /// The buffer's recorded list.
    pub fn buffer(&self, cb: u32) -> Option<Arc<Buffer<E>>> {
        self.buffers.get(&cb).cloned()
    }
    /// `Run(parent, children)`: the parent's child list becomes these buffers (those never recorded are skipped).
    /// Returns how many were found.
    pub fn run(&mut self, parent: u32, children: &[u32]) -> usize {
        let list: Vec<_> = children.iter().filter_map(|c| self.buffers.get(c).cloned()).collect();
        for b in &list {
            b.ran.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let n = list.len();
        if let Some(old) = self.parents.insert(parent, Parent { children: list, fresh: true }) {
            if old.fresh {
                self.run_overwritten.0 += 1;
                self.run_overwritten.1 += old.children.iter().map(|b| b.ops.len() as u64).sum::<u64>();
            }
            self.parent_order.retain(|&p| p != parent);
        }
        self.parent_order.push_back(parent);
        while self.parent_order.len() > KEPT {
            if let Some(old) = self.parent_order.pop_front() {
                self.parents.remove(&old);
            }
        }
        n
    }
    /// True when the parent was run since it was last submitted.
    pub fn is_fresh(&self, parent: u32) -> bool {
        self.parents.get(&parent).is_some_and(|p| p.fresh)
    }
    /// `Submit(dev, parent)`: the buffers to execute, in order, if the parent was run since it was last submitted
    /// (each run is executed once).
    pub fn knows(&self, parent: u32) -> bool {
        self.parents.contains_key(&parent)
    }
    pub fn submit(&mut self, parent: u32) -> Option<Vec<Arc<Buffer<E>>>> {
        let p = self.parents.get_mut(&parent)?;
        std::mem::take(&mut p.fresh).then(|| p.children.clone())
    }
}

/// Waits (up to `timeout`) until `parent` has been run since it was last submitted, as the console's GPU does
/// before it executes a parent. `arrived` is notified by whoever calls [`Recorder::run`]. False on timeout.
pub fn wait_fresh<E>(rec: &Mutex<Recorder<E>>, arrived: &Condvar, parent: u32, timeout: Duration) -> bool {
    let mut g = rec.lock().unwrap();
    let deadline = std::time::Instant::now() + timeout;
    while !g.is_fresh(parent) {
        let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else { return false };
        g = arrived.wait_timeout(g, left).unwrap().0;
    }
    true
}

/// [`Recorder::submit`] once the parent has been run: nothing waits in a ring here, so the thread that submits
/// does, up to `timeout`. The flag is false when the run did not arrive in time (nothing is executed then).
pub fn submit_when_run<E>(rec: &Mutex<Recorder<E>>, arrived: &Condvar, parent: u32, timeout: Duration) -> (Option<Vec<Arc<Buffer<E>>>>, bool) {
    let ran = wait_fresh(rec, arrived, parent, timeout);
    (rec.lock().unwrap().submit(parent), ran)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_and_run_twice() {
        let mut r = Recorder::<&str>::default();
        assert!(!r.push(1, "ignored"));
        r.begin(1, 0xC0);
        assert!(r.is_recording(1) && r.is_context(1));
        assert!(r.push(1, "a") && r.push(1, "b"));
        assert!(r.buffer(0xC0).is_none(), "not runnable before End");
        assert_eq!(r.end(1), Some(2));
        assert!(!r.is_recording(1));
        for _ in 0..2 {
            assert_eq!(r.buffer(0xC0).unwrap().ops, ["a", "b"]);
        }
    }

    #[test]
    fn parents_run_their_children_when_submitted() {
        let mut r = Recorder::<&str>::default();
        for (dev, cb, op) in [(1, 0xA, "a"), (2, 0xB, "b")] {
            r.begin(dev, cb);
            r.push(dev, op);
            r.end(dev);
        }
        assert_eq!(r.run(0x90, &[0xA, 0xB, 0xDEAD]), 2, "a buffer never recorded is skipped");
        assert_eq!(r.run(0x91, &[0xB]), 1);
        let ops = |l: Option<Vec<Arc<Buffer<&'static str>>>>| l.unwrap().iter().flat_map(|b| b.ops.clone()).collect::<Vec<_>>();
        assert_eq!(ops(r.submit(0x90)), ["a", "b"]);
        assert!(r.submit(0x90).is_none(), "one run, one execution");
        assert_eq!(ops(r.submit(0x91)), ["b"]);
        assert!(r.submit(0x92).is_none());
        // Re-recording a child after the run does not change what the parent holds; a new Run replaces the list.
        r.begin(1, 0xA);
        r.push(1, "a2");
        r.end(1);
        r.run(0x90, &[0xA]);
        assert_eq!(ops(r.submit(0x90)), ["a2"]);
    }

    #[test]
    fn a_wait_ends_when_the_job_runs_the_parent() {
        use std::sync::Arc as A;
        let shared = A::new((Mutex::new(Recorder::<u32>::default()), Condvar::new()));
        {
            let mut r = shared.0.lock().unwrap();
            r.begin(1, 0xA);
            r.push(1, 7);
            r.end(1);
        }
        let job = {
            let shared = shared.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                shared.0.lock().unwrap().run(0x90, &[0xA]);
                shared.1.notify_all();
            })
        };
        assert!(wait_fresh(&shared.0, &shared.1, 0x90, Duration::from_secs(5)), "the run arrives");
        job.join().unwrap();
        let got = shared.0.lock().unwrap().submit(0x90).unwrap();
        assert_eq!(got[0].ops, [7]);
        // Nobody runs this parent: the wait gives up.
        assert!(!wait_fresh(&shared.0, &shared.1, 0x91, Duration::from_millis(20)));
    }

    #[test]
    fn a_submit_ahead_of_its_run_executes_it() {
        let rec = Arc::new((Mutex::new(Recorder::<u32>::default()), Condvar::new()));
        let job = {
            let rec = rec.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                let mut r = rec.0.lock().unwrap();
                r.begin(1, 0xA);
                r.push(1, 7);
                r.end(1);
                r.run(0x90, &[0xA]);
                rec.1.notify_all();
            })
        };
        let (list, ran) = submit_when_run(&rec.0, &rec.1, 0x90, Duration::from_secs(5));
        job.join().unwrap();
        assert!(ran);
        assert_eq!(list.unwrap()[0].ops, [7]);
        let (list, ran) = submit_when_run(&rec.0, &rec.1, 0x90, Duration::from_millis(20));
        assert!(!ran && list.is_none(), "one run, one execution");
    }

    #[test]
    fn rerecording_replaces_the_list() {
        let mut r = Recorder::<u32>::default();
        r.begin(1, 0xC0);
        r.push(1, 1);
        r.end(1);
        let old = r.buffer(0xC0).unwrap();
        r.begin(2, 0xC0); // another context records the same buffer object
        r.push(2, 7);
        r.push(2, 8);
        assert_eq!(r.buffer(0xC0).unwrap().ops, [1], "the old list stays until End");
        r.end(2);
        assert_eq!(r.buffer(0xC0).unwrap().ops, [7, 8]);
        assert_eq!(old.ops, [1], "a replay in progress keeps the old list");
    }

    #[test]
    fn oldest_buffers_go_first() {
        let mut r = Recorder::<u32>::default();
        for cb in 0..KEPT as u32 + 5 {
            r.begin(1, 0x1000 + cb);
            r.push(1, cb);
            r.end(1);
        }
        assert!(r.buffer(0x1000).is_none() && r.buffer(0x1004).is_none());
        assert!(r.buffer(0x1005).is_some());
        // Re-recording refreshes a buffer's age.
        r.begin(1, 0x1005);
        r.end(1);
        for cb in 0..KEPT as u32 - 1 {
            r.begin(1, 0x2000 + cb);
            r.end(1);
        }
        assert!(r.buffer(0x1005).is_some() && r.buffer(0x1006).is_none());
    }

    #[test]
    fn devices_record_independently() {
        let mut r = Recorder::<u32>::default();
        r.begin(1, 0xA);
        r.begin(2, 0xB);
        r.push(1, 10);
        r.push(2, 20);
        r.push(1, 11);
        assert_eq!(r.end(2), Some(1));
        assert_eq!(r.end(1), Some(2));
        assert_eq!(r.end(1), None);
        assert_eq!(r.buffer(0xA).unwrap().ops, [10, 11]);
        assert_eq!(r.buffer(0xB).unwrap().ops, [20]);
    }

    #[test]
    fn begin_twice_drops_the_open_recording() {
        let mut r = Recorder::<u32>::default();
        r.begin(1, 0xA);
        r.push(1, 1);
        r.begin(1, 0xA);
        r.push(1, 2);
        r.end(1);
        assert_eq!(r.buffer(0xA).unwrap().ops, [2]);
    }

    #[test]
    fn textures_are_per_device() {
        let mut r = Recorder::<u32>::default();
        r.register_context(1);
        r.set_texture(1, 3, 0x55);
        r.set_texture(1, 99, 0x66); // out of range: ignored
        assert_eq!(r.textures(1)[3], 0x55);
        assert_eq!(r.textures(2), [0; 16]);
        assert!(r.is_context(1) && !r.is_context(2));
    }
}

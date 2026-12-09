//! Dispatcher objects, waits, critical sections, spin locks, IRQL and DPCs.
//!
//! Guest objects keep their state in guest memory (the guest initialises the headers itself); one
//! kernel mutex plus one condition variable serialise every change, which keeps multi-object waits
//! simple and correct. The `DISPATCHER_HEADER` type byte selects the behaviour: 0 notification
//! event, 1 synchronisation event, 5 semaphore, 6 thread.

use runtime::mem;
use runtime::{rt, thread};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_TIMEOUT: u32 = 0x102;
pub const STATUS_INVALID_HANDLE: u32 = 0xC000_0008;
pub const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
pub const STATUS_USER_APC: u32 = 0xC0;
pub const STATUS_NOT_FOUND: u32 = 0xC000_0225;
pub const STATUS_SEMAPHORE_LIMIT_EXCEEDED: u32 = 0xC000_0047;

pub const T_NOTIFICATION_EVENT: u8 = 0;
pub const T_SYNCHRONIZATION_EVENT: u8 = 1;
pub const T_MUTANT: u8 = 2;
pub const T_SEMAPHORE: u8 = 5;
pub const T_NOTIFICATION_TIMER: u8 = 8;
pub const T_SYNCHRONIZATION_TIMER: u8 = 9;
pub const T_THREAD: u8 = 6;

/// Pseudo handle of the calling thread.
pub const CURRENT_THREAD_HANDLE: u32 = 0xFFFF_FFFE;

#[derive(Default)]
pub struct State {
    /// Handle -> guest address of the kernel object.
    pub handles: HashMap<u32, u32>,
    pub next_handle: u32,
    /// Suspend counts of threads created suspended, keyed by KTHREAD address.
    pub suspend: HashMap<u32, u32>,
    /// DPCs waiting for the worker (guest address, arg1, arg2).
    pub dpc_queue: VecDeque<(u32, u32, u32)>,
    pub dpc_pending: std::collections::HashSet<u32>,
    pub dpc_worker_started: bool,
    /// User APCs queued per target thread (KTHREAD address): `(routine, context, arg1, arg2)`.
    pub apcs: HashMap<u32, VecDeque<[u32; 4]>>,
}

static K: Mutex<Option<State>> = Mutex::new(None);

/// Threads blocked in `wait_cv`: their private condition variable and the dispatcher objects they wait on
/// (empty = woken by any notification). One shared condition variable woke every blocked thread at each
/// event, and the herd fought over the kernel lock.
static SLEEPERS: Mutex<Vec<(Arc<Condvar>, Vec<u32>)>> = Mutex::new(Vec::new());

thread_local! {
    static MY_CV: Arc<Condvar> = Arc::new(Condvar::new());
}

pub struct Guard(MutexGuard<'static, Option<State>>);

impl std::ops::Deref for Guard {
    type Target = State;
    fn deref(&self) -> &State {
        self.0.as_ref().unwrap()
    }
}
impl std::ops::DerefMut for Guard {
    fn deref_mut(&mut self) -> &mut State {
        self.0.as_mut().unwrap()
    }
}

/// Takes the kernel lock.
pub fn lock() -> Guard {
    let mut g = K.lock().unwrap();
    if g.is_none() {
        *g = Some(State { next_handle: 0xF800_0100, ..Default::default() });
    }
    Guard(g)
}

/// Wakes every blocked thread.
pub fn notify() {
    for (cv, _) in SLEEPERS.lock().unwrap().iter() {
        cv.notify_one();
    }
}

/// Wakes the threads that wait on `obj` (and those that wait on nothing in particular).
pub fn notify_obj(obj: u32) {
    for (cv, objs) in SLEEPERS.lock().unwrap().iter() {
        if objs.is_empty() || objs.contains(&obj) {
            cv.notify_one();
        }
    }
}

/// Waits on the kernel condition variable (woken by any notification).
pub fn wait_cv(g: Guard, timeout: Option<Duration>) -> Guard {
    wait_cv_on(g, timeout, &[])
}

/// Waits for a notification about one of `objs` (any notification when empty).
pub fn wait_cv_on(g: Guard, timeout: Option<Duration>, objs: &[u32]) -> Guard {
    let cv = MY_CV.with(Arc::clone);
    SLEEPERS.lock().unwrap().push((cv.clone(), objs.to_vec()));
    let g = match timeout {
        None => Guard(cv.wait(g.0).unwrap()),
        Some(d) => Guard(cv.wait_timeout(g.0, d).unwrap().0),
    };
    let mut s = SLEEPERS.lock().unwrap();
    if let Some(i) = s.iter().position(|e| Arc::ptr_eq(&e.0, &cv)) {
        s.swap_remove(i);
    }
    drop(s);
    g
}

/// Registers an object and returns its handle.
pub fn new_handle(g: &mut State, obj: u32) -> u32 {
    let h = g.next_handle;
    g.next_handle += 4;
    g.handles.insert(h, obj);
    h
}

/// Object behind a handle (or the current thread's pseudo handle).
pub fn resolve(g: &State, handle: u32) -> Option<u32> {
    if handle == CURRENT_THREAD_HANDLE {
        return thread::current().map(|b| b.kthread);
    }
    g.handles.get(&handle).copied()
}

pub fn state_of(a: u32) -> i32 {
    mem::r32(a + 4) as i32
}

pub fn set_state(a: u32, v: i32) {
    mem::w32(a + 4, v as u32);
}

/// Initialises a dispatcher header at `a`.
pub fn init_header(a: u32, kind: u8, state: i32) {
    mem::w8(a, kind);
    mem::w8(a + 2, 4);
    set_state(a, state);
    mem::w32(a + 8, a + 8);
    mem::w32(a + 0xC, a + 8);
}

fn ready(a: u32) -> bool {
    match mem::r8(a) & 0x7f {
        // A mutant is free (state 1) or recursively acquirable by its owner (OwnerThread at +0x18).
        T_MUTANT => state_of(a) > 0 || mem::r32(a + 0x18) == current_kthread(),
        T_NOTIFICATION_EVENT | T_SYNCHRONIZATION_EVENT | T_NOTIFICATION_TIMER | T_SYNCHRONIZATION_TIMER | T_SEMAPHORE | T_THREAD => state_of(a) > 0,
        t => bad_object(a, t),
    }
}

/// Reports a wait on something that is not a dispatcher object: the waiter's guest call chain and the object's
/// bytes (a freed or reused object, or a wrong address, shows up here).
fn bad_object(a: u32, t: u8) -> ! {
    let chain: Vec<String> = guest_call_chain(WAIT_SP.get(), 12).into_iter().map(crate::modules::describe_address).collect();
    eprintln!("[kernel] wait site {} stack: {}", crate::modules::describe_address(WAIT_SITE.get()), chain.join(" "));
    let words: Vec<String> = (0..16).map(|i| format!("{:08x}", mem::r32(a.wrapping_add(i * 4)))).collect();
    eprintln!("[kernel] object bytes at {a:#010x}: {}", words.join(" "));
    eprintln!("[kernel] before it: {}", (1..=8).map(|i| format!("{:08x}", mem::r32(a.wrapping_sub(i * 4)))).collect::<Vec<_>>().join(" "));
    rt::fatal(&format!("wait on unsupported dispatcher object type {t} at {a:#010x} ({})", describe(a)))
}

fn waitable(t: u8) -> bool {
    matches!(t, T_MUTANT | T_NOTIFICATION_EVENT | T_SYNCHRONIZATION_EVENT | T_NOTIFICATION_TIMER | T_SYNCHRONIZATION_TIMER | T_SEMAPHORE | T_THREAD)
}

/// `ready`, except that an object that was a dispatcher object when the wait began and no longer is has been
/// destroyed since: its owner signalled it and freed it, and the memory was reused before this thread, woken by
/// that signal, took the kernel lock again. On the console the signal satisfies the wait atomically, so the
/// wait ends as satisfied.
fn ready_or_gone(a: u32, entry_type: u8) -> bool {
    let t = mem::r8(a) & 0x7f;
    if !waitable(t) && waitable(entry_type) {
        return true;
    }
    ready(a)
}

fn consume(a: u32) {
    if !waitable(mem::r8(a) & 0x7f) {
        return;
    }
    match mem::r8(a) & 0x7f {
        T_SYNCHRONIZATION_EVENT | T_SYNCHRONIZATION_TIMER => set_state(a, 0),
        T_MUTANT => {
            set_state(a, state_of(a) - 1);
            mem::w32(a + 0x18, current_kthread());
        }
        T_SEMAPHORE => set_state(a, state_of(a) - 1),
        _ => {}
    }
}

/// Reads a guest `LARGE_INTEGER` timeout: null = infinite, negative = relative (100 ns units).
pub fn read_timeout(ptr: u32) -> Option<Duration> {
    if ptr == 0 {
        return None;
    }
    let v = mem::r64(ptr) as i64;
    if v < 0 {
        Some(Duration::from_nanos(v.unsigned_abs().saturating_mul(100)))
    } else {
        let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let now_ft = unix.as_nanos() as i64 / 100 + 116_444_736_000_000_000;
        Some(Duration::from_nanos((v - now_ft).max(0) as u64 * 100))
    }
}

/// Who created a dispatcher object: `(kind, creator's thread, guest return address)`.
static OBJ_INFO: Mutex<Vec<(u32, String, String, u32)>> = Mutex::new(Vec::new());

/// Remembers the creator of the dispatcher object at `a` (the guest address that called the kernel).
pub fn note_object(a: u32, kind: &str, lr: u32) {
    let t = std::thread::current();
    let mut v = OBJ_INFO.lock().unwrap();
    v.retain(|o| o.0 != a);
    v.push((a, kind.to_string(), t.name().unwrap_or("?").to_string(), lr));
}

fn describe(a: u32) -> String {
    let kind = match mem::r8(a) & 0x7f {
        T_NOTIFICATION_EVENT => "notification event",
        T_SYNCHRONIZATION_EVENT => "synchronization event",
        T_MUTANT => "mutant",
        T_SEMAPHORE => "semaphore",
        T_NOTIFICATION_TIMER | T_SYNCHRONIZATION_TIMER => "timer",
        T_THREAD => "thread",
        _ => "?",
    };
    match OBJ_INFO.lock().unwrap().iter().find(|o| o.0 == a) {
        Some(o) => format!("{kind} {a:#010x} (created by {} at {} as {})", o.2, crate::modules::describe_address(o.3), o.1),
        None => format!("{kind} {a:#010x} (header set up by the guest, in {})", crate::modules::describe_address(a)),
    }
}

/// Threads blocked in a kernel wait: `(thread name, objects, since)`.
type Waiter = (String, Vec<u32>, Instant, u32, u32);

static WAITERS: Mutex<Vec<Waiter>> = Mutex::new(Vec::new());

thread_local! {
    /// Guest return address of the kernel wait the thread is entering (for the wait report).
    static WAIT_SITE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Guest stack pointer at that wait (for the call chain in the wait report).
    static WAIT_SP: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Records the guest call site of the wait the current thread is about to start.
pub fn set_wait_site(lr: u32, sp: u32) {
    WAIT_SITE.set(lr);
    WAIT_SP.set(sp);
}

/// Guest call chain (return addresses, innermost first) from stack pointer `sp`, following the back chain.
pub fn guest_call_chain(mut sp: u32, depth: usize) -> Vec<u32> {
    let mut out = Vec::new();
    for _ in 0..depth {
        let bc = runtime::mem::r32(sp);
        if bc <= sp || bc == 0 {
            break;
        }
        out.push(runtime::mem::r32(bc.wrapping_sub(8)));
        sp = bc;
    }
    out
}

/// Number of threads blocked in a kernel wait or sleeping (guest threads at rest).
pub fn blocked_threads() -> usize {
    WAITERS.lock().unwrap().len()
}

/// Waits until every other guest thread is at rest (blocked or sleeping) for `calm`, at most `limit`; returns whether
/// that happened. The calling thread counts as at rest.
pub fn wait_for_quiet(calm: Duration, limit: Duration) -> bool {
    let t0 = Instant::now();
    let mut since = Instant::now();
    while t0.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(2));
        if blocked_threads() + 1 < thread::thread_ids().len() {
            since = Instant::now();
        } else if since.elapsed() >= calm {
            return true;
        }
    }
    false
}

/// Human-readable list of the threads currently blocked in a wait, with what they wait on.
pub fn wait_report() -> String {
    let w = WAITERS.lock().unwrap();
    let mut s = format!("[kernel] {} thread(s) blocked in a kernel wait\n", w.len());
    for (name, objs, since, site, sp) in w.iter() {
        let list: Vec<String> = objs.iter().map(|&o| describe(o)).collect();
        let on = if list.is_empty() { "a sleep".to_string() } else { list.join(" | ") };
        s.push_str(&format!("  {name} for {:.1} s at {} on {on}\n", since.elapsed().as_secs_f64(), crate::modules::describe_address(*site)));
        if std::env::var_os("WN_WAIT_STACK").is_some() {
            let chain: Vec<String> = guest_call_chain(*sp, 8).into_iter().map(crate::modules::describe_address).collect();
            s.push_str(&format!("      stack: {}\n", chain.join(" ")));
        }
    }
    s
}

/// Wait time per (thread, guest call site) since the last `take_wait_stats`: (waits, seconds). Only filled under
/// `WN_FPS_LOG`.
static WAIT_STATS: Mutex<BTreeMap<(String, u32), (u32, f64)>> = Mutex::new(BTreeMap::new());

fn wait_stats_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("WN_FPS_LOG").is_some())
}

/// Drains the per-site wait totals, longest total first.
pub fn take_wait_stats() -> Vec<(String, u32, u32, f64)> {
    let mut m = WAIT_STATS.lock().unwrap();
    let mut v: Vec<_> = std::mem::take(&mut *m).into_iter().map(|((n, site), (c, t))| (n, site, c, t)).collect();
    v.sort_by(|a, b| b.3.total_cmp(&a.3));
    v
}

pub struct WaitMark;
impl WaitMark {
    pub fn new(objs: &[u32]) -> WaitMark {
        let name = std::thread::current().name().unwrap_or("?").to_string();
        if wait_stats_on() {
            static REPORTER: std::sync::Once = std::sync::Once::new();
            REPORTER.call_once(|| {
                std::thread::spawn(|| loop {
                    std::thread::sleep(Duration::from_secs(2));
                    for (n, site, c, t) in take_wait_stats().into_iter().take(40) {
                        eprintln!("[fps]   wait {n} @{} {c}x {t:.2}s", crate::modules::describe_address(site));
                    }
                });
            });
        }
        WAITERS.lock().unwrap().push((name, objs.to_vec(), Instant::now(), WAIT_SITE.get(), WAIT_SP.get()));
        WaitMark
    }
}
impl Drop for WaitMark {
    fn drop(&mut self) {
        let name = std::thread::current().name().unwrap_or("?").to_string();
        let mut w = WAITERS.lock().unwrap();
        if let Some(i) = w.iter().position(|x| x.0 == name) {
            let (name, _, since, site, _) = w.remove(i);
            drop(w);
            if wait_stats_on() {
                let e = since.elapsed().as_secs_f64();
                let mut m = WAIT_STATS.lock().unwrap();
                let slot = m.entry((name, site)).or_insert((0, 0.0));
                slot.0 += 1;
                slot.1 += e;
            }
        }
    }
}

/// Waits for `objs` (guest addresses); returns the NT status (`WAIT_0 + index` or timeout).
pub fn wait_objects(objs: &[u32], all: bool, timeout: Option<Duration>) -> u32 {
    wait_objects_ex(objs, all, timeout, false)
}

/// Queues a user APC on `kthread`; it runs at that thread's next alertable wait.
pub fn apc_queue(kthread: u32, routine: u32, ctx: u32, a1: u32, a2: u32) {
    lock().apcs.entry(kthread).or_default().push_back([routine, ctx, a1, a2]);
    notify();
}

/// Runs, on the calling guest thread, every APC queued for it.
pub fn apc_deliver(c: &mut runtime::PPCContext) {
    let me = current_kthread();
    loop {
        let job = lock().apcs.get_mut(&me).and_then(|q| q.pop_front());
        let Some([routine, ctx, a1, a2]) = job else { return };
        rt::guest_call_args(c, routine, &[ctx, a1, a2]);
    }
}

#[cfg(test)]
fn apc_pending() -> bool {
    lock().apcs.get(&current_kthread()).is_some_and(|q| !q.is_empty())
}

/// A wait for an export: when `alertable` and an APC arrives, runs it and returns `STATUS_USER_APC`.
fn wait_for_export(c: &mut runtime::PPCContext, objs: &[u32], all: bool, timeout: Option<Duration>, alertable: bool) {
    let r = wait_objects_ex(objs, all, timeout, alertable);
    if r == STATUS_USER_APC {
        apc_deliver(c);
    }
    c.ret(r);
}

/// `wait_objects`; with `alertable`, a pending user APC ends the wait with `STATUS_USER_APC` (not delivered here).
pub fn wait_objects_ex(objs: &[u32], all: bool, timeout: Option<Duration>, alertable: bool) -> u32 {
    let deadline = timeout.map(|d| Instant::now() + d);
    let mut g = lock();
    // xam hands kernel handles to the `Ke` waits: those resolve to their objects.
    let mapped: Vec<u32> = objs.iter().map(|&o| if o >= 0xF800_0000 { resolve(&g, o).unwrap_or(o) } else { o }).collect();
    let objs = &mapped[..];
    let mut mark = None;
    // Dispatcher type of each object when the wait began (a bad one is reported by `ready` right away).
    let types: Vec<u8> = objs.iter().map(|&o| mem::r8(o) & 0x7f).collect();
    let ready = |i: usize| ready_or_gone(objs[i], types[i]);
    loop {
        if all {
            if (0..objs.len()).all(ready) {
                objs.iter().for_each(|&o| consume(o));
                return 0;
            }
        } else if let Some(i) = (0..objs.len()).find(|&i| ready(i)) {
            consume(objs[i]);
            return i as u32;
        }
        if alertable && g.apcs.get(&current_kthread()).is_some_and(|q| !q.is_empty()) {
            return STATUS_USER_APC;
        }
        if mark.is_none() {
            mark = Some(WaitMark::new(objs));
        }
        match deadline {
            None => g = wait_cv_on(g, None, objs),
            Some(d) => {
                let now = Instant::now();
                if now >= d {
                    if timeout == Some(Duration::ZERO) {
                        // A poll: guests that spin on one would otherwise pin a core.
                        drop(g);
                        std::thread::sleep(Duration::from_micros(200));
                    }
                    return STATUS_TIMEOUT;
                }
                g = wait_cv_on(g, Some(d - now), objs);
            }
        }
    }
}

pub fn current_kthread() -> u32 {
    thread::current().map(|b| b.kthread).unwrap_or(1)
}

pub fn event_set(ev: u32) -> u32 {
    let _g = lock();
    let prev = state_of(ev);
    set_state(ev, 1);
    notify_obj(ev);
    prev as u32
}

// ---- critical sections (X_RTL_CRITICAL_SECTION: header, lock_count +0x10, recursion +0x14, owner +0x18)

fn cs_enter(cs: u32) {
    let me = current_kthread();
    let mut g = lock();
    loop {
        let owner = mem::r32(cs + 0x18);
        if owner == 0 || owner == me {
            mem::w32(cs + 0x18, me);
            mem::w32(cs + 0x14, mem::r32(cs + 0x14) + 1);
            mem::w32(cs + 0x10, mem::r32(cs + 0x10).wrapping_add(1));
            return;
        }
        g = wait_cv_on(g, Some(Duration::from_millis(50)), &[cs]);
    }
}

fn cs_leave(cs: u32) {
    let _g = lock();
    let rec = mem::r32(cs + 0x14).wrapping_sub(1);
    mem::w32(cs + 0x14, rec);
    mem::w32(cs + 0x10, mem::r32(cs + 0x10).wrapping_sub(1));
    if rec == 0 {
        mem::w32(cs + 0x18, 0);
        notify_obj(cs);
    }
}

// ---- spin locks: a guest word, 0 = free, otherwise the owner's KTHREAD

fn spin_acquire(lock_addr: u32) {
    let a = mem::atomic32(lock_addr);
    let me = current_kthread().to_be();
    let mut spins = 0u32;
    while a.compare_exchange(0, me, std::sync::atomic::Ordering::Acquire, std::sync::atomic::Ordering::Relaxed).is_err() {
        spins += 1;
        if spins > 100 {
            std::thread::yield_now();
        } else {
            std::hint::spin_loop();
        }
    }
}

fn spin_release(lock_addr: u32) {
    mem::atomic32(lock_addr).store(0, std::sync::atomic::Ordering::Release);
}

// ---- DPCs (KDPC: type +0, routine +0xC, context +0x10), run on a kernel worker thread

fn dpc_worker_start() {
    let blocks = thread::new_blocks(0x10000, 0);
    thread::spawn("kernel-dpc", blocks, |ctx| loop {
        let job = {
            let mut g = lock();
            loop {
                if let Some(j) = g.dpc_queue.pop_front() {
                    g.dpc_pending.remove(&j.0);
                    break j;
                }
                g = wait_cv(g, None);
            }
        };
        let (dpc, a1, a2) = job;
        let (routine, context) = (mem::r32(dpc + 0xC), mem::r32(dpc + 0x10));
        rt::guest_call_args(ctx, routine, &[dpc, context, a1, a2]);
    })
    .expect("dpc worker");
}

pub fn dpc_insert(dpc: u32, a1: u32, a2: u32) -> u32 {
    let mut g = lock();
    if !g.dpc_pending.insert(dpc) {
        return 0;
    }
    g.dpc_queue.push_back((dpc, a1, a2));
    let start = !g.dpc_worker_started;
    g.dpc_worker_started = true;
    drop(g);
    if start {
        dpc_worker_start();
    }
    notify();
    1
}

crate::exports! { EXPORTS;
    0x004d, xboxkrnl_004d, "KeAcquireSpinLockAtRaisedIrql", |c| spin_acquire(c.arg(3));
    0x0089, xboxkrnl_0089, "KeReleaseSpinLockFromRaisedIrql", |c| spin_release(c.arg(3));
    0x00b1, xboxkrnl_00b1, "KfAcquireSpinLock", |c| { spin_acquire(c.arg(3)); c.ret(0) };
    0x00b4, xboxkrnl_00b4, "KfReleaseSpinLock", |c| spin_release(c.arg(3));
    0x00b3, xboxkrnl_00b3, "KfLowerIrql", |_c| ();
    0x0085, xboxkrnl_0085, "KeRaiseIrqlToDpcLevel", |c| c.ret(0);
    0x005f, xboxkrnl_005f, "KeEnterCriticalRegion", |_c| ();
    0x007d, xboxkrnl_007d, "KeLeaveCriticalRegion", |_c| ();
    0x006f, xboxkrnl_006f, "KeInitializeDpc", |c| {
        let d = c.arg(3);
        mem::fill(d, 0, 0x28);
        mem::w8(d, 19);
        mem::w32(d + 0xC, c.arg(4));
        mem::w32(d + 0x10, c.arg(5));
    };
    0x007b, xboxkrnl_007b, "KeInsertQueueDpc", |c| { let r = dpc_insert(c.arg(3), c.arg(4), c.arg(5)); c.ret(r) };
    0x0074, xboxkrnl_0074, "KeInitializeSemaphore", |c| {
        let s = c.arg(3);
        init_header(s, T_SEMAPHORE, c.arg(4) as i32);
        mem::w32(s + 0x10, c.arg(5));
        note_object(s, "KeInitializeSemaphore", c.lr as u32);
    };
    0x0088, xboxkrnl_0088, "KeReleaseSemaphore", |c| {
        let s = c.arg(3);
        let _g = lock();
        let prev = state_of(s);
        let limit = mem::r32(s + 0x10) as i32;
        let new = prev.saturating_add(c.arg(5) as i32);
        if new > limit {
            c.ret(STATUS_SEMAPHORE_LIMIT_EXCEEDED);
        } else {
            set_state(s, new);
            notify_obj(s);
            c.ret(prev as u32);
        }
    };
    0x008f, xboxkrnl_008f, "KeResetEvent", |c| {
        let _g = lock();
        let prev = state_of(c.arg(3));
        set_state(c.arg(3), 0);
        c.ret(prev as u32);
    };
    0x009d, xboxkrnl_009d, "KeSetEvent", |c| { let r = event_set(c.arg(3)); c.ret(r) };
    0x00d1, xboxkrnl_00d1, "NtCreateEvent", |c| {
        let kind = if c.arg(5) == 0 { T_NOTIFICATION_EVENT } else { T_SYNCHRONIZATION_EVENT };
        let ev = mem::sys_alloc(0x10, 16);
        init_header(ev, kind, (c.arg(6) != 0) as i32);
        note_object(ev, "NtCreateEvent", c.lr as u32);
        let mut g = lock();
        let h = new_handle(&mut g, ev);
        if c.arg(3) != 0 {
            mem::w32(c.arg(3), h);
        }
        c.ret(STATUS_SUCCESS);
    };
    0x00b0, xboxkrnl_00b0, "KeWaitForSingleObject", |c| {
        set_wait_site(c.lr as u32, c.r[1] as u32);
        wait_for_export(c, &[c.arg(3)], false, read_timeout(c.arg(7)), c.arg(6) != 0);
    };
    0x00fd, xboxkrnl_00fd, "NtWaitForSingleObjectEx", |c| {
        set_wait_site(c.lr as u32, c.r[1] as u32);
        let obj = resolve(&lock(), c.arg(3));
        match obj {
            Some(o) => wait_for_export(c, &[o], false, read_timeout(c.arg(6)), c.arg(5) != 0),
            None => c.ret(STATUS_INVALID_HANDLE),
        }
    };
    // NtWaitForMultipleObjectsEx(count, handles*, wait_type (0 all, 1 any), mode, alertable, timeout*)
    0x00fe, xboxkrnl_00fe, "NtWaitForMultipleObjectsEx", |c| {
        set_wait_site(c.lr as u32, c.r[1] as u32);
        let n = c.arg(3) as usize;
        let g = lock();
        let objs: Option<Vec<u32>> = (0..n).map(|i| resolve(&g, mem::r32(c.arg(4) + 4 * i as u32))).collect();
        drop(g);
        match objs {
            Some(o) => wait_for_export(c, &o, c.arg(5) == 0, read_timeout(c.arg(8)), c.arg(7) != 0),
            None => c.ret(STATUS_INVALID_HANDLE),
        }
    };
    0x00af, xboxkrnl_00af, "KeWaitForMultipleObjects", |c| {
        set_wait_site(c.lr as u32, c.r[1] as u32);
        let n = c.arg(3) as usize;
        let objs: Vec<u32> = (0..n).map(|i| mem::r32(c.arg(4) + 4 * i as u32)).collect();
        wait_for_export(c, &objs, c.arg(5) == 0, read_timeout(c.arg(9)), c.arg(8) != 0);
    };
    // NtQueueApcThread(handle, routine, context, arg1, arg2): user APC for the thread's next alertable wait.
    0x00e3, xboxkrnl_00e3, "NtQueueApcThread", |c| {
        let t = resolve(&lock(), c.arg(3));
        match t {
            Some(t) => {
                apc_queue(t, c.arg(4), c.arg(5), c.arg(6), c.arg(7));
                c.ret(STATUS_SUCCESS);
            }
            None => c.ret(STATUS_INVALID_HANDLE),
        }
    };
    // ObGetWaitableObject(object): dispatcher object to wait on; every object here carries its own header.
    0x0107, xboxkrnl_0107, "ObGetWaitableObject", |c| { let o = c.arg(3); c.ret(o) };
    0x005a, xboxkrnl_005a, "KeDelayExecutionThread", |c| {
        if let Some(d) = read_timeout(c.arg(5)) {
            let _mark = WaitMark::new(&[]);
            std::thread::sleep(d);
        }
        c.ret(STATUS_SUCCESS);
    };
    0x0125, xboxkrnl_0125, "RtlEnterCriticalSection", |c| cs_enter(c.arg(3));
    0x0130, xboxkrnl_0130, "RtlLeaveCriticalSection", |c| cs_leave(c.arg(3));
    0x012e, xboxkrnl_012e, "RtlInitializeCriticalSection", |c| {
        let cs = c.arg(3);
        mem::fill(cs, 0, 0x1C);
        mem::w8(cs, 1);
        mem::w32(cs + 0x10, 0xFFFF_FFFF);
        c.ret(STATUS_SUCCESS);
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use runtime::PPCContext;

    fn setup() {
        mem::init().unwrap();
    }

    #[test]
    fn event_wait_and_timeout() {
        setup();
        let ev = mem::sys_alloc(0x10, 16);
        init_header(ev, T_SYNCHRONIZATION_EVENT, 0);
        assert_eq!(wait_objects(&[ev], false, Some(Duration::from_millis(5))), STATUS_TIMEOUT);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            event_set(ev);
        });
        assert_eq!(wait_objects(&[ev], false, Some(Duration::from_secs(5))), 0);
        t.join().unwrap();
        // a synchronisation event is consumed by the wait
        assert_eq!(wait_objects(&[ev], false, Some(Duration::ZERO)), STATUS_TIMEOUT);
    }

    #[test]
    fn notification_event_stays_signaled_and_wait_all() {
        setup();
        let a = mem::sys_alloc(0x10, 16);
        let b = mem::sys_alloc(0x10, 16);
        init_header(a, T_NOTIFICATION_EVENT, 1);
        init_header(b, T_SYNCHRONIZATION_EVENT, 0);
        assert_eq!(wait_objects(&[a], false, Some(Duration::ZERO)), 0);
        assert_eq!(wait_objects(&[a], false, Some(Duration::ZERO)), 0);
        assert_eq!(wait_objects(&[a, b], true, Some(Duration::ZERO)), STATUS_TIMEOUT);
        event_set(b);
        assert_eq!(wait_objects(&[b, a], false, Some(Duration::ZERO)), 0);
    }

    #[test]
    fn semaphore_counts() {
        setup();
        let s = mem::sys_alloc(0x20, 16);
        let mut c = PPCContext::new();
        c.r[3] = s as u64;
        c.r[4] = 1;
        c.r[5] = 2;
        xboxkrnl_0074(&mut *c);
        assert_eq!(wait_objects(&[s], false, Some(Duration::ZERO)), 0);
        assert_eq!(wait_objects(&[s], false, Some(Duration::ZERO)), STATUS_TIMEOUT);
        c.r[3] = s as u64;
        c.r[4] = 0;
        c.r[5] = 3;
        xboxkrnl_0088(&mut *c);
        assert_eq!(c.r[3] as u32, STATUS_SEMAPHORE_LIMIT_EXCEEDED);
        c.r[3] = s as u64;
        c.r[5] = 2;
        xboxkrnl_0088(&mut *c);
        assert_eq!(c.r[3], 0);
        assert_eq!(wait_objects(&[s], false, Some(Duration::ZERO)), 0);
    }

    #[test]
    fn critical_section_excludes_threads() {
        setup();
        let cs = mem::sys_alloc(0x20, 16);
        let mut c = PPCContext::new();
        c.r[3] = cs as u64;
        xboxkrnl_012e(&mut *c);
        let blocks = thread::new_blocks(0x10000, 0);
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut hs = vec![];
        for _ in 0..3 {
            let counter = counter.clone();
            let b = thread::new_blocks(0x10000, 0);
            hs.push(
                thread::spawn("t", b, move |_| {
                    for _ in 0..200 {
                        cs_enter(cs);
                        cs_enter(cs);
                        let v = counter.load(std::sync::atomic::Ordering::Relaxed);
                        std::hint::black_box(());
                        counter.store(v + 1, std::sync::atomic::Ordering::Relaxed);
                        cs_leave(cs);
                        cs_leave(cs);
                    }
                })
                .unwrap(),
            );
        }
        let _ = blocks;
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 600);
        assert_eq!(mem::r32(cs + 0x18), 0);
        assert_eq!(mem::r32(cs + 0x10), 0xFFFF_FFFF);
    }

    #[test]
    fn spin_lock_roundtrip() {
        setup();
        let l = mem::sys_alloc(4, 4);
        spin_acquire(l);
        assert_ne!(mem::r32(l), 0);
        spin_release(l);
        assert_eq!(mem::r32(l), 0);
    }

    #[test]
    fn apc_ends_alertable_wait_only() {
        setup();
        let ev = mem::sys_alloc(0x10, 16);
        init_header(ev, T_SYNCHRONIZATION_EVENT, 0);
        apc_queue(current_kthread(), 0x1000, 1, 2, 3);
        // a non-alertable wait ignores the APC; an alertable one is interrupted
        assert_eq!(wait_objects_ex(&[ev], false, Some(Duration::ZERO), false), STATUS_TIMEOUT);
        assert_eq!(wait_objects_ex(&[ev], false, Some(Duration::from_secs(5)), true), STATUS_USER_APC);
        assert!(apc_pending());
        lock().apcs.clear();
        assert!(!apc_pending());
    }

    #[test]
    fn timeouts() {
        setup();
        let p = mem::sys_alloc(8, 8);
        mem::w64(p, (-10_000i64) as u64); // 1 ms
        assert_eq!(read_timeout(p), Some(Duration::from_millis(1)));
        assert_eq!(read_timeout(0), None);
    }
}

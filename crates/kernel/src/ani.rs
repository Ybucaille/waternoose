//! `Ani*`: the boot animation's life cycle as xam sees it. On the console the kernel runs the animation on its
//! own thread while xam starts; xam blocks on it (`AniBlockOnAnimation`, `0x816A02A0` in the 17559 xam) before it
//! launches the dashboard and tells it the dashboard is ready (`AniTerminateAnimation`), which lets the
//! animation end at the end of its timeline (the boot animation's export #2 with 0, `docs/bootanim.md`).
//! Without an animation running (`activate` never called) both return at once.

use runtime::mem;
use std::sync::Mutex;

struct Ani {
    /// Guest notification event, signalled when the animation's `Start` has returned.
    done: u32,
    /// Guest address of the animation's export #2 ("the dashboard is ready").
    ready: u32,
}

static ANI: Mutex<Option<Ani>> = Mutex::new(None);

/// Declares that the boot animation runs in this process; `ready` is its export #2.
pub fn activate(ready: u32) {
    let done = mem::sys_alloc(0x10, 4);
    crate::sync::init_header(done, 0, 0); // notification event, not signalled
    *ANI.lock().unwrap() = Some(Ani { done, ready });
}

/// The animation's `Start` returned: wakes whoever blocks on it.
pub fn finished() {
    let done = ANI.lock().unwrap().as_ref().map(|a| a.done);
    if let Some(ev) = done {
        crate::sync::event_set(ev);
    }
}

/// dash is ready to open its device: tells the animation it may end (its export #2 with 0), then blocks the calling
/// guest thread until the animation has ended, so that the animation owns the GPU alone first. Returns at once
/// when no animation runs.
pub fn dash_ready(c: &mut runtime::PPCContext) {
    let (ready, done) = match ANI.lock().unwrap().as_ref() {
        Some(a) => (a.ready, a.done),
        None => return,
    };
    eprintln!("[kernel] dash is ready: the boot animation may end");
    runtime::rt::guest_call_args(c, ready, &[0]);
    crate::sync::wait_objects(&[done], false, None);
    eprintln!("[kernel] the boot animation ended");
}

crate::exports! { EXPORTS;
    0x0262, xboxkrnl_0262, "AniBlockOnAnimation", |c| {
        // Returns at once: xam calls it on dash's title thread before dash has run anything, and the animation only
        // ends once dash is ready (`dash_ready`). dash waits for the end where it needs the GPU (`wait_finished`).
        c.ret(0);
    };
    0x0263, xboxkrnl_0263, "AniTerminateAnimation", |c| {
        let ready = ANI.lock().unwrap().as_ref().map(|a| a.ready);
        if let Some(f) = ready {
            eprintln!("[kernel] AniTerminateAnimation: the dashboard is ready, the animation may end");
            runtime::rt::guest_call_args(c, f, &[0]);
        }
        c.ret(0);
    };
}

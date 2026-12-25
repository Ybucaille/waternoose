# The GPU thread

Goal: the native Direct3D work (state sync, geometry, textures, Vulkan, present) leaves the guest's render thread and
runs on one host thread, `gpu-exec`, behind the guest as the console's GPU does.

Why all of it and not only the Vulkan recording: in Far Cry 3's cage at 22 images/s, a 2 s window of the render thread
(guest-113) holds about 1.1 s of draws, resolves and present, of which only about 0.2 s is pipeline, descriptor and
command recording. Moving the whole leaves about 20 ms per frame on guest-113 and 25 ms on `gpu-exec` (estimate from
the stage clocks), under the 33 ms of 30 images/s.

## Why it is sound

The console's GPU reads vertex, index, constant and texture memory some time after the call that draws, and the guest
only reuses that memory once a fence or a ring callback says so. Those go through the primary ring, which the `gpu-cp`
thread executes (`crates/kernel/src/pm4.rs`). So guest memory need not be copied at the call, provided that no fence,
interrupt or other visible packet passes before the native work that precedes it in guest order is done.

What the console latches at the call must be copied:

- the device state (the snapshots of `native.rs` already do this for command buffers);
- the headers of the objects the call names. Direct3D turns them into fetch constants and register values in the
  command stream, so a game may rewrite or free a header as soon as the call returns. Far Cry 3 does: read late, the
  destination of a Resolve gave sizes such as 4443x26241.

## Latched headers

Each operation carries the headers of what it references, copied at the call (at the recording for a command buffer):
the sixteen textures, the render targets and depth surface, the vertex and index buffers, the destination of a Resolve
or of the end of tiling, the front buffer of a present (`crates/gpu/src/latch.rs`). Before it runs an operation,
`gpu-exec` puts them in its thread's table ((object, kind) to header words), and the header readers of `decode` look
there first, guest memory only for an object never latched; other threads have an empty table. The table keeps the last
latched header of an object, for later reads by operations that do not name it (aliases of an earlier Resolve).
Consecutive operations share an unchanged set, which is then not put in again. A set is read with one system call, so
that a leftover binding to unmapped memory is left out instead of faulting.

Still read late, on `gpu-exec`: the shader objects and containers (at the bind, and at the first use of a container).
Vertex declarations are copied at their creation.

## Looking at guest memory once

What the guest wrote before queuing an item is visible to `gpu-exec` once it has read an `enqueued` count that covers
the item. So bytes compared or hashed at that point serve every item up to the count: their data was written before
their calls (`native::Stamp`). The mirrors of the indexed vertex streams and the hashed (untracked) textures are read
again only for a later item. A write-back by `gpu-exec` itself forgets these marks. On the synchronous path every look
is made again.

## Queue

- One FIFO of items, one consumer. Items carry a sequence number; `enqueued` and `completed` are atomics, with a
  condition variable for waiters. Producers push in guest call order (the push is under one lock).
- Items: a direct operation (`Op::Draw` / `Clear` / `Resolve`, with snapshot and texture bindings), begin and end of
  tiling, a submitted parent (the list of `Arc<Buffer<Op>>`, not copied), present (frame number, front buffer), and
  creations (shader object to container, vertex declaration elements).
- A direct call takes the same snapshot as a recorded one, shared with the previous direct operation when the device
  structure is unchanged. Pointers to caller memory (rectangles, user vertices, clear colours, `BeginVertices`
  scratch) are read at the call.
- The waits for a job's run (`wait_job_run`, `submit_when_run`) stay on the guest thread: `gpu-exec` never waits for
  the guest, only for Vulkan. This is what rules out a deadlock.
- Bounds: `Swap` returns once at most one earlier present is still queued; a push blocks above a fixed item count.
- An error is reported as today. A panic on `gpu-exec` ends the process: a dead consumer would hang the guest.

## State ownership

`STATE`, `GPU` and the replay scratch belong to `gpu-exec` while the queue is in use. A guest call must never take a
lock that `gpu-exec` holds during a draw, or the guest waits for the draw again. The guest side keeps only what a
snapshot does not hold: the sixteen texture bindings of the main device, in their own small lock. The other setters
have nothing to record (`sync_bindings` reads the snapshot).

The frame number seen by code running on `gpu-exec` (logs, caches, `runtime_fresh`) is that of the item, not
of the guest. `watch::tick` moves to the present item.

## Ordering with the ring

`gpu-cp` reads `CP_RB_WPTR`, then samples `enqueued` (in that order: every operation called before the kick is then
counted). It also looks at the pointer while it waits (for the queue or for `WAIT_REG_MEM`) and after an interrupt
handler, noting each new value with its own sample, and then executes the ring kick by kick: a fence does not wait for
operations called after a later kick. The list is bounded (the last entry absorbs what does not fit, waiting longer) and
forgotten when the ring is set up again. Before the first packet of a kick with an effect the guest can see
(`INTERRUPT`, `EVENT_WRITE_SHD`, `MEM_WRITE`, `COND_WRITE` to memory, scratch write-back, read pointer write-back) it
waits until `completed` reaches the kick's sample; the read pointer is written back after each kick. This holds a fence
a little longer than needed (operations called between the fence and the kick count too), never less. The kernel crate
does not depend on the gpu crate: the wait is a hook that `run` installs.

## Buffer locks

A game may rewrite a dynamic buffer as soon as `Lock` returns, and on the console `Lock` itself waits while the GPU
reads the buffer, unless its flags promise to keep the data (`D3DLOCK_NOOVERWRITE`, `D3DLOCK_READONLY`). Nothing marks
a resource busy for a native draw, so the hook on `VertexBuffer_Lock` / `IndexBuffer_Lock` waits until the last queued
item that names the buffer is done. Memory the game writes without a `Lock` is not covered.

## When it stays synchronous

- The ring is not live (`ring_live()` false): the fence mailbox is then written by the native calls themselves, so
  each call must be complete on return.
- A layout without a verified snapshot (`SNAPSHOT_SIZE` holds for the 17559 layout only).
- `WN_NO_GPU_THREAD=1`, for comparison.

Going from synchronous to queued (the ring becoming live) happens once, and the synchronous path never runs while
items are pending.

## Checks

- `WN_GPU_THREAD_CHECK=N`: each draw hashes its indices and the vertices they reach, at the call (at the submit for a
  replayed one) and again when it executes; only the streams its declaration names are compared. The 2 s report counts
  the differences, direct and replayed apart, by what differs first (indices, vertex attributes, streams read by
  computed fetches, whose hashed range is only a guess) and how many of those buffers were locked since the call. The
  first 20 differences from frame N on are written out. Differences mean that the guest reuses memory without waiting
  for a fence we hold back.
- The 2 s report also gives, per window, the time the guest waited (swap bound, full queue), the time `gpu-cp`
  waited and the time `gpu-exec` was idle.
- Images must match the synchronous path: boot animation (`--fixed-dt`), dashboard, Geometry Wars, the FC3 cage.

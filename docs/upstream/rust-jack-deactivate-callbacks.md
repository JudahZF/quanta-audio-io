# Draft: rust-jack issue and pull request

Status: **draft, not posted.** Target: <https://github.com/RustAudio/rust-jack>
(crate `jack`). Checked against release 0.13.5, which is also `main` at
`50adcd0` (2026-02-01). No open or closed issue covers it (searched for
`clear_callbacks`, `on_info_shutdown`, `deactivate`, `mark_invalid`).

Why it matters to Quanta: `quanta-audio-io` never calls
`AsyncClient::deactivate()` because of this bug (`src/linux.rs`, see the
`Stream` comment and `stop`; README "JACK"). When a fixed release exists,
it can deactivate on stop again.

Files next to this one:

- `0001-clear-all-callbacks.patch`: the fix, against 0.13.5.
- The repro is inline below.

---

## Issue

**Title:** `AsyncClient::deactivate` leaves the info-shutdown callback pointing at freed memory

**Body:**

After `AsyncClient::deactivate()` returns, JACK still holds the info-shutdown
callback (and the other notification callbacks) with a pointer to the freed
`CallbackContext`. If the JACK server stops while the caller keeps the
returned `Client`, JACK calls `shutdown::<N, P>` with that dangling pointer.
This is a use-after-free in safe code.

### Cause

`CallbackContext::register_callbacks` registers 12 callbacks with
`data_ptr` = the boxed `CallbackContext`, including
`jack_on_info_shutdown`:

https://github.com/RustAudio/rust-jack/blob/50adcd004d8af444c65d3cf8bded74e699434a82/src/client/callbacks.rs#L578-L601

`AsyncClient::maybe_deactivate` calls `jack_deactivate`, then
`clear_callbacks`, then gives the box back. `deactivate()` moves the client
and the handlers out of the box and frees it:

https://github.com/RustAudio/rust-jack/blob/50adcd004d8af444c65d3cf8bded74e699434a82/src/client/async_client.rs#L97-L127

But `clear_callbacks` clears only the thread-init and process callbacks:

https://github.com/RustAudio/rust-jack/blob/50adcd004d8af444c65d3cf8bded74e699434a82/src/client/callbacks.rs#L500-L504

JACK calls the info-shutdown callback when the server goes away, also for an
inactive client. So after `deactivate()`, a server stop runs
`shutdown::<N, P>` on freed memory. (`Drop for AsyncClient` is not affected:
dropping the box closes the client first, because `client` is the first field
of `CallbackContext`.)

### Reproduction

jack2 1.9.22, dummy driver, Linux x86_64, Rust 1.95, `jack = "=0.13.5"`.
A global allocator fills freed memory with `0xAB` before it frees it, so a
read through the stale pointer shows up.

```rust
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

struct Poison;

unsafe impl GlobalAlloc for Poison {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe {
            ptr.write_bytes(0xAB, layout.size());
            System.dealloc(ptr, layout);
        }
    }
}

#[global_allocator]
static ALLOC: Poison = Poison;

static SHUTDOWN_CALLS: AtomicUsize = AtomicUsize::new(0);
static SEEN_MARKER: AtomicUsize = AtomicUsize::new(0);

struct Notify {
    marker: usize,
}

impl jack::NotificationHandler for Notify {
    unsafe fn shutdown(&mut self, _: jack::ClientStatus, _: &str) {
        SEEN_MARKER.store(self.marker, Ordering::SeqCst);
        SHUTDOWN_CALLS.fetch_add(1, Ordering::SeqCst);
    }
}

fn main() {
    let (client, _) =
        jack::Client::new("uaf_repro", jack::ClientOptions::NO_START_SERVER).unwrap();
    let active = client
        .activate_async(Notify { marker: 0x1234_5678 }, ())
        .unwrap();
    let (client, notify, ()) = active.deactivate().unwrap();
    println!("deactivated; handler returned with marker {:#x}", notify.marker);
    println!("READY"); // now stop the server
    for _ in 0..100 {
        if SHUTDOWN_CALLS.load(Ordering::SeqCst) > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("shutdown calls after deactivate: {}", SHUTDOWN_CALLS.load(Ordering::SeqCst));
    println!("marker seen in the callback: {:#x}", SEEN_MARKER.load(Ordering::SeqCst));
    drop(client);
}
```

Run it against a private server and stop the server after `READY`:

```sh
jackd -n repro -d dummy -r 48000 -p 256 &
JACK_DEFAULT_SERVER=repro ./target/debug/jack-uaf &
# after READY:
kill -TERM %1
```

Output with 0.13.5:

```text
deactivated; handler returned with marker 0x12345678
READY
shutdown calls after deactivate: 1
marker seen in the callback: 0xabababababababab
```

The handler was already returned to the caller, but JACK still called
`shutdown` on the freed copy: the marker reads back as the poison bytes.
Without the poisoning allocator the call usually reads stale but intact
memory, so the bug is easy to miss; a write in `shutdown` corrupts the heap.

### Expected

After `deactivate()` returns, JACK holds no callback that points at the
freed `CallbackContext`, and a server stop does not call into the handler.

### Fix

Clear every callback that `register_callbacks` sets, in `clear_callbacks`.
The client is inactive at that point, so JACK accepts the changes. PR: (link).

---

## Pull request

**Title:** Clear every registered callback in `clear_callbacks`

**Body:**

Fixes #(issue).

`register_callbacks` sets 12 callbacks with a pointer to the boxed
`CallbackContext`, but `clear_callbacks` cleared only thread-init and
process. After `AsyncClient::deactivate()` frees the context, a server
shutdown called the info-shutdown callback on freed memory.

This change clears all of them: thread init, info shutdown, process, sync,
freewheel, buffer size, sample rate, client registration, port
registration, port connect, graph order and xrun. `maybe_deactivate` calls
it after `jack_deactivate`, so the client is inactive, as JACK requires. It
also removes the old TODO ("Freezes on my system"); I saw no freeze with
jack2 1.9.22.

Tested on Linux x86_64, jack2 1.9.22 with the dummy driver:

- The repro in the issue: 1 call on freed memory before, 0 calls after.
- Activate, deactivate, activate again, deactivate again, then stop the
  server: works, and 0 calls (registering after a clear still works).
- The crate's tests, each in its own process (as `cargo nextest` runs them),
  against `jackd -d dummy -r 44100 -p 1024` as in CI: the same results
  before and after. 27 pass. The same 5 fail without the patch too on this
  machine (4 `properties::metadata` tests and
  `tests::time::one_second_is_sample_rate_frames`).
  `messages_in_midi_ports_are_forwarded` sometimes hangs, with and without
  the patch (once in 7 runs each).

```diff
--- a/src/client/callbacks.rs
+++ b/src/client/callbacks.rs
@@ -488,18 +488,32 @@
 ///
 /// This is mostly for use within the jack crate itself.
 ///
+/// It clears every callback that `CallbackContext::register_callbacks` sets,
+/// so that JACK keeps no pointer to a `CallbackContext` after it is freed.
+/// The info-shutdown callback matters most: JACK calls it when the server
+/// stops, also for a client that is no longer active.
+///
 /// Returns `Err(Error::CallbackDeregistrationError)` on failure.
 ///
 /// # Unsafe
 ///
 /// * Uses ffi calls, be careful.
-///
-/// # TODO
-///
-/// * Implement correctly. Freezes on my system. Maybe this makes sense now? it doesn't disturb my program
+/// * `client` must be inactive: JACK refuses to change the callbacks of an
+///   active client.
 pub unsafe fn clear_callbacks(client: *mut j::jack_client_t) -> Result<(), Error> {
-    j::jack_set_thread_init_callback(client, None, std::ptr::null_mut());
-    j::jack_set_process_callback(client, None, std::ptr::null_mut());
+    let null = std::ptr::null_mut();
+    j::jack_set_thread_init_callback(client, None, null);
+    j::jack_on_info_shutdown(client, None, null);
+    j::jack_set_process_callback(client, None, null);
+    j::jack_set_sync_callback(client, None, null);
+    j::jack_set_freewheel_callback(client, None, null);
+    j::jack_set_buffer_size_callback(client, None, null);
+    j::jack_set_sample_rate_callback(client, None, null);
+    j::jack_set_client_registration_callback(client, None, null);
+    j::jack_set_port_registration_callback(client, None, null);
+    j::jack_set_port_connect_callback(client, None, null);
+    j::jack_set_graph_order_callback(client, None, null);
+    j::jack_set_xrun_callback(client, None, null);
     Ok(())
 }
```

Not covered: PipeWire's JACK library (`pipewire-jack`). I tested jack2 only.

---

## Second, separate issue (optional)

Found while reading the same code; not reproduced.

**Title:** `CallbackContext::mark_invalid` sets `is_valid_for_callback` to `true`

**Body:**

`mark_invalid` is documented as "Mark the callback context as invalid", and
`is_valid_for_callback` is documented as "This becomes false after ... an
event that causes processing to quit". But the method stores `true`:

https://github.com/RustAudio/rust-jack/blob/50adcd004d8af444c65d3cf8bded74e699434a82/src/client/callbacks.rs#L542-L545

So after a callback panics, or `process` returns `Control::Quit`, `from_raw`
still returns the context, and later callbacks still run on a handler that
panicked. The fix is one line:

```diff
     pub fn mark_invalid(&mut self, did_panic: bool) {
-        self.is_valid_for_callback.store(true, Ordering::Relaxed);
+        self.is_valid_for_callback.store(false, Ordering::Relaxed);
         self.has_panic.store(did_panic, Ordering::Relaxed);
     }
```

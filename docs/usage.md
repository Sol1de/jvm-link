# Using jvm-link

Start with the [installation and quick example](../README.md#quick-start).
Use the generated Rust API documentation for exact signatures and error fields.

## Connecting to the host JVM

`unsafe { Connection::connect_existing() }` discovers the JVM in the current
process and admits Java 21. It neither creates nor destroys a JVM and retains
no permanent caller attachment after successful construction.

The constructor is unsafe because a valid pointer cannot prove that the host
will keep the JVM alive. The caller must ensure that both the JVM and `jvm.dll`
remain available throughout discovery, operations and cleanup, until all exported
global references have been released. This includes globals held by errors and,
with JVMTI enabled, sessions and pending environment disposal. Closing or dropping
the connection does not end this obligation while any of these resources remain.
Keeping the DLL loaded alone does not establish JVM liveness.

Discovery errors distinguish an absent module or symbol, no VM, multiple VMs,
invalid pointers or counts, and JNI failures. Unsupported runtimes return
`UnsupportedJavaVersion`; an absent or invalid runtime version property returns
`JavaVersionUndetermined`. JNI and Java failures retain their structured causes.

If construction returns `ConnectionFailed { source, connection }`, validation
failed with cleanup still outstanding. Keep the returned connection and retry
its `close()` on the owning thread before that thread exits. It permits cleanup
only; it cannot run operations.

## Running operations

`with_env` runs a synchronous closure on the current thread in a fresh local
frame. Existing thread attachments are borrowed and never detached by jvm-link.
A detached thread is attached as a daemon and detached after its last owning
scope exits. These rules also apply to early errors and Rust unwinding.

```rust
use jvm_link::{Connection, Result};

fn greeting(connection: &Connection) -> Result<String> {
    connection.with_env(|env| {
        let local = env.new_string("hello from Rust")?;
        Ok(local.try_to_string(env)?)
    })
}
```

The returned value must be independent of the local frame. Owned Rust values
and binding globals may escape; environments and local references may not escape
or move to another thread, even through a scoped thread. A scope cannot survive
an `await`. `Connection` itself is `Send + Sync` and can be shared by reference or
`Arc`; it has no `Clone` implementation.

Operations may nest. Let an inner scope finish before using the outer environment
again: frames are ordered, and the binding may panic on incorrect use. Each
scope has its own frame; inner cleanup never detaches an outer scope's thread.
Batch related work to avoid repeated attachment costs. For long loops, use the
binding's subframes or temporary-reference management to bound local references.
Dropping a plain local wrapper alone does not delete its JNI reference.

The full `jni` binding is reexported as `jvm_link::jni`. Class names, signatures
and class loaders remain the consumer's responsibility; `FindClass` on a native
thread does not automatically find application classes. Java calls can block,
reenter native code or mutate the host. Scopes provide no forced cancellation
or application isolation. Resources and permanent attachments created directly
through the binding remain the consumer's responsibility.

## Keeping Java objects beyond a scope

Create a binding `Global<T>` inside the scope when a Java object must outlive
the local frame:

```rust
use jvm_link::{Connection, Result};

fn keep_string(connection: &Connection) -> Result<()> {
    let global = connection.with_env(|env| {
        let local = env.new_string("kept beyond this frame")?;
        Ok(env.new_global_ref(&local)?)
    })?;

    connection.with_env(move |_| {
        drop(global);
        Ok(())
    })
}
```

A global keeps its Java object alive until released. `Global<T>` does not
implement `Clone`: use `Arc<Global<T>>` for shared Rust ownership, or create
another JNI global with `Env::new_global_ref`. Cross-thread reference access
does not make the Java object safe for concurrent mutation.

Prefer releasing globals, including throwables in errors, inside an attached
scope. On a detached thread the binding may temporarily attach to delete a
global; those attachments follow the binding's cleanup behavior and are not
tracked as jvm-link scope ownership. Globals may outlive a closed connection,
but must never outlive the host JVM.

## Exceptions and operation errors

Public error enums are non-exhaustive. Match typed variants and causes;
`Display` text is diagnostic and is not a stable retry protocol.

| Situation | Result |
| --- | --- |
| A Java exception is pending on scope entry | `PendingJavaException`; the closure does not run and the host exception remains unchanged. |
| Attachment or local-frame setup fails | `Attach` or `Frame`, retaining the JNI cause. The closure does not run. |
| A binding operation returns an error without a pending exception | The operation error passes through; `?` converts binding errors to `Operation`. |
| An operation leaves a Java exception pending, even after returning `Ok` | `JavaException` holds a global throwable and any simultaneous operation error; the pending exception is cleared. |
| Promoting the throwable to a global fails | `ExceptionCapture` holds the typed JNI cause and any operation error. No throwable is claimed recovered; secondary exceptions are cleared before cleanup. |
| Operation and detachment both fail | `Cleanup` retains the owner thread, JNI cleanup cause and operation error. |

Already-caught binding errors, including `CaughtJavaException`, pass through
unchanged when no exception remains pending. Frame allocation exceptions are
normalized too, before detachment. Capture does not call Java to obtain diagnostic
strings or stack traces; inspect or rethrow a retained throwable in a later scope.

A Rust panic continues unwinding after cleanup. Operation exceptions are cleared
and temporary throwable globals released before frame cleanup. Cleanup failures
during unwinding are retained for explicit shutdown to report.

## Closing and retrying cleanup

Call `close()` explicitly before owner threads exit. It takes `&self`, keeps
the connection available for retries, and never destroys the host JVM.

| State | Behavior |
| --- | --- |
| Open | New scopes and JVMTI session reservations are admitted. |
| Closing | New work returns `Closing`; previously admitted work finishes normally. |
| Closed | New work returns `Closed`; repeated `close()` returns `Ok(())`. |

The first close begins Closing. It does not wait for active scopes or sessions:
it returns `Busy { active_scopes }` until they finish. Calling close inside an
operation therefore returns Busy without deadlocking. Shutdown never invalidates
an active frame or interrupts a callback.

When cleanup fails, retain the connection and coordinate retries:

- `Cleanup`: retry on the thread that owns the attachment. Only that thread
  can detach it.
- `CleanupPending { owners }`: those threads must finish or retry their own
  cleanup. Another thread cannot detach them. Ownership is shared per VM, so
  another connection's active attachment can also appear here, including one
  owned by the calling thread.
- A retained unwind or Drop error can be reported even after a successful
  cleanup retry. After observing the error, call close again to finish the
  state transition. Simultaneous cleanup errors retain the earlier cause.

`Drop` only attempts owner-thread cleanup. It does not wait for remote work,
panic or perform diagnostic I/O, and it does not consume unreported errors.
Pending ownership and errors survive connection destruction and can be retried
on the same owner thread through a later connection to that VM. Once the owner
thread exits, remote cleanup cannot repair its attachment. A residual leak is
preferred to releasing a resource still in use.

Exported globals are not collected by close or kept in a hidden reference
registry. Release them separately while the JVM is alive.

## Optional JVMTI sessions

Enable the `jvmti` Cargo feature to use `JvmtiSession` and `JvmtiCapabilities`.
The default build uses JNI only. Sessions request JVMTI 21; they expose no raw
handle, callbacks or event notifications.

Reserve a session with `connection.jvmti_session()`. Keep it in the caller and
pass it by mutable reference so cleanup errors leave a handle available to retry:

```rust
use jvm_link::{JvmtiCapabilities, JvmtiSession, Result};

fn inspect(session: &mut JvmtiSession<'_>) -> Result<()> {
    let opened = session.open(&JvmtiCapabilities::default());
    // Attempt cleanup even if opening failed; the caller retains failed cleanup.
    session.close()?;
    opened
}
```

Reservation borrows the connection and counts as active work. It performs no
JVMTI call until `open(&capabilities)`. Default capabilities request none;
repeated opens add explicitly requested capabilities to the same environment.
Unsupported requests are left to the host to reject. A failed open keeps the
session available for cleanup, including after capability or attachment-cleanup
failure. Sessions cannot be transferred or shared between threads.

`session.close()` is explicit, idempotent and retryable. Once it begins, further
opens are rejected. Keep the session and retry failed close on its owner thread,
even if the connection is Closing. The reservation is released on successful
close or Drop. Successful environment disposal clears its pointer before
attachment cleanup, preventing a second disposal if detachment fails.

If session Drop cleanup fails, its exact remaining environment and error move
to the VM's owner-thread cleanup registry. Retry `Connection::close()` on that
thread, through the original or a later connection. Other threads receive
`CleanupPending`, including while a retry is running. A successful disposal can
still report a retained error once; call close again after observing it. Pending
environments and errors require a live host until released.

JVMTI call failures return `Jvmti { operation, code }`, preserving unknown
numeric codes. Malformed pointers or missing required function slots return
`InvalidJvmtiEnvironment`; GetEnv failures retain their JNI cause as `Operation`.
These variants exist only with the feature enabled.

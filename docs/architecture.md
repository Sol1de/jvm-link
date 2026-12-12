# Architecture and maintenance

The [usage guide](usage.md) describes the public behavior. This guide explains
the internal boundaries and choices that maintainers need to preserve.

## Modules and dependencies

| Module | Responsibility |
| --- | --- |
| `src/lib.rs` | Public exports, structured errors, crate documentation and contract doctests. |
| `src/connection.rs` | Opaque connection, Java admission, active-work counting and shutdown state. |
| `src/vm_lookup.rs` | Discovery through the loaded DLL and validation of returned VM pointers. |
| `src/scope.rs` | Thread attachment ownership, local frames, exceptions and shared cleanup tracking. |
| `src/config.rs` | Embedded configuration parsing and validation. |
| `src/jvmti.rs` | Optional JVMTI session ownership, capabilities, retransformation and retryable disposal. |
| `src/jvmti/class_file_load.rs` | Class file hook dispatch, bytecode handoff and callback draining. |

Implementation modules are private. `Connection` exposes inherent methods;
no public backend trait or raw VM accessor is required.

The crate pins `jni` 0.22.4 with default features disabled and without
`invocation`. It reuses the binding's `Env`, frames, references and errors rather
than maintaining another JNI SDK. Low-level calls use `jni::sys` only where the
binding cannot provide the required ownership behavior. The reexport
`jvm_link::jni` makes binding types part of the public API; incompatible binding
upgrades require a compatibility review. Version 0.22 uses `Env` and `Global<T>`;
older examples using `JNIEnv` do not describe this API.

The optional `jvmti` feature uses raw types from pinned `jvmti-bindings` 3.0.2.
It shares JNI attachment and exception machinery with the core. JVMTI environment
and function-table pointers, required function slots and return codes are checked.

## Embedded configuration

The root `config.toml` contains fields directly, without sections. A single
`Config` struct deserializes the file embedded by `include_str!` and caches it
with `OnceLock`. TOML and Serde provide parsing and typed validation. Missing or
unknown fields, invalid TOML and unsupported JNI versions are rejected. Invalid
embedded configuration panics before scope JNI calls; there is no fallback.

Only `jni_version = "1.8"` is accepted. This selects the baseline interface for
GetEnv and attachment, not the Java runtime. No configuration file is read from
the host's working directory; changes require rebuilding. Unit tests validate
the shipped configuration.

## Discovering an existing VM

`vm_lookup` uses `GetModuleHandleW` and `GetProcAddress` to resolve
`JNI_GetCreatedJavaVMs` from the already-loaded `jvm.dll`. It does not load the
DLL or change its reference count, create a VM or call `DestroyJavaVM`.

Discovery checks JNI status before reading outputs. One buffered VM slot is
enough: the returned count identifies ambiguous results even above capacity.
Negative or unwritten counts return `InvalidVmCount`, zero returns `NoVm`, and
counts greater than one return `MultipleVms`. The VM pointer and invocation-table
pointer must be non-null and aligned before conversion to `NonNull<JavaVM>`.
The Windows system ABI is used for the export.

These structural checks cannot prove arbitrary memory validity. The host export
must supply readable pointer storage, and the unsafe caller must prevent JVM or
module shutdown. Discovery calls no VM methods and does not initialize the
binding's VM singleton. Compatibility validation belongs to the connection.

## Java, JNI and binding versions

Three versions have different roles:

| Version | Current role |
| --- | --- |
| Java runtime | Java 8, 17 and 21 are admitted. |
| JNI interface | JNI 1.8 is requested for baseline calls; the reported interface must be at least 1.8. |
| JVMTI interface (`jvmti` feature) | JVMTI 1.2 on Java 8, JVMTI 17 on Java 17 and JVMTI 21 on Java 21; `SetEventCallbacks` passes the runtime's exact callback-table prefix size. |
| Rust binding | `jni` 0.22.4 supplies the Rust types and wrappers. |

`GetVersion` reports the JNI interface, not the Java runtime. Connection
validation uses a technical scope to read and parse `java.specification.version`
(`"1.8"` normalizes to `8`). Only Java 8, 17 and 21 are admitted; missing or
invalid values are not silently treated as a supported version.
Host code can modify this property, so it cannot replace JNI capability checks.
Each successful connection retains the admitted Java runtime and detected JNI version.

On validation failure the connection becomes Closing. If cleanup is outstanding,
`ConnectionFailed` returns the cause and a connection for owner-thread retries.
No operation is admitted on that failed connection.

Supporting another runtime requires reviewing binding compatibility, actual JNI
and JVMTI calls and runtime differences, updating the centralized admission
policy (`JavaRuntime`), and running dedicated real-host tests. Discovery,
connections and ownership stay shared. Multi-version support means separate host
executions, not managing multiple JVMs in one process. Check interface
availability before introducing newer calls.

## Scope ownership and concurrency

Scope admission and the Open-to-Closing transition use the same short connection
lock. An admission guard counts active work until attachment cleanup completes,
including during unwinding. No connection lock spans JNI, Java or user callbacks.

For each scope, the attachment layer:

1. Calls GetEnv and borrows an existing attachment without taking ownership.
2. Attaches as a daemon only for `JNI_EDETACHED`; other errors stop the scope.
3. Tracks ownership and nesting depth in thread-local state keyed by VM address.
4. Borrows an `AttachGuard`, opens a fresh binding frame and runs the operation.
5. Normalizes exceptions, releases the frame and detaches only the last owning
   scope. Finally the connection admission is released.

Environments are never stored in shared or thread-local ownership state, and no
TLS borrow spans JNI or callbacks. Failed detachments remain owned at depth zero;
`retry_cleanup` acts only on the current thread. A new nested scope cannot detach
an active outer scope, even through another connection.

The narrow unsafe boundary handles GetEnv, AttachCurrentThreadAsDaemon,
DetachCurrentThread and temporary borrowed-environment conversion. Return codes
and pointers are validated before use. In `jni` 0.22.4, `AttachConfig` does not
expose daemon mode; guard Drop logs detach failures, and explicit detachment
consumes the guard. Those helpers alone cannot preserve retryable ownership.

Exception capture uses `exception_occurred`, `exception_clear` and
`new_global_ref`, and explicitly deletes the temporary throwable local even when
frame allocation failed. The binding's `exception_catch` can substitute an error
with a null global on promotion failure; the internal path preserves the typed
JNI cause. See [usage](usage.md#exceptions-and-operation-errors) for error policy.

## Shared cleanup registry

A process-wide registry records VM addresses, owner thread IDs and unreported
cleanup errors from daemon attachment through successful detachment and error
observation. It stores no JNI environment. The registry lets connections to the
same VM report ownership without detaching another thread or an active scope.
Unreported unwind/Drop errors survive successful detachment and connection Drop.
Explicit owner-thread close observes them; another close can then finish shutdown.

With JVMTI enabled, the registry also retains exact failed-disposal environments
and errors. Retry takes the owner's queue without holding the registry lock
across JNI/JVMTI, while keeping that owner visible to other shutdown attempts.
Successful disposal clears the pointer before scope cleanup, and retained errors
are reported once. Connection Drop can retry but never consumes unreported errors.
The queue survives connection destruction. An exited owner cannot be repaired
remotely; explicit cleanup must finish before that thread exits.

## Class file hooks

The session can enable `ClassFileLoadHook` after a successful explicit request
for `can_retransform_classes`. JVMTI requires that capability before the
environment first enables the event. `RetransformClasses` uses the existing JNI
scope machinery and borrows class handles for the duration of the call.

The JVM receives a static trampoline. A registry maps environment addresses to
shared registrations and releases its lock before dispatch. The session publishes
the Rust registration before enabling the event and removes and drains it if
activation fails. A per-registration read guard holds the hook and its JVMTI
allocation function through each call,
including transfer of any replacement bytes. Readers may run concurrently.
The trampoline catches unwinding panics and uses thread-local state to suppress
nested dispatch and reject reentrant session operations. It passes only borrowed
class data to Rust and writes output pointers only after a successful JVMTI
allocation and copy. The JVM owns the replacement buffer after handoff.

Disable and close remove the registration from lookup, then take its write
lock to drain readers and remove the hook. A late trampoline either sees no
registration or finds the existing registration empty after draining. The
callback capture is released outside the locks. The session then disables the
JVM event. Failed disable retains the environment and native enablement state
for retry. After successful disable, a failed disposal retries only disposal.
Both stages use the same owner-thread cleanup registry when session Drop fails.

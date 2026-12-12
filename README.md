# jvm-link

A Rust library for borrowing a JVM **already running in the current process**,
on Windows x64. Java 8, 17 and 21 are supported. The host owns the
JVM throughout its lifetime. jvm-link never creates or destroys it.

The library provides an opaque `Connection`, scoped JNI operations, attachment
ownership, exception handling and explicit retryable shutdown. Optional JVMTI
sessions are available through the `jvmti` feature. The crate is published on
crates.io under the [MIT licence](LICENSE).

## Quick start

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
jvm-link = "0.2"
```

Run from native code inside a host process that has already loaded `jvm.dll`
and started Java 8, 17 or 21:

```rust,no_run
use jvm_link::{Connection, Result};

fn run() -> Result<()> {
    // SAFETY: the host keeps the JVM and DLL alive through all cleanup and
    // the release of exported globals, including globals held by errors.
    let connection = unsafe { Connection::connect_existing()? };
    let value = connection.with_env(|env| {
        let local = env.new_string("hello from Rust")?;
        Ok(local.try_to_string(env)?)
    })?;
    assert_eq!(value, "hello from Rust");
    connection.close()
}
```

Existing thread attachments are borrowed. Detached threads are attached as
daemons for the scope and detached afterward. Local environments and references
stay inside their frame; owned Rust values and binding globals may escape.
The binding is available as `jvm_link::jni`.

The example shows the success path. In production, explicitly handle cleanup
errors and retry close on owner threads before they exit. Drop only attempts
cleanup. Constructor failures can also retain a connection requiring close;
exported globals and errors containing globals must be released before host
shutdown. See the [usage guide](docs/usage.md) for these error paths and JVMTI.

## Documentation

- [Documentation index](docs/README.md): usage, architecture and release guides.
- [Rust API documentation](https://docs.rs/jvm-link): signatures, types and examples.
- [Contributor instructions](https://github.com/Sol1de/jvm-link/blob/main/AGENTS.md): implementation and safety rules.

## Checks

Run Cargo from the project root on Windows x64. The
[release guide](docs/release.md#local-validation) lists local checks and the
debug/release, JNI-only/JVMTI validation matrix, including the dedicated Java 8,
17 and 21 hosts with `-Xcheck:jni`. Compile-time checks and real-JVM checks
establish different guarantees and are reported separately.

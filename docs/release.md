# Validation and releases

jvm-link is published under the MIT licence for Windows x64 and Java 8, 17 and 21.
The default build uses JNI only; validate the optional `jvmti` feature alongside
it for every release. The package version lives in `Cargo.toml`.

## Local validation

Run from the project root on Windows x64:

```powershell
cargo check --locked
cargo test --lib --locked
cargo test --doc --locked
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --release --locked
cargo doc --no-deps --locked
cargo package --locked
```

Repeat the Cargo checks with `--features jvmti` (formatting is shared). For the
same debug/release and feature combinations as CI, run
`.github/scripts/validate.ps1 -BuildProfile debug -Features jni`, replacing
`debug` with `release` and `jni` with `jvmti` as needed. Set
`$env:RUSTDOCFLAGS = '-D warnings'` to deny documentation warnings as CI does.
Check the adapter's formatting with
`cargo fmt --check --manifest-path tests/java-host/Cargo.toml` too.

These checks do not start a JVM. Unit tests inject allocation, pointer,
attachment, detachment and JVMTI disposal failures. Doctests compile valid
consumers and reject escaping or transferring local environments/references;
with JVMTI they also reject moving a session to another thread. Compilation
and injected tests do not establish real-JVM cleanup behavior.

### Java 8, 17 and 21 integration hosts

Use an explicit JDK or JRE path rather than the Java version on `PATH` (pass
`-JavacHome` to compile with another JDK's `javac --release` when testing a JRE):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tests/java-host/run.ps1 -JavaHome 'C:\path\to\jdk-8' -ExpectedJava 8
powershell -NoProfile -ExecutionPolicy Bypass -File tests/java-host/run.ps1 -JavaHome 'C:\path\to\jdk-17' -ExpectedJava 17
powershell -NoProfile -ExecutionPolicy Bypass -File tests/java-host/run.ps1 -JavaHome 'C:\path\to\jdk-21' -ExpectedJava 21
```

Run all four combinations: no switches, `-Release`, `-Jvmti`, and both switches.
The script builds a dedicated test DLL and runs Java with `-Xcheck:jni`. Its
execution policy is process-local. Java creates and owns the technical JVM;
the adapter only borrows it. No application client or injector is involved.
Expected Rust panics are caught inside the adapter; their diagnostics are normal.

The host checks:

- Discovery against JNI GetJavaVM, with Java still running after repeated lookup.
- Borrowed Java-thread and native daemon scopes, nested frames, early errors,
  unwinding and preservation of outer locals and host-owned attachments.
- Public constructor admission and rejection, and 32 connect/operate/close
  cycles on each thread type with eight nested operations per cycle.
- Local-reference release and global/throwable survival beyond a frame, followed
  by collection after release.
- Pending host exceptions preserved by identity, operation exceptions even after
  `Ok`, and simultaneous operation errors retained with their throwable.
- Failed NewGlobalRef allocation with and without a pending OutOfMemoryError,
  and failed PushLocalFrame allocation, injected through a test-only JNI table
  override without exhausting the host heap. No callback runs after frame failure;
  the frame error and throwable are retained with no pending exception left behind.
- Shutdown inside an operation, rejection while Closing, active-scope preservation,
  repeated/concurrent close and rejection after close.
- With JVMTI, sessions on borrowed and native threads, capability requests,
  explicit/repeated close and Drop. The host also checks a callback panic,
  retransformation of an already loaded class, and restoration after disable.

Detach, event-disable and disposal failures, callback draining and owner-thread
retries use injected unit tests. Changing the version property inside one host
checks admission policy but does not substitute for separate real-JVM runs on
each supported Java version.

## Continuous integration

[`.github/workflows/ci.yml`](https://github.com/Sol1de/jvm-link/blob/main/.github/workflows/ci.yml) validates pushes, pull
requests and manual dispatches. Four Windows jobs combine debug/release with
JNI-only/JVMTI. They check formatting, Cargo check, Clippy with warnings denied,
unit tests, doctests, documentation with warnings denied, isolated package
verification, adapter linting and the checked Java 8, 17 and 21 hosts.

Cargo checks are delegated to `.github/scripts/validate.ps1`; adapter validation
and host execution use `.github/scripts/java-host.ps1`. Triggers, permissions,
job dependencies, secrets and the publication command remain in the workflow.

The debug/JNI job also runs the release automation regression tests:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .github/tests/release-workflow.ps1
```

They need no token or network. They test the actual publication gate for event,
branch and repository combinations, and call the release scripts with mocked
HTTP and a real archive. Coverage includes existing/missing versions, registry
errors, new-publication commit selection, recovery of a published commit and
retention of an existing tag on a different commit.

## Preparing the next release

1. Update `package.version` in `Cargo.toml` and refresh both the root `Cargo.lock`
   and `tests/java-host/Cargo.lock`. Published versions cannot be overwritten;
   the workflow does not bump versions automatically.
2. Update documentation for changed behavior. Keep safety obligations, error
   handling and examples aligned with the API and tests.
3. Run the full validation matrix on the release commit. Inspect
   `cargo package --locked --list` and the generated API documentation, then run
   `cargo publish --dry-run --locked` with and without `--features jvmti`.
4. Confirm that the publishing token and repository tag permissions are ready,
   then merge/push to `main`. That push can publish automatically after validation.

`Cargo.toml` explicitly includes source, embedded `config.toml`, Cargo metadata,
README, licence and `docs/`. Technical host fixtures, build outputs and local
tool settings are excluded. For an uncommitted local archive,
`cargo package --locked --offline --allow-dirty` permits validation before commit;
CI uses a clean checkout. Packaging checks the archive build, not registry
permissions or successful publication.

### Automatic publication and tags

The publish job runs only for pushes to `main` in `Sol1de/jvm-link`, after all
four Windows validation jobs pass. It checks crates.io: an existing version,
including a yanked one, skips upload; a missing version is published. Registry
or network errors fail the job. Pull requests, other branches and manual
dispatches only validate.

Publication jobs share a queue with `queue: max` and
`cancel-in-progress: false`. One runs at a time; up to 100 can wait without
replacing earlier pending jobs. Additional arrivals are cancelled when full.
Admission occurs after validation, so queue order is not necessarily commit order.

After publication, the job creates a lightweight `v<package.version>` tag on
the published commit. If the version already exists but its tag is missing,
the job recovers the commit from the published archive's `.cargo_vcs_info.json`.
This prevents tagging a later commit that kept the same version. Missing or
dirty VCS metadata and GitHub errors fail instead of guessing. Existing tags
are left unchanged, even when pointing elsewhere; tags are never forced.

Only the publish job has `contents: write`; validation jobs have
`contents: read`. Tag creation uses the built-in `GITHUB_TOKEN`. Repository tag
rules must permit GitHub Actions to create the tags. Version lookup and tag
creation use `check-published-version.ps1` and `create-release-tag.ps1` in
`.github/scripts/`.

To retry publication or tagging, rerun the failed jobs on the original push run.
An already-uploaded version is skipped and a missing tag is recovered. A failed
publication creates no tag. Protect `main` with required reviews and checks to
control release access.

### Publishing credentials

The workflow uses a crates.io API token stored in GitHub Actions as
`CARGO_REGISTRY_TOKEN`, exposed only to the publish step. Maintain ownership of
the crate, restrict the token to `jvm-link` with update-publishing permission,
and replace it before expiration. The crate is already published, so routine
releases do not need crate-creation permission. Never commit or log the token.
Trusted Publishing is not configured by this workflow.

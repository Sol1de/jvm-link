# Documentation

jvm-link borrows an existing in-process JVM (Java 8, 17, or 21) on Windows x64. The host
owns the JVM; the library manages scoped access and cleanup of its own resources.

| You want to… | Read |
| --- | --- |
| Install the crate and run a first operation | [Project README](../README.md) |
| Use connections, references, errors and optional JVMTI sessions | [Usage](usage.md) |
| Understand discovery, compatibility, thread ownership and cleanup internals | [Architecture](architecture.md) |
| Run validation or publish a new version | [Release guide](release.md) |

Generate the API documentation with
`cargo doc --no-deps --locked --features jvmti --open`. It contains exact
signatures, error types, safety requirements and compile-checked examples.
These guides explain how the pieces work together. Update both when behavior
changes.

Java 8, 17 and 21 are supported. Supporting another runtime requires a
compatibility review and dedicated real-JVM tests. Application clients,
injectors, mappings and overlays are outside this library.

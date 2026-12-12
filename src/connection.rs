//! Borrowed host connection, compatibility admission and retryable shutdown.
use crate::{Error, Result, scope, vm_lookup};
use jni::{Env, sys};
use std::{
    ptr::NonNull,
    sync::{Mutex, MutexGuard},
};

#[derive(Debug, Default)]
enum Phase {
    #[default]
    Open,
    Closing,
    Closed,
}

#[derive(Debug, Default)]
struct State {
    phase: Phase,
    active: usize,
}

/// Supported Java runtime feature releases admitted by this crate.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum JavaRuntime {
    Java8,
    Java17,
    Java21,
}

impl JavaRuntime {
    fn admit(version: u16) -> Result<Self> {
        match version {
            8 => Ok(Self::Java8),
            17 => Ok(Self::Java17),
            21 => Ok(Self::Java21),
            detected => Err(Error::UnsupportedJavaVersion { detected }),
        }
    }

    #[cfg(feature = "jvmti")]
    pub(crate) const fn jvmti_version(self) -> sys::jint {
        use jvmti_bindings::sys::jvmti as raw;
        match self {
            Self::Java8 => raw::JVMTI_VERSION_1_2,
            Self::Java17 => raw::version_for_feature(17),
            Self::Java21 => raw::JVMTI_VERSION_21,
        }
    }

    #[cfg(feature = "jvmti")]
    pub(crate) const fn jvmti_event_callbacks_size(self) -> sys::jint {
        let feature = match self {
            Self::Java8 => 8,
            Self::Java17 => 17,
            Self::Java21 => 21,
        };
        jvmti_bindings::sys::jvmti::event_callbacks_size_for_feature(feature)
    }
}

/// A borrowed JVM (Java 8, 17, or 21). Call `close` explicitly before owner threads exit.
#[derive(Debug)]
pub struct Connection {
    vm: NonNull<sys::JavaVM>,
    state: Mutex<State>,
    #[cfg_attr(not(feature = "jvmti"), allow(dead_code))]
    compatibility: Option<(JavaRuntime, jni::JNIVersion)>,
}

// The host VM is shared; thread-local environments never enter this object.
unsafe impl Send for Connection {}
unsafe impl Sync for Connection {}

impl Connection {
    /// Discovers the existing host VM and admits Java 8, 17, or 21 with JNI 1.8 or newer.
    /// No JVM is created or destroyed, and no permanent attachment is retained.
    ///
    /// # Safety
    /// The host must keep its JVM and jvm.dll alive until all scopes, attachments
    /// and exported globals, including those held by errors, are released.
    /// With JVMTI enabled this includes sessions and retained JVMTI cleanup.
    /// This also applies after failure, including a `ConnectionFailed` error.
    pub unsafe fn connect_existing() -> Result<Self> {
        let vm = unsafe { vm_lookup::discover() }.map_err(Error::Discovery)?;
        unsafe { Self::connect_vm(vm) }
    }

    unsafe fn connect_vm(vm: NonNull<sys::JavaVM>) -> Result<Self> {
        Self::new(vm).complete_validation(unsafe { scope::with_env(vm, validate_java) })
    }

    pub(crate) fn complete_validation(
        mut self,
        validation: Result<(JavaRuntime, jni::JNIVersion)>,
    ) -> Result<Self> {
        match validation {
            Ok(compatibility) => {
                self.compatibility = Some(compatibility);
                Ok(self)
            }
            Err(source) => {
                self.state().phase = Phase::Closing;
                if scope::cleanup_owners(self.vm).is_empty() {
                    Err(source)
                } else {
                    Err(Error::ConnectionFailed {
                        source: Box::new(source),
                        connection: Box::new(self),
                    })
                }
            }
        }
    }

    pub(crate) fn new(vm: NonNull<sys::JavaVM>) -> Self {
        Self {
            vm,
            state: Mutex::default(),
            compatibility: None,
        }
    }

    /// # Safety
    /// The VM must be genuine and compatible. The host must keep it and its DLL
    /// alive through all scopes, pending cleanup and exported globals/errors.
    #[cfg(test)]
    pub(crate) unsafe fn from_vm(vm: NonNull<sys::JavaVM>) -> Self {
        unsafe { Self::from_vm_with_runtime(vm, JavaRuntime::Java21) }
    }

    /// # Safety
    /// Same requirements as `from_vm`, with an explicit Java runtime selection.
    #[cfg(test)]
    pub(crate) unsafe fn from_vm_with_runtime(
        vm: NonNull<sys::JavaVM>,
        runtime: JavaRuntime,
    ) -> Self {
        Self {
            vm,
            state: Mutex::default(),
            compatibility: Some((runtime, jni::JNIVersion::V1_8)),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn admit(&self) -> Result<Admission<'_>> {
        let mut state = self.state();
        match state.phase {
            Phase::Open => state.active += 1,
            Phase::Closing => return Err(Error::Closing),
            Phase::Closed => return Err(Error::Closed),
        }
        Ok(Admission(self))
    }

    /// Runs a synchronous callback in a fresh local frame on the current thread.
    /// Only owned Rust values and binding globals may escape the frame.
    pub fn with_env<T>(
        &self,
        operation: impl for<'local> FnOnce(&mut Env<'local>) -> Result<T>,
    ) -> Result<T> {
        let _admission = self.admit()?;
        unsafe { scope::with_env(self.vm, operation) }
    }

    /// Reserves an optional session; call its `open` with explicit capabilities.
    /// The reservation keeps `close` busy until the session closes or is dropped.
    #[cfg(feature = "jvmti")]
    pub fn jvmti_session(&self) -> Result<crate::JvmtiSession<'_>> {
        let admission = self.admit()?;
        let runtime = self
            .compatibility
            .expect("open connection must hold validated compatibility")
            .0;
        Ok(crate::JvmtiSession::new(self.vm, runtime, admission))
    }

    /// Closes without waiting for active scopes. Retry on `Busy` or cleanup errors.
    /// Only the owning thread can retry a failed detach. Repeated success is a no-op.
    /// A retained unwind/Drop failure is reported even if this retry succeeds;
    /// call again to finish closing after observing that error.
    pub fn close(&self) -> Result<()> {
        {
            let mut state = self.state();
            if matches!(state.phase, Phase::Closed) {
                return Ok(());
            }
            state.phase = Phase::Closing;
            if state.active != 0 {
                return Err(Error::Busy {
                    active_scopes: state.active,
                });
            }
        }
        // No connection lock spans JNI, even when close is reentered.
        #[cfg(feature = "jvmti")]
        unsafe { crate::jvmti::retry_pending(self.vm, true) }?;
        let retained = scope::take_cleanup_error(self.vm);
        let cleanup = unsafe { scope::retry_cleanup(self.vm) };
        match (cleanup, retained) {
            (Err(Error::Cleanup { owner, source, .. }), operation) => {
                return Err(Error::Cleanup {
                    owner,
                    source,
                    operation: operation.map(Box::new),
                });
            }
            (Err(error), _) | (Ok(()), Some(error)) => return Err(error),
            (Ok(()), None) => {}
        }
        let owners = scope::cleanup_owners(self.vm);
        if !owners.is_empty() {
            return Err(Error::CleanupPending { owners });
        }
        self.state().phase = Phase::Closed;
        Ok(())
    }
}

pub(crate) struct Admission<'a>(&'a Connection);

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        self.0.state().active -= 1;
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        #[cfg(feature = "jvmti")]
        let _ = unsafe { crate::jvmti::retry_pending(self.vm, false) };
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        if !matches!(state.phase, Phase::Closed)
            && let Err(error) = unsafe { scope::retry_cleanup(self.vm) }
        {
            scope::retain_cleanup_error(self.vm, error);
        }
    }
}

fn validate_java(env: &mut Env<'_>) -> Result<(JavaRuntime, jni::JNIVersion)> {
    let interface = env.version().map_err(Error::Operation)?;
    if interface < jni::JNIVersion::V1_8 {
        return Err(Error::Operation(jni::errors::Error::JniCall(
            jni::errors::JniError::WrongVersion,
        )));
    }
    let key = env.new_string("java.specification.version")?;
    let value = env
        .call_static_method(
            jni::jni_str!("java/lang/System"),
            jni::jni_str!("getProperty"),
            jni::jni_sig!("(Ljava/lang/String;)Ljava/lang/String;"),
            &[(&key).into()],
        )?
        .l()?;
    if value.is_null() {
        return Err(Error::JavaVersionUndetermined);
    }
    let value = env
        .cast_local::<jni::objects::JString>(value)?
        .try_to_string(env)?;
    let version = admit_version(&value)?;
    Ok((version, interface))
}

fn admit_version(value: &str) -> Result<JavaRuntime> {
    let value = if value == "1.8" { "8" } else { value };
    let version = if !value.starts_with('0')
        && !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_digit())
    {
        value.parse::<u16>().ok().filter(|v| *v != 0)
    } else {
        None
    }
    .ok_or(Error::JavaVersionUndetermined)?;
    JavaRuntime::admit(version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn admits_supported_java_versions_and_distinguishes_unknown_values() {
        assert_eq!(admit_version("1.8").unwrap(), JavaRuntime::Java8);
        assert_eq!(admit_version("8").unwrap(), JavaRuntime::Java8);
        assert_eq!(admit_version("17").unwrap(), JavaRuntime::Java17);
        assert_eq!(admit_version("21").unwrap(), JavaRuntime::Java21);
        for (value, detected) in [("7", 7), ("11", 11), ("22", 22)] {
            assert!(
                matches!(admit_version(value), Err(Error::UnsupportedJavaVersion { detected: actual }) if actual == detected)
            );
        }
        for value in [
            "", "unknown", "21.0.1", "1.8.0", "1.7", "+21", "0", "65536", "1.21", "021",
        ] {
            assert!(matches!(
                admit_version(value),
                Err(Error::JavaVersionUndetermined)
            ));
        }
    }

    #[test]
    fn connection_is_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<Connection>();
    }

    #[test]
    fn public_constructor_reports_absent_host_without_creating_a_vm() {
        assert!(matches!(
            unsafe { Connection::connect_existing() },
            Err(Error::Discovery(crate::DiscoveryError::ModuleAbsent))
        ));
    }

    #[test]
    fn failed_validation_without_cleanup_returns_original_error() {
        let connection = Connection::new(NonNull::dangling());
        assert!(matches!(
            connection.complete_validation(Err(Error::JavaVersionUndetermined)),
            Err(Error::JavaVersionUndetermined)
        ));
    }

    #[test]
    fn close_inside_admitted_operation_is_busy_and_rejects_nested_work() {
        let connection = unsafe { Connection::from_vm(NonNull::dangling()) };
        let admission = connection.admit().unwrap();
        assert!(matches!(
            connection.close(),
            Err(Error::Busy { active_scopes: 1 })
        ));
        assert!(matches!(
            connection.with_env(|_| Ok(())),
            Err(Error::Closing)
        ));
        drop(admission);
        connection.close().unwrap();
        connection.close().unwrap();
        assert!(matches!(
            connection.with_env(|_| Ok(())),
            Err(Error::Closed)
        ));
    }

    #[test]
    fn concurrent_close_preserves_admitted_scopes_and_is_idempotent() {
        let connection = unsafe { Connection::from_vm(NonNull::dangling()) };
        let barrier = Barrier::new(2);
        std::thread::scope(|threads| {
            let barrier = &barrier;
            let connection = &connection;
            threads.spawn(move || {
                let _scope = connection.admit().unwrap();
                barrier.wait();
                barrier.wait();
                assert!(matches!(connection.admit(), Err(Error::Closing)));
            });
            barrier.wait();
            assert!(matches!(
                connection.close(),
                Err(Error::Busy { active_scopes: 1 })
            ));
            barrier.wait();
        });
        std::thread::scope(|threads| {
            for _ in 0..8 {
                threads.spawn(|| connection.close().unwrap());
            }
        });
    }

    #[test]
    fn admission_is_released_on_unwind() {
        let connection = unsafe { Connection::from_vm(NonNull::dangling()) };
        assert!(
            std::panic::catch_unwind(|| {
                let _scope = connection.admit().unwrap();
                panic!("operation");
            })
            .is_err()
        );
        connection.close().unwrap();
    }
}

//! JVMTI ownership, independent of JNI reference management.
use crate::{
    Error, Result,
    connection::{Admission, JavaRuntime},
    scope,
};
use jni::{objects::JClass, sys};
use jvmti_bindings::sys::jvmti as raw;
use std::ptr::NonNull;

mod class_file_load;
pub use class_file_load::ClassFileLoad;

/// Explicit capability bits. Availability is determined by the host JVM.
pub use raw::jvmtiCapabilities as JvmtiCapabilities;

/// An optional, current-thread session borrowing a connection.
///
/// Create with `Connection::jvmti_session`, then call `open`. Opening is separate
/// so even failed initialization leaves an owner available for cleanup retries.
/// No events are enabled by default. The session exposes no raw handle.
/// Explicitly retry `close` before dropping a session. If Drop cleanup fails,
/// its environment and error remain owned by the VM cleanup registry. Retry
/// `Connection::close` on this thread, even through a later connection to that VM.
/// The unsafe connection's host-liveness obligation includes pending environments.
///
/// ```
/// # use jvm_link::{Connection, JvmtiCapabilities, Result};
/// fn inspect(connection: &Connection) -> Result<()> {
///     let mut session = connection.jvmti_session()?;
///     // Keep `session` and close it explicitly even if open returns an error.
///     let opened = session.open(&JvmtiCapabilities::default());
///     session.close()?;
///     opened
/// }
/// ```
///
/// A session cannot be moved to another thread.
///
/// ```compile_fail
/// # use jvm_link::Connection;
/// fn transfer(connection: &Connection) {
///     let session = connection.jvmti_session().unwrap();
///     std::thread::scope(|threads| { threads.spawn(move || drop(session)); });
/// }
/// ```
pub struct JvmtiSession<'connection> {
    vm: NonNull<sys::JavaVM>,
    runtime: JavaRuntime,
    admission: Option<Admission<'connection>>,
    environment: Option<Environment>,
    closing: bool,
}

struct Environment {
    pointer: NonNull<raw::jvmtiEnv>,
    can_retransform: bool,
    hook_enabled: bool,
}

impl<'connection> JvmtiSession<'connection> {
    pub(crate) fn new(
        vm: NonNull<sys::JavaVM>,
        runtime: JavaRuntime,
        admission: Admission<'connection>,
    ) -> Self {
        Self {
            vm,
            runtime,
            admission: Some(admission),
            environment: None,
            closing: false,
        }
    }

    /// Opens a JVMTI environment matching the admitted Java runtime (JVMTI 1.2 on
    /// Java 8, JVMTI 17 on Java 17, JVMTI 21 on Java 21) and requests exactly
    /// these capabilities. Use `Default` for none. Further calls add capabilities
    /// to the same environment, never replace it. On any error, ownership remains
    /// here; retry or explicitly close.
    pub fn open(&mut self, capabilities: &JvmtiCapabilities) -> Result<()> {
        class_file_load::reject_reentrant_call()?;
        if self.admission.is_none() {
            return Err(Error::Closed);
        }
        if self.closing {
            return Err(Error::Closing);
        }
        let vm = self.vm;
        let runtime = self.runtime;
        unsafe {
            scope::with_env(vm, |_| {
                if self.environment.is_none() {
                    self.environment = Some(Environment::open(vm, runtime)?);
                }
                let environment = self.environment.as_mut().unwrap();
                environment.add_capabilities(capabilities)?;
                environment.can_retransform |= capabilities.can_retransform_classes();
                Ok(())
            })
        }
    }

    /// Enables the global `ClassFileLoadHook` for this environment. First request
    /// `can_retransform_classes` explicitly via [Self::open].
    ///
    /// The callback may run concurrently on JVM threads. Return `None` to pass
    /// the bytes through or `Some(bytes)` to give JVMTI a replacement. An unwinding
    /// panic, unusable output length or failed allocation passes the input through.
    /// Nested hooks on the same thread are skipped. Keep the callback independent
    /// of Java calls and work that waits for the session owner or JVM progress.
    /// Session operations from inside the hook return
    /// [Error::JvmtiCallFromClassFileLoadHook].
    ///
    /// Disable the old hook before installing another. If this returns a JNI cleanup
    /// error after successful enablement, the hook is active and must be disabled
    /// or closed explicitly.
    ///
    /// ```
    /// # use jvm_link::{JvmtiCapabilities, JvmtiSession, Result};
    /// fn observe(session: &mut JvmtiSession<'_>) -> Result<()> {
    ///     let mut caps = JvmtiCapabilities::default();
    ///     caps.set_can_retransform_classes(true);
    ///     session.open(&caps)?;
    ///     session.enable_class_file_load_hook(|_| None)?;
    ///     session.disable_class_file_load_hook()
    /// }
    /// ```
    pub fn enable_class_file_load_hook(
        &mut self,
        callback: impl for<'a> Fn(ClassFileLoad<'a>) -> Option<Vec<u8>> + Send + Sync + 'static,
    ) -> Result<()> {
        let environment = self.open_environment()?;
        if environment.hook_enabled {
            return Err(Error::ClassFileLoadHookAlreadyEnabled);
        }
        if !environment.can_retransform {
            return Err(Error::JvmtiRetransformCapabilityRequired);
        }
        let vm = self.vm;
        let runtime = self.runtime;
        let environment = self.environment.as_mut().unwrap();
        unsafe {
            scope::with_env(vm, |_| {
                let allocate = class_file_load::install(environment, runtime)?;
                class_file_load::start(environment.pointer, allocate, callback);
                if let Err(error) = environment.set_hook_mode(raw::JVMTI_ENABLE) {
                    class_file_load::stop(environment.pointer);
                    return Err(error);
                }
                environment.hook_enabled = true;
                Ok(())
            })
        }
    }

    /// Stops admitting calls to the hook and waits for active calls to finish,
    /// then disables the JVM event. If JNI or JVMTI fails, retry this method or
    /// close the session. The Rust hook stays inactive. If only detachment failed,
    /// the retry finishes attachment cleanup without disabling the event again.
    pub fn disable_class_file_load_hook(&mut self) -> Result<()> {
        if !self.open_environment()?.hook_enabled {
            return unsafe { scope::retry_cleanup(self.vm) };
        }
        let vm = self.vm;
        let environment = self.environment.as_mut().unwrap();
        class_file_load::stop(environment.pointer);
        unsafe { scope::with_env(vm, |_| environment.disable_hook()) }
    }

    /// Retransforms the supplied local classes or dereferenced class globals
    /// synchronously. The JVM requires `can_retransform_classes` and reports
    /// unsupported classes or transformations as [Error::Jvmti]. A hook is
    /// optional. Disable it and retransform again to remove its changes, subject
    /// to transformations installed by other JVMTI environments.
    pub fn retransform_classes(&self, classes: &[&JClass<'_>]) -> Result<()> {
        let environment = self.open_environment()?;
        let count = class_count(classes.len())?;
        let function =
            unsafe { std::ptr::addr_of!((*environment.table()).RetransformClasses).read() }
                .ok_or(Error::InvalidJvmtiEnvironment)?;
        let classes: Vec<_> = classes.iter().map(|class| class.as_raw().cast()).collect();
        unsafe {
            scope::with_env(self.vm, |_| {
                check(
                    "RetransformClasses",
                    function(environment.pointer.as_ptr(), count, classes.as_ptr()),
                )
            })
        }
    }

    fn open_environment(&self) -> Result<&Environment> {
        class_file_load::reject_reentrant_call()?;
        if self.admission.is_none() {
            return Err(Error::Closed);
        }
        if self.closing {
            return Err(Error::Closing);
        }
        self.environment.as_ref().ok_or(Error::JvmtiSessionNotOpen)
    }

    /// Disposes without consuming the session. Failed disposal retains exactly
    /// the same environment; retries also work while the connection is closing.
    pub fn close(&mut self) -> Result<()> {
        if self.admission.is_none() {
            return Ok(());
        }
        if let Some(environment) = &self.environment {
            environment.stop_callbacks()?;
        }
        self.closing = true;
        if self.environment.is_some() {
            unsafe { scope::with_env(self.vm, |_| dispose(&mut self.environment)) }?;
        }
        // A successful disposal can still have left a failed thread detach.
        unsafe { scope::retry_cleanup(self.vm) }?;
        self.admission = None;
        Ok(())
    }
}

impl Drop for JvmtiSession<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            scope::retain_jvmti(
                self.vm,
                Pending {
                    environment: self.environment.take(),
                    error: Some(error),
                },
            );
        }
    }
}

pub(crate) struct Pending {
    environment: Option<Environment>,
    error: Option<Error>,
}

unsafe impl Send for Pending {}

pub(crate) unsafe fn retry_pending(vm: NonNull<sys::JavaVM>, report: bool) -> Result<()> {
    let Some(mut cleanup) = scope::take_jvmti(vm)? else {
        return Ok(());
    };
    for pending in &mut cleanup.pending {
        if let Some(environment) = &pending.environment {
            environment.stop_callbacks()?;
            let result = unsafe { scope::with_env(vm, |_| dispose(&mut pending.environment)) };
            if let Err(error) = result {
                if report {
                    return Err(error);
                }
                cleanup.pending.push(Pending {
                    environment: None,
                    error: Some(error),
                });
                return Ok(());
            }
        }
        if report && let Some(error) = pending.error.take() {
            return Err(error);
        }
    }
    cleanup
        .pending
        .retain(|p| p.environment.is_some() || p.error.is_some());
    Ok(())
}

impl Environment {
    fn new(pointer: NonNull<raw::jvmtiEnv>) -> Self {
        Self {
            pointer,
            can_retransform: false,
            hook_enabled: false,
        }
    }

    unsafe fn open(vm: NonNull<sys::JavaVM>, runtime: JavaRuntime) -> Result<Self> {
        let mut pointer = std::ptr::null_mut();
        let code = unsafe {
            ((**vm.as_ptr()).v1_2.GetEnv)(vm.as_ptr(), &mut pointer, runtime.jvmti_version())
        };
        jni::errors::jni_error_code_to_result(code).map_err(Error::Operation)?;
        let pointer = pointer.cast::<raw::jvmtiEnv>();
        if pointer.is_null() || !pointer.is_aligned() {
            return Err(Error::InvalidJvmtiEnvironment);
        }
        let table = unsafe { (*pointer).functions };
        if table.is_null() || !table.is_aligned() {
            return Err(Error::InvalidJvmtiEnvironment);
        }
        Ok(Self::new(NonNull::new(pointer).unwrap()))
    }

    // Java 8's JVMTI 1.2 table stops at slot 155, before JDK 11's tail slot 156;
    // return a raw pointer so callers read only Java 8+ slots without forming
    // a reference over the larger 156-slot binding struct.
    fn table(&self) -> *const raw::jvmtiInterface_1_ {
        unsafe { (*self.pointer.as_ptr()).functions }
    }

    fn add_capabilities(&self, capabilities: &JvmtiCapabilities) -> Result<()> {
        let function = unsafe { std::ptr::addr_of!((*self.table()).AddCapabilities).read() }
            .ok_or(Error::InvalidJvmtiEnvironment)?;
        check("AddCapabilities", unsafe {
            function(self.pointer.as_ptr(), capabilities)
        })
    }

    fn set_hook_mode(&self, mode: raw::jvmtiEventMode) -> Result<()> {
        let function =
            unsafe { std::ptr::addr_of!((*self.table()).SetEventNotificationMode).read() }
                .ok_or(Error::InvalidJvmtiEnvironment)?;
        check("SetEventNotificationMode", unsafe {
            function(
                self.pointer.as_ptr(),
                mode,
                raw::JVMTI_EVENT_CLASS_FILE_LOAD_HOOK,
                std::ptr::null_mut(),
            )
        })
    }

    fn stop_callbacks(&self) -> Result<()> {
        class_file_load::reject_reentrant_call()?;
        if self.hook_enabled {
            class_file_load::stop(self.pointer);
        }
        Ok(())
    }

    fn disable_hook(&mut self) -> Result<()> {
        if self.hook_enabled {
            self.set_hook_mode(raw::JVMTI_DISABLE)?;
            self.hook_enabled = false;
        }
        Ok(())
    }
}

fn dispose(environment: &mut Option<Environment>) -> Result<()> {
    if let Some(owned) = environment {
        owned.disable_hook()?;
        let function = unsafe { std::ptr::addr_of!((*owned.table()).DisposeEnvironment).read() }
            .ok_or(Error::InvalidJvmtiEnvironment)?;
        check("DisposeEnvironment", unsafe {
            function(owned.pointer.as_ptr())
        })?;
        *environment = None;
    }
    Ok(())
}

fn check(operation: &'static str, code: raw::jvmtiError) -> Result<()> {
    if code == raw::JVMTI_ERROR_NONE {
        Ok(())
    } else {
        Err(Error::Jvmti {
            operation,
            code: code.raw(),
        })
    }
}

fn class_count(len: usize) -> Result<i32> {
    i32::try_from(len).map_err(|_| Error::TooManyClasses)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jvmti_bindings::jni as jvmti_jni;
    use std::cell::Cell;

    thread_local! {
        static GET_RESULT: Cell<(i32, *mut std::ffi::c_void)> = const { Cell::new((0, std::ptr::null_mut())) };
        static DISPOSE_CALLS: Cell<usize> = const { Cell::new(0) };
        static LAST_ENV: Cell<usize> = const { Cell::new(0) };
        static JNI_ENV: Cell<*mut std::ffi::c_void> = const { Cell::new(std::ptr::null_mut()) };
        static ATTACHED: Cell<bool> = const { Cell::new(false) };
        static DETACH_FAIL: Cell<bool> = const { Cell::new(false) };
        static PENDING_EXCEPTION: Cell<bool> = const { Cell::new(false) };
        pub(super) static INSTALLED_HOOK: Cell<raw::jvmtiEventClassFileLoadHook> = const { Cell::new(None) };
        static ENABLE_RESULT: Cell<raw::jvmtiError> = const { Cell::new(raw::JVMTI_ERROR_NONE) };
        static DISPATCH_ON_ENABLE: Cell<bool> = const { Cell::new(false) };
        pub(super) static DISABLE_RESULT: Cell<raw::jvmtiError> = const { Cell::new(raw::JVMTI_ERROR_NONE) };
        pub(super) static DISABLE_CALLS: Cell<usize> = const { Cell::new(0) };
        pub(super) static ALLOCATE_CALLS: Cell<usize> = const { Cell::new(0) };
        static RETRANSFORM_COUNT: Cell<i32> = const { Cell::new(-1) };
        static EXPECTED_JVMTI_VERSION: Cell<i32> = const { Cell::new(raw::JVMTI_VERSION_21) };
        static EXPECTED_CALLBACKS_SIZE: Cell<i32> = const { Cell::new(size_of::<raw::jvmtiEventCallbacks>() as i32) };
        static LAST_CALLBACKS_SIZE: Cell<i32> = const { Cell::new(0) };
    }

    unsafe extern "system" fn scope_get(
        vm: *mut sys::JavaVM,
        out: *mut *mut std::ffi::c_void,
        version: i32,
    ) -> i32 {
        if (version & raw::JVMTI_VERSION_MASK_INTERFACE_TYPE) == raw::JVMTI_VERSION_INTERFACE_JVMTI
        {
            return unsafe { get(vm, out, version) };
        }
        if !ATTACHED.get() {
            return sys::JNI_EDETACHED;
        }
        unsafe {
            *out = JNI_ENV.get();
        }
        sys::JNI_OK
    }

    unsafe extern "system" fn attach(
        _: *mut sys::JavaVM,
        out: *mut *mut std::ffi::c_void,
        _: *mut std::ffi::c_void,
    ) -> i32 {
        ATTACHED.set(true);
        unsafe {
            *out = JNI_ENV.get();
        }
        sys::JNI_OK
    }

    unsafe extern "system" fn detach(_: *mut sys::JavaVM) -> i32 {
        if DETACH_FAIL.get() {
            return sys::JNI_ERR;
        }
        ATTACHED.set(false);
        sys::JNI_OK
    }

    unsafe extern "system" fn get_java_vm(_: *mut sys::JNIEnv, _: *mut *mut sys::JavaVM) -> i32 {
        // Do not register a stack-allocated mock VM in the binding's global singleton.
        sys::JNI_ERR
    }
    unsafe extern "system" fn exception_check(_: *mut sys::JNIEnv) -> sys::jboolean {
        PENDING_EXCEPTION.get()
    }
    unsafe extern "system" fn exception_occurred(_: *mut sys::JNIEnv) -> sys::jthrowable {
        std::ptr::null_mut()
    }
    unsafe extern "system" fn push_frame(_: *mut sys::JNIEnv, _: i32) -> i32 {
        sys::JNI_OK
    }
    unsafe extern "system" fn pop_frame(_: *mut sys::JNIEnv, value: sys::jobject) -> sys::jobject {
        value
    }
    unsafe extern "system" fn add(
        _: *mut raw::jvmtiEnv,
        _: *const JvmtiCapabilities,
    ) -> raw::jvmtiError {
        raw::JVMTI_ERROR_NONE
    }

    unsafe extern "system" fn set_callbacks(
        _: *mut raw::jvmtiEnv,
        callbacks: *const raw::jvmtiEventCallbacks,
        size: i32,
    ) -> raw::jvmtiError {
        LAST_CALLBACKS_SIZE.set(size);
        if size != EXPECTED_CALLBACKS_SIZE.get() || callbacks.is_null() {
            return raw::jvmtiError::ILLEGAL_ARGUMENT;
        }
        INSTALLED_HOOK.set(unsafe { (*callbacks).ClassFileLoadHook });
        raw::JVMTI_ERROR_NONE
    }

    // Stable Rust can declare C variadics but cannot define them. Windows x64
    // passes these four pointer/integer arguments identically for both signatures.
    std::arch::global_asm!(
        ".text",
        ".globl jvm_link_test_set_event_mode",
        "jvm_link_test_set_event_mode:",
        "jmp {handler}",
        handler = sym set_event_mode,
    );

    unsafe extern "C" {
        #[allow(
            improper_ctypes,
            reason = "The JVMTI environment is an opaque pointer at this boundary."
        )]
        fn jvm_link_test_set_event_mode(
            env: *mut raw::jvmtiEnv,
            mode: raw::jvmtiEventMode,
            event: raw::jvmtiEvent,
            thread: jvmti_jni::jthread,
            ...
        ) -> raw::jvmtiError;
    }

    extern "C" fn set_event_mode(
        env: *mut raw::jvmtiEnv,
        mode: raw::jvmtiEventMode,
        event: raw::jvmtiEvent,
        thread: jvmti_jni::jthread,
    ) -> raw::jvmtiError {
        if event != raw::JVMTI_EVENT_CLASS_FILE_LOAD_HOOK || !thread.is_null() {
            return raw::jvmtiError::ILLEGAL_ARGUMENT;
        }
        if mode == raw::JVMTI_DISABLE {
            DISABLE_CALLS.set(DISABLE_CALLS.get() + 1);
            return DISABLE_RESULT.replace(raw::JVMTI_ERROR_NONE);
        }
        if mode != raw::JVMTI_ENABLE {
            return raw::jvmtiError::ILLEGAL_ARGUMENT;
        }
        let Some(hook) = INSTALLED_HOOK.get() else {
            return raw::jvmtiError::INTERNAL;
        };
        if DISPATCH_ON_ENABLE.get() && !dispatch(hook, env as usize) {
            return raw::jvmtiError::ILLEGAL_ARGUMENT;
        }
        ENABLE_RESULT.replace(raw::JVMTI_ERROR_NONE)
    }

    pub(super) fn dispatch(hook: raw::JvmtiClassFileLoadHookFn, key: usize) -> bool {
        use std::ptr::null_mut;
        let mut length = 0;
        let mut replacement = null_mut();
        unsafe {
            hook(
                key as *mut _,
                null_mut(),
                null_mut(),
                null_mut(),
                c"Target".as_ptr(),
                null_mut(),
                1,
                [42].as_ptr(),
                &mut length,
                &mut replacement,
            );
        }
        length == 0 && replacement.is_null()
    }

    unsafe extern "system" fn allocate(
        _: *mut raw::jvmtiEnv,
        _: i64,
        _: *mut *mut u8,
    ) -> raw::jvmtiError {
        ALLOCATE_CALLS.set(ALLOCATE_CALLS.get() + 1);
        raw::jvmtiError::OUT_OF_MEMORY
    }

    unsafe extern "system" fn retransform(
        _: *mut raw::jvmtiEnv,
        count: i32,
        classes: *const jvmti_jni::jclass,
    ) -> raw::jvmtiError {
        RETRANSFORM_COUNT.set(count);
        if count == 0 {
            raw::JVMTI_ERROR_NONE
        } else if count == 1 && !classes.is_null() && unsafe { (*classes).is_null() } {
            raw::jvmtiError::INVALID_CLASS
        } else {
            raw::jvmtiError::ILLEGAL_ARGUMENT
        }
    }

    pub(super) fn session_fixture(test: impl FnOnce(&crate::Connection, NonNull<raw::jvmtiEnv>)) {
        session_fixture_for(JavaRuntime::Java21, test);
    }

    fn session_fixture_for(
        runtime: JavaRuntime,
        test: impl FnOnce(&crate::Connection, NonNull<raw::jvmtiEnv>),
    ) {
        use std::ffi::c_void;
        let mut jni_table = [std::ptr::null::<c_void>(); 234];
        jni_table[15] = exception_occurred as *const c_void;
        jni_table[19] = push_frame as *const c_void;
        jni_table[20] = pop_frame as *const c_void;
        jni_table[219] = get_java_vm as *const c_void;
        jni_table[228] = exception_check as *const c_void;
        let mut jni_env = jni_table.as_ptr().cast::<sys::JNINativeInterface_>();
        let mut functions: raw::jvmtiInterface_1_ = unsafe { std::mem::zeroed() };
        functions.DisposeEnvironment = Some(failing_dispose);
        functions.AddCapabilities = Some(add);
        functions.SetEventCallbacks = Some(set_callbacks);
        functions.SetEventNotificationMode = Some(jvm_link_test_set_event_mode);
        functions.Allocate = Some(allocate);
        functions.RetransformClasses = Some(retransform);
        // Java 8's JVMTI 1.2 table stops at slot 155 (one slot shorter than jvmtiInterface_1_).
        let mut java8_functions = [std::ptr::null::<c_void>(); 155];
        assert_eq!(
            size_of::<raw::jvmtiInterface_1_>(),
            156 * size_of::<*const c_void>()
        );
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&functions as *const raw::jvmtiInterface_1_).cast::<*const c_void>(),
                java8_functions.as_mut_ptr(),
                java8_functions.len(),
            );
        }
        let mut env = raw::jvmtiEnv {
            functions: if runtime == JavaRuntime::Java8 {
                java8_functions.as_ptr().cast()
            } else {
                &functions
            },
        };
        GET_RESULT.set((0, (&mut env as *mut raw::jvmtiEnv).cast()));
        JNI_ENV.set((&mut jni_env as *mut sys::JNIEnv).cast());
        ATTACHED.set(false);
        DETACH_FAIL.set(false);
        PENDING_EXCEPTION.set(false);
        DISPOSE_CALLS.set(0);
        INSTALLED_HOOK.set(None);
        ENABLE_RESULT.set(raw::JVMTI_ERROR_NONE);
        DISPATCH_ON_ENABLE.set(false);
        DISABLE_RESULT.set(raw::JVMTI_ERROR_NONE);
        DISABLE_CALLS.set(0);
        ALLOCATE_CALLS.set(0);
        RETRANSFORM_COUNT.set(-1);
        EXPECTED_JVMTI_VERSION.set(runtime.jvmti_version());
        EXPECTED_CALLBACKS_SIZE.set(runtime.jvmti_event_callbacks_size());
        LAST_CALLBACKS_SIZE.set(0);
        let mut vm_table = [std::ptr::null::<c_void>(); 8];
        vm_table[5] = detach as *const c_void;
        vm_table[6] = scope_get as *const c_void;
        vm_table[7] = attach as *const c_void;
        let mut vm = vm_table.as_ptr().cast::<sys::JNIInvokeInterface_>();
        let vm = NonNull::from(&mut vm);
        let connection = unsafe { crate::Connection::from_vm_with_runtime(vm, runtime) };
        test(&connection, NonNull::from(&mut env));
        connection.close().unwrap();
        assert!(scope::cleanup_owners(vm).is_empty());
        assert!(!ATTACHED.get());
    }

    #[test]
    fn hook_is_visible_during_enable_and_removed_if_activation_fails() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        session_fixture(|connection, pointer| {
            let mut session = connection.jvmti_session().unwrap();
            assert!(matches!(
                session.enable_class_file_load_hook(|_| None),
                Err(Error::JvmtiSessionNotOpen)
            ));
            assert!(matches!(
                session.disable_class_file_load_hook(),
                Err(Error::JvmtiSessionNotOpen)
            ));
            session.open(&JvmtiCapabilities::default()).unwrap();
            assert!(matches!(
                session.enable_class_file_load_hook(|_| None),
                Err(Error::JvmtiRetransformCapabilityRequired)
            ));
            let mut caps = JvmtiCapabilities::default();
            caps.set_can_retransform_classes(true);
            session.open(&caps).unwrap();

            DISPATCH_ON_ENABLE.set(true);
            ENABLE_RESULT.set(raw::jvmtiError::INTERNAL);
            let capture = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&capture);
            assert!(matches!(
                session.enable_class_file_load_hook(move |_| {
                    observed.fetch_add(1, Ordering::Relaxed);
                    None
                }),
                Err(Error::Jvmti {
                    operation: "SetEventNotificationMode",
                    code: 113
                })
            ));
            assert_eq!(Arc::strong_count(&capture), 1);
            assert!(dispatch(
                INSTALLED_HOOK.get().unwrap(),
                pointer.as_ptr() as usize
            ));
            assert_eq!(capture.load(Ordering::Relaxed), 1);

            let observed = Arc::clone(&capture);
            session
                .enable_class_file_load_hook(move |_| {
                    observed.fetch_add(1, Ordering::Relaxed);
                    None
                })
                .unwrap();
            assert_eq!(capture.load(Ordering::Relaxed), 2);
            assert!(matches!(
                session.enable_class_file_load_hook(|_| None),
                Err(Error::ClassFileLoadHookAlreadyEnabled)
            ));
            session.disable_class_file_load_hook().unwrap();
            DISPOSE_CALLS.set(1);
            session.close().unwrap();
        });
    }

    #[test]
    fn retrying_disabled_hook_finishes_detachment_without_disabling_again() {
        session_fixture(|connection, _| {
            let mut session = connection.jvmti_session().unwrap();
            let mut caps = JvmtiCapabilities::default();
            caps.set_can_retransform_classes(true);
            session.open(&caps).unwrap();
            session.enable_class_file_load_hook(|_| None).unwrap();
            assert!(!ATTACHED.get());

            DETACH_FAIL.set(true);
            assert!(matches!(
                session.disable_class_file_load_hook(),
                Err(Error::Cleanup { .. })
            ));
            assert_eq!(DISABLE_CALLS.get(), 1);
            assert!(ATTACHED.get());
            assert!(matches!(
                session.disable_class_file_load_hook(),
                Err(Error::Cleanup { .. })
            ));

            DETACH_FAIL.set(false);
            session.disable_class_file_load_hook().unwrap();
            assert!(!ATTACHED.get());
            assert_eq!(DISABLE_CALLS.get(), 1);
            DISPOSE_CALLS.set(1);
            session.close().unwrap();
        });
    }

    #[test]
    fn retransformation_forwards_class_handles_and_native_errors() {
        session_fixture(|connection, _| {
            let mut session = connection.jvmti_session().unwrap();
            assert!(matches!(
                session.retransform_classes(&[]),
                Err(Error::JvmtiSessionNotOpen)
            ));
            let mut caps = JvmtiCapabilities::default();
            caps.set_can_retransform_classes(true);
            session.open(&caps).unwrap();
            session.retransform_classes(&[]).unwrap();
            assert_eq!(RETRANSFORM_COUNT.get(), 0);
            assert!(matches!(
                session.retransform_classes(&[&JClass::null()]),
                Err(Error::Jvmti {
                    operation: "RetransformClasses",
                    code: 21
                })
            ));
            assert_eq!(RETRANSFORM_COUNT.get(), 1);
            DISPOSE_CALLS.set(1);
            session.close().unwrap();
        });

        // Exercise the conversion directly. A slice over the limit would need
        // more than 16 GiB of valid references on this target.
        assert_eq!(class_count(i32::MAX as usize).unwrap(), i32::MAX);
        assert!(matches!(
            class_count(i32::MAX as usize + 1),
            Err(Error::TooManyClasses)
        ));
    }

    #[test]
    fn public_session_retries_disposal_and_keeps_connection_busy() {
        session_fixture(|connection, pointer| {
            let mut session = connection.jvmti_session().unwrap();
            session.open(&JvmtiCapabilities::default()).unwrap();
            assert!(matches!(
                session.close(),
                Err(Error::Jvmti {
                    operation: "DisposeEnvironment",
                    ..
                })
            ));
            assert_eq!(session.environment.as_ref().unwrap().pointer, pointer);
            assert!(matches!(
                session.open(&JvmtiCapabilities::default()),
                Err(Error::Closing)
            ));
            assert!(matches!(
                connection.close(),
                Err(Error::Busy { active_scopes: 1 })
            ));
            session.close().unwrap();
            session.close().unwrap();
            assert_eq!(DISPOSE_CALLS.get(), 2);
            assert_eq!(LAST_ENV.get(), pointer.as_ptr() as usize);
        });
    }

    #[test]
    fn public_session_does_not_dispose_twice_after_failed_detach() {
        session_fixture(|connection, _| {
            let mut session = connection.jvmti_session().unwrap();
            session.open(&JvmtiCapabilities::default()).unwrap();
            DISPOSE_CALLS.set(1);
            DETACH_FAIL.set(true);
            assert!(matches!(session.close(), Err(Error::Cleanup { .. })));
            assert!(session.environment.is_none());
            assert!(matches!(
                connection.close(),
                Err(Error::Busy { active_scopes: 1 })
            ));
            DETACH_FAIL.set(false);
            session.close().unwrap();
            assert_eq!(DISPOSE_CALLS.get(), 2);
        });
    }

    #[test]
    fn dropped_session_retains_disposal_and_error_for_owner_thread() {
        session_fixture(|connection, pointer| {
            let mut session = connection.jvmti_session().unwrap();
            session.open(&JvmtiCapabilities::default()).unwrap();
            drop(session);
            std::thread::scope(|threads| {
                threads
                    .spawn(|| {
                        assert!(matches!(
                            connection.close(),
                            Err(Error::CleanupPending { .. })
                        ))
                    })
                    .join()
                    .unwrap();
            });
            assert!(matches!(
                connection.close(),
                Err(Error::Jvmti {
                    operation: "DisposeEnvironment",
                    ..
                })
            ));
            assert_eq!(LAST_ENV.get(), pointer.as_ptr() as usize);
            assert_eq!(DISPOSE_CALLS.get(), 2);
            connection.close().unwrap();
        });
    }

    #[test]
    fn pending_exception_on_drop_preserves_environment_and_host_exception() {
        session_fixture(|connection, pointer| {
            let mut session = connection.jvmti_session().unwrap();
            session.open(&JvmtiCapabilities::default()).unwrap();
            PENDING_EXCEPTION.set(true);
            drop(session);
            assert!(PENDING_EXCEPTION.get());
            assert_eq!(DISPOSE_CALLS.get(), 0);
            PENDING_EXCEPTION.set(false);
            DISPOSE_CALLS.set(1);
            assert!(matches!(
                connection.close(),
                Err(Error::PendingJavaException)
            ));
            assert_eq!(DISPOSE_CALLS.get(), 2);
            assert_eq!(LAST_ENV.get(), pointer.as_ptr() as usize);
            connection.close().unwrap();
        });
    }

    #[test]
    fn connection_drop_preserves_pending_environment_and_unreported_errors() {
        session_fixture(|connection, pointer| {
            let vm = connection.jvmti_session().unwrap().vm;
            let first = unsafe { crate::Connection::from_vm(vm) };
            let mut session = first.jvmti_session().unwrap();
            session.open(&JvmtiCapabilities::default()).unwrap();
            drop(session);
            DISPOSE_CALLS.set(0);
            drop(first);
            assert_eq!(DISPOSE_CALLS.get(), 1);
            // A later connection retries the pointer and observes both failed cleanups.
            for _ in 0..2 {
                assert!(matches!(
                    connection.close(),
                    Err(Error::Jvmti {
                        operation: "DisposeEnvironment",
                        ..
                    })
                ));
            }
            assert_eq!(DISPOSE_CALLS.get(), 2);
            assert_eq!(LAST_ENV.get(), pointer.as_ptr() as usize);
            connection.close().unwrap();
        });
    }

    #[test]
    fn dropped_session_keeps_simultaneous_disposal_and_detach_errors() {
        session_fixture(|connection, _| {
            let mut session = connection.jvmti_session().unwrap();
            session.open(&JvmtiCapabilities::default()).unwrap();
            DETACH_FAIL.set(true);
            drop(session);
            DETACH_FAIL.set(false);
            assert!(
                matches!(connection.close(), Err(Error::Cleanup { operation: Some(error), .. })
                if matches!(*error, Error::Jvmti { operation: "DisposeEnvironment", .. }))
            );
            assert_eq!(DISPOSE_CALLS.get(), 2);
            connection.close().unwrap();
        });
    }

    #[test]
    fn in_progress_retry_remains_visible_to_reentrant_and_remote_shutdown() {
        session_fixture(|connection, _| {
            let mut session = connection.jvmti_session().unwrap();
            let vm = session.vm;
            session.open(&JvmtiCapabilities::default()).unwrap();
            drop(session);
            let cleanup = scope::take_jvmti(vm).unwrap().unwrap();
            assert!(scope::take_cleanup_error(vm).is_none());
            assert!(matches!(
                connection.close(),
                Err(Error::CleanupPending { .. })
            ));
            std::thread::scope(|threads| {
                threads
                    .spawn(|| {
                        assert!(matches!(
                            connection.close(),
                            Err(Error::CleanupPending { .. })
                        ))
                    })
                    .join()
                    .unwrap();
            });
            drop(cleanup);
            assert!(matches!(
                connection.close(),
                Err(Error::Jvmti {
                    operation: "DisposeEnvironment",
                    ..
                })
            ));
            connection.close().unwrap();
        });
    }

    unsafe extern "system" fn get(
        _: *mut sys::JavaVM,
        output: *mut *mut std::ffi::c_void,
        version: i32,
    ) -> i32 {
        assert_eq!(version, EXPECTED_JVMTI_VERSION.get());
        let (code, pointer) = GET_RESULT.get();
        unsafe {
            *output = pointer;
        }
        code
    }

    #[test]
    fn jvmti_version_and_callbacks_size_match_admitted_java_runtimes() {
        let cases = [
            (JavaRuntime::Java8, raw::JVMTI_VERSION_1_2, 35 * 8),
            (JavaRuntime::Java17, raw::version_for_feature(17), 37 * 8),
            (JavaRuntime::Java21, raw::JVMTI_VERSION_21, 39 * 8),
        ];
        for (runtime, expected_version, expected_callbacks_size) in cases {
            assert_eq!(runtime.jvmti_version(), expected_version);
            assert_eq!(
                runtime.jvmti_event_callbacks_size(),
                expected_callbacks_size
            );
            session_fixture_for(runtime, |connection, _| {
                let mut session = connection.jvmti_session().unwrap();
                let mut caps = JvmtiCapabilities::default();
                caps.set_can_retransform_classes(true);
                session.open(&caps).unwrap();
                session.enable_class_file_load_hook(|_| None).unwrap();
                assert_eq!(LAST_CALLBACKS_SIZE.get(), expected_callbacks_size);
                session.retransform_classes(&[]).unwrap();
                assert_eq!(RETRANSFORM_COUNT.get(), 0);
                session.disable_class_file_load_hook().unwrap();
                DISPOSE_CALLS.set(1);
                session.close().unwrap();
            });
        }
    }

    #[test]
    fn opening_checks_status_before_outputs_and_validates_pointers() {
        EXPECTED_JVMTI_VERSION.set(raw::JVMTI_VERSION_21);
        let mut table = [std::ptr::null::<std::ffi::c_void>(); 8];
        table[6] = get as *const std::ffi::c_void;
        let mut vm = table.as_ptr().cast::<sys::JNIInvokeInterface_>();
        let vm = NonNull::from(&mut vm);
        GET_RESULT.set((sys::JNI_EVERSION, std::ptr::dangling_mut::<u8>().cast()));
        assert!(matches!(
            unsafe { Environment::open(vm, JavaRuntime::Java21) },
            Err(Error::Operation(_))
        ));
        let mut env = raw::jvmtiEnv {
            functions: std::ptr::null(),
        };
        for pointer in [
            std::ptr::null_mut(),
            std::ptr::dangling_mut::<u8>().cast(),
            (&mut env as *mut raw::jvmtiEnv).cast(),
        ] {
            GET_RESULT.set((sys::JNI_OK, pointer));
            assert!(matches!(
                unsafe { Environment::open(vm, JavaRuntime::Java21) },
                Err(Error::InvalidJvmtiEnvironment)
            ));
        }
        let mut functions: raw::jvmtiInterface_1_ = unsafe { std::mem::zeroed() };
        functions.DisposeEnvironment = Some(failing_dispose);
        env.functions = &functions;
        GET_RESULT.set((sys::JNI_OK, (&mut env as *mut raw::jvmtiEnv).cast()));
        let mut owned = Some(unsafe { Environment::open(vm, JavaRuntime::Java21).unwrap() });
        assert!(matches!(
            owned
                .as_ref()
                .unwrap()
                .add_capabilities(&JvmtiCapabilities::default()),
            Err(Error::InvalidJvmtiEnvironment)
        ));
        DISPOSE_CALLS.set(1);
        dispose(&mut owned).unwrap();
    }

    unsafe extern "system" fn failing_dispose(env: *mut raw::jvmtiEnv) -> raw::jvmtiError {
        LAST_ENV.set(env as usize);
        let calls = DISPOSE_CALLS.replace(DISPOSE_CALLS.get() + 1);
        if calls == 0 {
            raw::jvmtiError::INTERNAL
        } else {
            raw::JVMTI_ERROR_NONE
        }
    }

    unsafe extern "system" fn unavailable(
        _: *mut raw::jvmtiEnv,
        caps: *const JvmtiCapabilities,
    ) -> raw::jvmtiError {
        assert!(unsafe { (*caps).can_tag_objects() });
        raw::jvmtiError::NOT_AVAILABLE
    }

    #[test]
    fn capability_error_and_dispose_failure_preserve_the_same_environment() {
        // All unused FFI slots are nullable function pointers or reserved pointers.
        let mut table: raw::jvmtiInterface_1_ = unsafe { std::mem::zeroed() };
        table.DisposeEnvironment = Some(failing_dispose);
        table.AddCapabilities = Some(unavailable);
        let mut env = raw::jvmtiEnv { functions: &table };
        let pointer = NonNull::from(&mut env);
        let mut owned = Some(Environment::new(pointer));
        let mut caps = JvmtiCapabilities::default();
        caps.set_can_tag_objects(true);
        assert!(matches!(
            owned.as_ref().unwrap().add_capabilities(&caps),
            Err(Error::Jvmti {
                operation: "AddCapabilities",
                code: 98
            })
        ));
        assert_eq!(owned.as_ref().unwrap().pointer, pointer);
        DISPOSE_CALLS.set(0);
        assert!(matches!(
            dispose(&mut owned),
            Err(Error::Jvmti {
                operation: "DisposeEnvironment",
                code: 113
            })
        ));
        assert_eq!(owned.as_ref().unwrap().pointer, pointer);
        assert_eq!(LAST_ENV.get(), pointer.as_ptr() as usize);
        dispose(&mut owned).unwrap();
        dispose(&mut owned).unwrap();
        assert!(owned.is_none());
        assert_eq!(DISPOSE_CALLS.get(), 2);
        assert_eq!(LAST_ENV.get(), pointer.as_ptr() as usize);
    }

    #[test]
    fn session_reservation_blocks_shutdown_and_close_is_idempotent() {
        let connection = unsafe { crate::Connection::from_vm(NonNull::dangling()) };
        let mut session = connection.jvmti_session().unwrap();
        assert!(matches!(
            connection.close(),
            Err(Error::Busy { active_scopes: 1 })
        ));
        session.close().unwrap();
        session.close().unwrap();
        assert!(matches!(
            session.open(&JvmtiCapabilities::default()),
            Err(Error::Closed)
        ));
        connection.close().unwrap();
        assert!(matches!(connection.jvmti_session(), Err(Error::Closed)));
    }
}

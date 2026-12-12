use super::{Environment, check, raw};
use crate::{Error, Result, connection::JavaRuntime};
use jvmti_bindings::jni as sys;
use std::{
    cell::Cell,
    collections::BTreeMap,
    ffi::{CStr, c_char},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::NonNull,
    sync::{Arc, Mutex, RwLock},
};

/// Borrowed inputs to a `ClassFileLoadHook` invocation.
#[non_exhaustive]
pub struct ClassFileLoad<'a> {
    /// Internal class name in modified UTF-8, when supplied by the JVM.
    pub name: Option<&'a CStr>,
    /// True for redefinition or retransformation of an existing class.
    pub redefining: bool,
    /// Class file bytes at this point in the JVMTI transformation chain.
    pub bytes: &'a [u8],
}

type Callback = dyn for<'a> Fn(ClassFileLoad<'a>) -> Option<Vec<u8>> + Send + Sync;

struct Hook {
    callback: Box<Callback>,
    allocate: raw::JvmtiAllocateFn,
}

type Registration = Arc<RwLock<Option<Hook>>>;
static HOOKS: Mutex<BTreeMap<usize, Registration>> = Mutex::new(BTreeMap::new());

thread_local! {
    static IN_HOOK: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn reject_reentrant_call() -> Result<()> {
    if IN_HOOK.try_with(Cell::get).unwrap_or(false) {
        Err(Error::JvmtiCallFromClassFileLoadHook)
    } else {
        Ok(())
    }
}

pub(super) fn install(
    environment: &Environment,
    runtime: JavaRuntime,
) -> Result<raw::JvmtiAllocateFn> {
    let table = environment.table();
    let allocate = unsafe { std::ptr::addr_of!((*table).Allocate).read() }
        .ok_or(Error::InvalidJvmtiEnvironment)?;
    let set = unsafe { std::ptr::addr_of!((*table).SetEventCallbacks).read() }
        .ok_or(Error::InvalidJvmtiEnvironment)?;
    let mut callbacks: raw::jvmtiEventCallbacks = unsafe { std::mem::zeroed() };
    callbacks.ClassFileLoadHook = Some(trampoline);
    let callbacks_size = runtime.jvmti_event_callbacks_size();
    debug_assert!(callbacks_size > 0 && (callbacks_size as usize) <= size_of_val(&callbacks));
    check("SetEventCallbacks", unsafe {
        set(environment.pointer.as_ptr(), &callbacks, callbacks_size)
    })?;
    Ok(allocate)
}

pub(super) fn start(
    pointer: NonNull<raw::jvmtiEnv>,
    allocate: raw::JvmtiAllocateFn,
    callback: impl for<'a> Fn(ClassFileLoad<'a>) -> Option<Vec<u8>> + Send + Sync + 'static,
) {
    let hook = Hook {
        callback: Box::new(callback),
        allocate,
    };
    HOOKS
        .lock()
        .unwrap()
        .insert(pointer.as_ptr() as usize, Arc::new(RwLock::new(Some(hook))));
}

pub(super) fn stop(pointer: NonNull<raw::jvmtiEnv>) {
    let registration = HOOKS.lock().unwrap().remove(&(pointer.as_ptr() as usize));
    if let Some(registration) = registration {
        // A late dispatch holding a clone either finishes before this write or sees None.
        let hook = registration.write().unwrap().take();
        contain_panic(|| drop(hook));
    }
}

fn contain_panic(run: impl FnOnce()) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(run))
        && let Err(second) = catch_unwind(AssertUnwindSafe(|| drop(payload)))
    {
        // Dropping another payload could start an unbounded chain of panics.
        std::mem::forget(second);
    }
}

unsafe extern "system" fn trampoline(
    env: *mut raw::jvmtiEnv,
    _: *mut sys::JNIEnv,
    class_being_redefined: sys::jclass,
    _: sys::jobject,
    name: *const c_char,
    _: sys::jobject,
    class_data_len: i32,
    class_data: *const u8,
    new_class_data_len: *mut i32,
    new_class_data: *mut *mut u8,
) {
    let _ = IN_HOOK.try_with(|in_hook| {
        if in_hook.replace(true) {
            return;
        }
        contain_panic(|| {
            let registration = HOOKS.lock().unwrap().get(&(env as usize)).cloned();
            let Some(registration) = registration else {
                return;
            };
            let hook = registration.read().unwrap();
            let Some(hook) = hook.as_ref() else { return };
            if class_data_len < 0
                || class_data.is_null()
                || new_class_data_len.is_null()
                || !new_class_data_len.is_aligned()
                || new_class_data.is_null()
                || !new_class_data.is_aligned()
            {
                return;
            }
            // JVMTI owns the input buffers for the duration of the event.
            let event = ClassFileLoad {
                name: (!name.is_null()).then(|| unsafe { CStr::from_ptr(name) }),
                redefining: !class_being_redefined.is_null(),
                bytes: unsafe { std::slice::from_raw_parts(class_data, class_data_len as usize) },
            };
            let Some(bytes) = (hook.callback)(event) else {
                return;
            };
            let Ok(length) = i32::try_from(bytes.len()) else {
                return;
            };
            if length == 0 {
                return;
            }
            let mut replacement = std::ptr::null_mut();
            if unsafe { (hook.allocate)(env, i64::from(length), &mut replacement) }
                == raw::JVMTI_ERROR_NONE
                && !replacement.is_null()
            {
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), replacement, bytes.len());
                    *new_class_data_len = length;
                    *new_class_data = replacement;
                }
            }
        });
        in_hook.set(false);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jvmti::{
        JvmtiCapabilities,
        tests::{
            ALLOCATE_CALLS, DISABLE_CALLS, DISABLE_RESULT, INSTALLED_HOOK, dispatch,
            session_fixture,
        },
    };
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    #[test]
    fn close_drains_callbacks_and_retries_disable_and_disposal() {
        session_fixture(|connection, pointer| {
            let mut session = connection.jvmti_session().unwrap();
            let mut caps = JvmtiCapabilities::default();
            caps.set_can_retransform_classes(true);
            session.open(&caps).unwrap();
            DISABLE_RESULT.set(raw::jvmtiError::INTERNAL);

            let key = pointer.as_ptr() as usize;
            let (entered, active) = mpsc::channel();
            let (release, released) = mpsc::channel();
            let released = Mutex::new(released);
            let capture = Arc::new(());
            let weak = Arc::downgrade(&capture);
            session
                .enable_class_file_load_hook(move |_| {
                    // The captured value is released after draining, even on failed disable.
                    let _capture = &capture;
                    entered.send(()).unwrap();
                    released
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                    None
                })
                .unwrap();
            let hook = INSTALLED_HOOK.get().unwrap();
            let registration = HOOKS.lock().unwrap()[&key].clone();
            std::thread::scope(|threads| {
                threads.spawn(move || assert!(dispatch(hook, key)));
                active.recv_timeout(Duration::from_secs(5)).unwrap();
                threads.spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while HOOKS.lock().unwrap().contains_key(&key) {
                        assert!(Instant::now() < deadline);
                        std::thread::yield_now();
                    }
                    assert!(registration.try_write().is_err());
                    // A late JVM dispatch cannot enter the detached hook.
                    assert!(dispatch(hook, key));
                    release.send(()).unwrap();
                });
                assert!(matches!(
                    session.close(),
                    Err(Error::Jvmti {
                        operation: "SetEventNotificationMode",
                        ..
                    })
                ));
                assert!(weak.upgrade().is_none());
            });
            assert_eq!(DISABLE_CALLS.get(), 1);

            // Drop retries notification disable, then retains the disposal failure.
            drop(session);
            assert_eq!(DISABLE_CALLS.get(), 2);
            assert!(matches!(
                connection.close(),
                Err(Error::Jvmti {
                    operation: "DisposeEnvironment",
                    ..
                })
            ));
            assert_eq!(DISABLE_CALLS.get(), 2);
            connection.close().unwrap();
        });
    }

    #[test]
    fn nested_dispatch_is_skipped_and_failed_allocation_leaves_outputs_unchanged() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        session_fixture(|connection, pointer| {
            let mut session = connection.jvmti_session().unwrap();
            let mut caps = JvmtiCapabilities::default();
            caps.set_can_retransform_classes(true);
            session.open(&caps).unwrap();
            let key = pointer.as_ptr() as usize;
            let calls = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&calls);
            let rejected = Arc::new(AtomicBool::new(false));
            let observed_rejection = Arc::clone(&rejected);
            session
                .enable_class_file_load_hook(move |_| {
                    if observed.fetch_add(1, Ordering::Relaxed) == 0 {
                        observed_rejection.store(
                            matches!(
                                reject_reentrant_call(),
                                Err(Error::JvmtiCallFromClassFileLoadHook)
                            ),
                            Ordering::Relaxed,
                        );
                        assert!(dispatch(INSTALLED_HOOK.get().unwrap(), key));
                    }
                    Some(vec![1])
                })
                .unwrap();
            assert!(dispatch(INSTALLED_HOOK.get().unwrap(), key));
            session.disable_class_file_load_hook().unwrap();
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            assert!(rejected.load(Ordering::Relaxed));
            assert_eq!(ALLOCATE_CALLS.get(), 1);
            assert!(reject_reentrant_call().is_ok());
            assert!(session.close().is_err());
            session.close().unwrap();
        });
    }
}

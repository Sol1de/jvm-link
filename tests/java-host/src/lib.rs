//! Technical Java 8/17/21 adapter: compiles private discovery and scope modules unchanged.
use jvm_link::{Connection, DiscoveryError, Error, Result};

#[path = "../../../src/config.rs"]
mod config;
#[path = "../../../src/scope.rs"]
#[allow(
    unexpected_cfgs,
    reason = "The private JNI fixture stays JNI-only; JVMTI tests use the public library."
)]
mod scope;

#[path = "../../../src/vm_lookup.rs"]
mod vm_lookup;

/// # Safety
/// Called only by DiscoveryHost on its live supported JVM.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_DiscoveryHost_check(
    env: *mut jni::sys::JNIEnv,
    _: jni::sys::jclass,
) -> jni::sys::jboolean {
    // Keep assertions/panics inside Rust; never unwind through the JNI boundary.
    let passed = std::panic::catch_unwind(|| unsafe {
        let mut expected = std::ptr::null_mut();
        let code = ((**env).v1_1.GetJavaVM)(env, &mut expected);
        assert_eq!(code, jni::sys::JNI_OK);
        assert!(!expected.is_null());
        for _ in 0..10 {
            assert_eq!(vm_lookup::discover().unwrap().as_ptr(), expected);
        }
        let vm = std::ptr::NonNull::new(expected).unwrap();
        exercise_cycles(vm);
        exercise_shutdown(vm);
        #[cfg(feature = "jvmti-checks")]
        {
            exercise_jvmti(vm);
            exercise_retransformation();
        }
        exercise_scopes(vm, false);
        let address = expected as usize;
        std::thread::spawn(move || {
            let vm = std::ptr::NonNull::new(address as *mut jni::sys::JavaVM).unwrap();
            let connection = Connection::connect_existing().unwrap();
            assert_eq!(status(vm), jni::sys::JNI_EDETACHED);
            connection.close().unwrap();
            exercise_cycles(vm);
            #[cfg(feature = "jvmti-checks")]
            exercise_jvmti(vm);
            exercise_scopes(vm, true);
            assert!(scope::cleanup_owners(vm).is_empty());
            assert!(scope::take_cleanup_error(vm).is_none());
        })
        .join()
        .unwrap();
    });
    passed.is_ok()
}

/// # Safety
/// Called only by DiscoveryHost on its live supported JVM.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_DiscoveryHost_admission(
    _: *mut jni::sys::JNIEnv,
    _: jni::sys::jclass,
) -> jni::sys::jint {
    std::panic::catch_unwind(|| match unsafe { Connection::connect_existing() } {
        Ok(connection) => {
            connection.close().unwrap();
            1
        }
        Err(Error::UnsupportedJavaVersion { detected }) => -i32::from(detected),
        Err(Error::JavaVersionUndetermined) => 0,
        Err(error) => panic!("unexpected admission error: {error:?}"),
    })
    .unwrap_or(-1)
}

unsafe fn exercise_shutdown(vm: std::ptr::NonNull<jni::sys::JavaVM>) {
    let connection = unsafe { Connection::connect_existing().unwrap() };
    connection
        .with_env(|_| {
            assert!(matches!(
                connection.close(),
                Err(Error::Busy { active_scopes: 1 })
            ));
            assert!(matches!(
                connection.with_env(|_| Ok(())),
                Err(Error::Closing)
            ));
            Ok(())
        })
        .unwrap();
    connection.close().unwrap();
    connection.close().unwrap();
    assert_eq!(unsafe { status(vm) }, jni::sys::JNI_OK);

    let connection = unsafe { Connection::connect_existing().unwrap() };
    let barrier = std::sync::Barrier::new(2);
    let address = vm.as_ptr() as usize;
    std::thread::scope(|threads| {
        threads.spawn(|| {
            connection
                .with_env(|env| {
                    let local = env.new_string("alive during close")?;
                    barrier.wait();
                    barrier.wait();
                    assert_eq!(local.try_to_string(env)?, "alive during close");
                    Ok(())
                })
                .unwrap();
            let vm = std::ptr::NonNull::new(address as *mut jni::sys::JavaVM).unwrap();
            assert_eq!(unsafe { status(vm) }, jni::sys::JNI_EDETACHED);
        });
        barrier.wait();
        assert!(matches!(
            connection.close(),
            Err(Error::Busy { active_scopes: 1 })
        ));
        assert!(matches!(
            connection.with_env(|_| Ok(())),
            Err(Error::Closing)
        ));
        barrier.wait();
    });
    std::thread::scope(|threads| {
        for _ in 0..8 {
            threads.spawn(|| connection.close().unwrap());
        }
    });
    assert!(matches!(
        connection.with_env(|_| Ok(())),
        Err(Error::Closed)
    ));

    let connection = unsafe { Connection::connect_existing().unwrap() };
    assert!(matches!(
        connection.with_env::<()>(|_| Err(Error::Closing)),
        Err(Error::Closing)
    ));
    assert!(
        std::panic::catch_unwind(|| {
            connection.with_env::<()>(|_| panic!("expected connection operation panic"))
        })
        .is_err()
    );
    connection.close().unwrap();
    assert_eq!(unsafe { status(vm) }, jni::sys::JNI_OK);
}

unsafe fn status(vm: std::ptr::NonNull<jni::sys::JavaVM>) -> i32 {
    let mut env = std::ptr::null_mut();
    unsafe { ((**vm.as_ptr()).v1_2.GetEnv)(vm.as_ptr(), &mut env, config::get().jni_version()) }
}

#[cfg(feature = "jvmti-checks")]
unsafe fn exercise_retransformation() {
    use jni::jni_str;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let connection = unsafe { Connection::connect_existing().unwrap() };
    let mut session = connection.jvmti_session().unwrap();
    connection
        .with_env(|env| {
            let target = env.find_class(jni_str!("DiscoveryHost$RetransformTarget"))?;
            let value = |env: &mut jni::Env<'_>| {
                env.call_static_method(&target, jni_str!("value"), jni::jni_sig!("()I"), &[])?
                    .i()
            };
            assert_eq!(value(env)?, 1);
            let mut caps = jvm_link::JvmtiCapabilities::default();
            caps.set_can_retransform_classes(true);
            session.open(&caps)?;

            let matches_target = |event: &jvm_link::ClassFileLoad<'_>| {
                event.redefining
                    && event
                        .name
                        .is_some_and(|name| name.to_bytes() == b"DiscoveryHost$RetransformTarget")
            };
            let calls = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&calls);
            session.enable_class_file_load_hook(move |event| {
                if matches_target(&event) {
                    observed.fetch_add(1, Ordering::Relaxed);
                    panic!("expected ClassFileLoadHook panic");
                }
                None
            })?;
            session.retransform_classes(&[&target])?;
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            assert_eq!(value(env)?, 1);
            session.disable_class_file_load_hook()?;

            let observed = Arc::clone(&calls);
            session.enable_class_file_load_hook(move |event| {
                if !matches_target(&event) {
                    return None;
                }
                let mut bytes = event.bytes.to_vec();
                // javac emits iconst_1; ireturn for the fixture's only method body.
                let offset = bytes.windows(2).position(|op| op == [0x04, 0xac])?;
                bytes[offset] = 0x05;
                observed.fetch_add(1, Ordering::Relaxed);
                Some(bytes)
            })?;
            session.retransform_classes(&[&target])?;
            assert_eq!(value(env)?, 2);
            assert_eq!(calls.load(Ordering::Relaxed), 2);
            session.disable_class_file_load_hook()?;
            assert_eq!(value(env)?, 2);
            session.retransform_classes(&[&target])?;
            assert_eq!(value(env)?, 1);
            assert_eq!(calls.load(Ordering::Relaxed), 2);

            let capture = Arc::new(());
            let released = Arc::downgrade(&capture);
            session.enable_class_file_load_hook(move |_| {
                let _capture = &capture;
                None
            })?;
            session.close()?;
            assert!(released.upgrade().is_none());
            assert_eq!(value(env)?, 1);
            session.close()
        })
        .unwrap();
    connection.close().unwrap();
}

unsafe fn exercise_cycles(vm: std::ptr::NonNull<jni::sys::JavaVM>) {
    let before = unsafe { status(vm) };
    for _ in 0..32 {
        let connection = unsafe { Connection::connect_existing().unwrap() };
        assert_eq!(unsafe { status(vm) }, before);
        for _ in 0..8 {
            let value = connection
                .with_env(|env| {
                    let local = env.new_string("repeated public scope")?;
                    connection.with_env(|inner| {
                        let _local = inner.new_string("nested public scope")?;
                        Ok(())
                    })?;
                    local.try_to_string(env).map_err(Error::from)
                })
                .unwrap();
            assert_eq!(value, "repeated public scope");
            assert_eq!(unsafe { status(vm) }, before);
        }
        connection.close().unwrap();
        connection.close().unwrap();
        assert!(matches!(
            connection.with_env(|_| Ok(())),
            Err(Error::Closed)
        ));
        drop(connection);
        assert_eq!(unsafe { status(vm) }, before);
    }
}

#[cfg(feature = "jvmti-checks")]
unsafe fn exercise_jvmti(vm: std::ptr::NonNull<jni::sys::JavaVM>) {
    use jvm_link::JvmtiCapabilities;
    let before = unsafe { status(vm) };
    let connection = unsafe { Connection::connect_existing().unwrap() };
    let mut session = connection.jvmti_session().unwrap();
    session.open(&JvmtiCapabilities::default()).unwrap();
    let mut caps = JvmtiCapabilities::default();
    caps.set_can_tag_objects(true);
    session.open(&caps).unwrap();
    assert_eq!(unsafe { status(vm) }, before);
    assert!(matches!(
        connection.close(),
        Err(Error::Busy { active_scopes: 1 })
    ));
    session.close().unwrap();
    session.close().unwrap();
    connection.close().unwrap();
    assert_eq!(unsafe { status(vm) }, before);

    let connection = unsafe { Connection::connect_existing().unwrap() };
    let mut session = connection.jvmti_session().unwrap();
    session.open(&JvmtiCapabilities::default()).unwrap();
    drop(session);
    connection.close().unwrap();
    assert_eq!(unsafe { status(vm) }, before);

    let connection = unsafe { Connection::connect_existing().unwrap() };
    let failure = connection.with_env::<()>(|env| {
        let mut session = connection.jvmti_session()?;
        session.open(&JvmtiCapabilities::default())?;
        env.throw_new(
            jni::jni_str!("java/lang/IllegalStateException"),
            jni::jni_str!("exception during JVMTI session"),
        )?;
        Ok(())
    });
    let Err(Error::JavaException { throwable, .. }) = failure else {
        panic!("missing Java exception after session Drop");
    };
    connection
        .with_env(|env| {
            assert!(!env.exception_check());
            assert_eq!(
                throwable.get_message(env)?.try_to_string(env)?,
                "exception during JVMTI session"
            );
            drop(throwable);
            Ok(())
        })
        .unwrap();
    assert!(matches!(
        connection.close(),
        Err(Error::PendingJavaException)
    ));
    connection.close().unwrap();
    assert_eq!(unsafe { status(vm) }, before);
}

unsafe fn exercise_scopes(vm: std::ptr::NonNull<jni::sys::JavaVM>, native: bool) {
    let expected = if native {
        jni::sys::JNI_EDETACHED
    } else {
        jni::sys::JNI_OK
    };
    assert_eq!(unsafe { status(vm) }, expected);
    unsafe { exercise_exceptions_and_references(vm) };
    assert_eq!(unsafe { status(vm) }, expected);
    for _ in 0..10 {
        unsafe {
            scope::with_env(vm, |env| {
                let local = env.new_string("outer frame")?;
                if native {
                    let thread = env
                        .call_static_method(
                            jni::jni_str!("java/lang/Thread"),
                            jni::jni_str!("currentThread"),
                            jni::jni_sig!("()Ljava/lang/Thread;"),
                            &[],
                        )?
                        .l()?;
                    assert!(
                        env.call_method(
                            &thread,
                            jni::jni_str!("isDaemon"),
                            jni::jni_sig!("()Z"),
                            &[]
                        )?
                        .z()?
                    );
                }
                scope::with_env(vm, |inner| {
                    let _local = inner.new_string("inner frame")?;
                    Ok(())
                })?;
                assert_eq!(status(vm), jni::sys::JNI_OK);
                assert!(matches!(
                    scope::with_env::<()>(vm, |_| Err(Error::Closing)),
                    Err(Error::Closing)
                ));
                let panic = std::panic::catch_unwind(|| {
                    scope::with_env::<()>(vm, |inner| {
                        let _local = inner.new_string("panic frame")?;
                        panic!("expected nested scope panic");
                    })
                });
                assert!(panic.is_err());
                assert_eq!(status(vm), jni::sys::JNI_OK);
                assert_eq!(local.try_to_string(env)?, "outer frame");
                assert!(matches!(
                    env.throw_new(
                        jni::jni_str!("java/lang/IllegalStateException"),
                        jni::jni_str!("host-owned"),
                    ),
                    Err(jni::errors::Error::JavaException)
                ));
                let before = env.exception_occurred().unwrap();
                assert!(matches!(
                    Connection::connect_existing(),
                    Err(Error::PendingJavaException)
                ));
                assert!(matches!(
                    scope::with_env::<()>(vm, |_| panic!("pending exception must block entry")),
                    Err(Error::PendingJavaException)
                ));
                assert!(env.exception_check());
                let after = env.exception_occurred().unwrap();
                env.exception_clear();
                assert!(env.is_same_object(&before, &after)?);
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(unsafe { status(vm) }, expected);
    }
    assert!(matches!(
        unsafe { scope::with_env::<()>(vm, |_| Err(Error::Closing)) },
        Err(Error::Closing)
    ));
    assert_eq!(unsafe { status(vm) }, expected);
    assert!(
        std::panic::catch_unwind(|| unsafe {
            scope::with_env::<()>(vm, |_| panic!("expected outer scope panic"))
        })
        .is_err()
    );
    assert_eq!(unsafe { status(vm) }, expected);
    unsafe {
        scope::retry_cleanup(vm).unwrap();
    }
    assert_eq!(unsafe { status(vm) }, expected);
}

unsafe fn exercise_exceptions_and_references(vm: std::ptr::NonNull<jni::sys::JavaVM>) {
    unsafe {
        exercise_allocation_failures(vm);
        for outcome in 0..3 {
            let mut weak = None;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                scope::with_env(vm, |env| {
                    let local = env.new_object(
                        jni::jni_str!("java/lang/Object"),
                        jni::jni_sig!("()V"),
                        &[],
                    )?;
                    weak = Some(env.new_weak_ref(&local)?);
                    match outcome {
                        0 => Ok(()),
                        1 => Err(Error::Closing),
                        _ => panic!("expected reference scope panic"),
                    }
                })
            }));
            match outcome {
                0 => result.unwrap().unwrap(),
                1 => assert!(matches!(result.unwrap(), Err(Error::Closing))),
                _ => assert!(result.is_err()),
            }
            await_collection(vm, &weak.unwrap());
        }

        let (global, weak) = scope::with_env(vm, |env| {
            let local = env.new_string("exported global")?;
            Ok((env.new_global_ref(&local)?, env.new_weak_ref(&local)?))
        })
        .unwrap();
        scope::with_env(vm, |env| {
            assert_eq!(global.try_to_string(env)?, "exported global");
            assert!(!weak.is_garbage_collected(env)?);
            drop(global);
            Ok(())
        })
        .unwrap();
        await_collection(vm, &weak);

        for outcome in 0..3 {
            let error = scope::with_env::<()>(vm, |env| {
                let failure = env.call_static_method(
                    jni::jni_str!("DiscoveryHost"),
                    jni::jni_str!("fail"),
                    jni::jni_sig!("()V"),
                    &[],
                );
                assert!(matches!(failure, Err(jni::errors::Error::JavaException)));
                match outcome {
                    0 => Ok(()),
                    1 => Err(failure.unwrap_err().into()),
                    _ => Err(Error::Closing),
                }
            })
            .unwrap_err();
            let Error::JavaException {
                throwable,
                operation,
            } = error
            else {
                panic!("missing throwable: {error:?}")
            };
            assert_eq!(operation.is_some(), outcome != 0);
            let weak = scope::with_env(vm, |env| {
                assert!(!env.exception_check());
                assert_eq!(
                    throwable.get_message(env)?.try_to_string(env)?,
                    "host operation failed"
                );
                let weak = env.new_weak_ref(&throwable)?;
                drop(throwable);
                Ok(weak)
            })
            .unwrap();
            await_collection(vm, &weak);
        }
        scope::with_env(vm, |env| {
            let panic = std::panic::catch_unwind(|| {
                scope::with_env::<()>(vm, |inner| {
                    let _ = inner.throw_new(
                        jni::jni_str!("java/lang/IllegalStateException"),
                        jni::jni_str!("panic"),
                    );
                    panic!("expected panic with pending exception");
                })
            });
            assert!(panic.is_err());
            assert!(!env.exception_check());
            Ok(())
        })
        .unwrap();
    }
}

unsafe fn exercise_allocation_failures(vm: std::ptr::NonNull<jni::sys::JavaVM>) {
    thread_local! {
        static OOM: std::cell::Cell<jni::sys::jthrowable> = const { std::cell::Cell::new(std::ptr::null_mut()) };
    }
    unsafe extern "system" fn no_memory(
        _: *mut jni::sys::JNIEnv,
        _: jni::sys::jobject,
    ) -> jni::sys::jobject {
        std::ptr::null_mut()
    }
    unsafe extern "system" fn no_memory_with_exception(
        env: *mut jni::sys::JNIEnv,
        _: jni::sys::jobject,
    ) -> jni::sys::jobject {
        OOM.with(|oom| {
            assert_eq!(
                unsafe { ((**env).v1_1.Throw)(env, oom.get()) },
                jni::sys::JNI_OK
            )
        });
        std::ptr::null_mut()
    }
    unsafe extern "system" fn frame_no_memory(env: *mut jni::sys::JNIEnv, _: i32) -> i32 {
        unsafe { no_memory_with_exception(env, std::ptr::null_mut()) };
        jni::sys::JNI_ENOMEM
    }
    struct Restore(*mut jni::sys::JNIEnv, jni::sys::JNIEnv);
    impl Drop for Restore {
        fn drop(&mut self) {
            unsafe { *self.0 = self.1 };
            OOM.with(|oom| oom.set(std::ptr::null_mut()));
        }
    }
    unsafe {
        for failure in 0..3 {
            scope::with_env(vm, |env| {
                let throwable = env.new_object(
                    jni::jni_str!("java/lang/IllegalStateException"),
                    jni::jni_sig!("()V"),
                    &[],
                )?;
                let throwable = env.cast_local::<jni::objects::JThrowable>(throwable)?;
                let oom = env.new_object(
                    jni::jni_str!("java/lang/OutOfMemoryError"),
                    jni::jni_sig!("()V"),
                    &[],
                )?;
                let raw = env.get_raw();
                // Supported JVMs (Java 8, 17, 21) supply the JNI 1.6 table prefix; no newer slot is read.
                let mut table = (**raw).v1_6;
                match failure {
                    0 => table.NewGlobalRef = no_memory,
                    1 => table.NewGlobalRef = no_memory_with_exception,
                    _ => table.PushLocalFrame = frame_no_memory,
                }
                let restore = Restore(raw, *raw);
                OOM.with(|slot| slot.set(oom.as_raw()));
                *raw = (&table as *const _ as *const jni::sys::JNINativeInterface_).cast();
                let result = scope::with_env::<()>(vm, |inner| {
                    assert_ne!(failure, 2, "callback ran after failed frame allocation");
                    inner.throw(&throwable)?;
                    Ok(())
                });
                drop(restore);
                assert!(!env.exception_check());
                match result.unwrap_err() {
                    Error::ExceptionCapture { source, operation } if failure < 2 => {
                        match failure {
                            0 => assert!(matches!(
                                source,
                                jni::errors::Error::JniCall(jni::errors::JniError::NoMemory)
                            )),
                            _ => assert!(matches!(source, jni::errors::Error::JavaException)),
                        }
                        assert!(matches!(
                            operation.as_deref(),
                            Some(Error::Operation(jni::errors::Error::JavaException))
                        ));
                    }
                    Error::JavaException {
                        throwable,
                        operation,
                    } if failure == 2 => {
                        assert!(env.is_same_object(&throwable, &oom)?);
                        assert!(matches!(
                            operation.as_deref(),
                            Some(Error::Frame(jni::errors::Error::JniCall(
                                jni::errors::JniError::NoMemory
                            )))
                        ));
                    }
                    error => panic!("unexpected allocation failure {failure}: {error:?}"),
                }
                Ok(())
            })
            .unwrap();
        }
    }
}

unsafe fn await_collection<T>(vm: std::ptr::NonNull<jni::sys::JavaVM>, weak: &jni::refs::Weak<T>)
where
    T: jni::refs::Reference
        + Into<jni::objects::JObject<'static>>
        + AsRef<jni::objects::JObject<'static>>
        + Default
        + Send
        + Sync
        + 'static,
{
    unsafe {
        scope::with_env(vm, |env| {
            for _ in 0..100 {
                env.call_static_method(
                    jni::jni_str!("java/lang/System"),
                    jni::jni_str!("gc"),
                    jni::jni_sig!("()V"),
                    &[],
                )?;
                if weak.is_garbage_collected(env)? {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("reference was retained after its owning scope/global ended");
        })
        .unwrap();
    }
}

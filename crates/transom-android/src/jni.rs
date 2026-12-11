// SPDX-License-Identifier: GPL-3.0-or-later
//! Just enough JNI for `io.github.jm2.transom.Platform`: calling its static methods, and
//! reading the byte arrays it passes.
//!
//! Everything goes through [`Env`], which exists only inside [`with_env`] (or a native
//! method): there the thread is attached and a local frame is open, so every local
//! reference made is released again, and no reference outlives its use.

use std::ffi::{CStr, c_void};
use std::marker::PhantomData;
use std::ptr;
use std::sync::OnceLock;

#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    missing_debug_implementations,
    clippy::all
)]
mod sys {
    include!(concat!(env!("OUT_DIR"), "/jni.rs"));
}
pub use sys::{JNIEnv, jbyteArray, jclass, jint, jvalue};

struct Java {
    vm: *mut sys::JavaVM,
    /// A global reference to the `Platform` class.
    class: jclass,
}
// SAFETY: JNI allows every thread to use the JavaVM pointer and global references; both
// stay valid until the process ends (the reference is never deleted).
unsafe impl Send for Java {}
// SAFETY: as for Send.
unsafe impl Sync for Java {}
static JAVA: OnceLock<Java> = OnceLock::new();

/// A thread's JNI environment, for the time of one call.
#[derive(Debug, Clone, Copy)]
pub struct Env<'a>(*mut JNIEnv, PhantomData<&'a ()>);

/// Call a function of the JNI function table.
macro_rules! jni {
    ($env:expr, $name:ident $(, $arg:expr)*) => {
        // Every table has every function since JNI 1.6.
        ((**$env.0).$name.expect(stringify!($name)))($env.0 $(, $arg)*)
    };
}

/// A pending Java exception; its details are in the log.
#[derive(Debug)]
pub struct Exception;

/// Remember the Java side. Call it from a static native method of `Platform`.
///
/// # Safety
/// `env` and `class` are those the native method was called with.
pub unsafe fn init(env: *mut JNIEnv, class: jclass) {
    let env = Env(env, PhantomData);
    let mut vm = ptr::null_mut();
    // SAFETY: the caller vouches for `env` and `class`; `vm` is a valid place for the
    // result.
    let class = unsafe {
        if jni!(env, GetJavaVM, &mut vm) != sys::JNI_OK as jint {
            return;
        }
        jni!(env, NewGlobalRef, class)
    };
    if !class.is_null() {
        let _ = JAVA.set(Java { vm, class });
    }
}

/// Run `f` with this thread's environment, attaching the thread if it's not Java's.
/// `None` without a Java side.
pub fn with_env<T>(f: impl FnOnce(Env<'_>) -> T) -> Option<T> {
    let java = JAVA.get()?;
    let mut env: *mut JNIEnv = ptr::null_mut();
    // SAFETY: `java.vm` is the process's JavaVM. GetEnv writes the thread's environment
    // (or null) to `env`; AttachCurrentThread does too when it succeeds, and only a
    // thread that wasn't attached is, so only that one is detached below.
    let attached = unsafe {
        let vm = &**java.vm;
        let status = vm.GetEnv.expect("GetEnv")(
            java.vm,
            (&raw mut env).cast::<*mut c_void>(),
            sys::JNI_VERSION_1_6 as jint,
        );
        if status == sys::JNI_EDETACHED {
            let attach = vm.AttachCurrentThread.expect("AttachCurrentThread");
            if attach(java.vm, &mut env, ptr::null_mut()) != sys::JNI_OK as jint {
                return None;
            }
        }
        status == sys::JNI_EDETACHED
    };
    let jenv = Env(env, PhantomData);
    // SAFETY: `env` is this thread's, attached above or before. The frame is popped on
    // the same thread, and `f` can't keep the `Env` or anything got from it.
    let result = unsafe {
        if env.is_null() {
            None
        } else if jni!(jenv, PushLocalFrame, 16) != 0 {
            jni!(jenv, ExceptionClear); // out of memory
            None
        } else {
            let result = f(jenv);
            jni!(jenv, PopLocalFrame, ptr::null_mut());
            Some(result)
        }
    };
    if attached {
        // SAFETY: this function attached the thread, and no reference is left.
        unsafe {
            (**java.vm)
                .DetachCurrentThread
                .expect("DetachCurrentThread")(java.vm)
        };
    }
    result
}

impl Env<'_> {
    /// Use the environment a native method was called with.
    ///
    /// # Safety
    /// `env` is that environment, and the `Env` isn't kept after the method returns.
    pub unsafe fn from_native(env: *mut JNIEnv) -> Self {
        Self(env, PhantomData)
    }

    /// An exception that is pending, logged and cleared.
    fn check(self) -> Result<(), Exception> {
        // SAFETY: allowed with an exception pending, which is what they are for.
        unsafe {
            if jni!(self, ExceptionCheck) == 0 {
                return Ok(());
            }
            jni!(self, ExceptionDescribe);
            jni!(self, ExceptionClear);
        }
        Err(Exception)
    }

    /// The bytes of a `byte[]`; empty for null.
    ///
    /// # Safety
    /// `array` is null or a reference to a `byte[]`, valid in this thread.
    pub unsafe fn bytes(self, array: jbyteArray) -> Vec<u8> {
        if array.is_null() {
            return Vec::new();
        }
        // SAFETY: the caller vouches for `array`. The region copied is the whole array,
        // and `bytes` has room for it.
        unsafe {
            let len = jni!(self, GetArrayLength, array);
            let mut bytes = vec![0u8; usize::try_from(len).unwrap_or(0)];
            jni!(
                self,
                GetByteArrayRegion,
                array,
                0,
                len,
                bytes.as_mut_ptr().cast()
            );
            bytes
        }
    }

    /// A new `byte[]`, as an argument.
    pub fn new_bytes(self, bytes: &[u8]) -> Result<jvalue, Exception> {
        let len = jint::try_from(bytes.len()).map_err(|_| Exception)?;
        // SAFETY: the region copied is the whole of the new array, as long as `bytes`.
        unsafe {
            let array = jni!(self, NewByteArray, len);
            self.check()?;
            jni!(
                self,
                SetByteArrayRegion,
                array,
                0,
                len,
                bytes.as_ptr().cast()
            );
            Ok(jvalue { l: array })
        }
    }

    /// The static method `name` of `Platform`.
    fn method(self, name: &CStr, signature: &CStr) -> Result<(jclass, sys::jmethodID), Exception> {
        let class = JAVA.get().ok_or(Exception)?.class;
        // SAFETY: `class` is a global reference to a class; the strings end with a NUL.
        let id = unsafe {
            jni!(
                self,
                GetStaticMethodID,
                class,
                name.as_ptr(),
                signature.as_ptr()
            )
        };
        self.check()?;
        Ok((class, id))
    }

    /// Call `Platform.name(args)`, which returns an `int`.
    ///
    /// # Safety
    /// `signature` ends in `)I`, and `args` are the arguments it names.
    pub unsafe fn call_int(
        self,
        name: &CStr,
        signature: &CStr,
        args: &[jvalue],
    ) -> Result<jint, Exception> {
        let (class, id) = self.method(name, signature)?;
        // SAFETY: the method exists with this signature, and the caller vouches for the
        // arguments and the result's type.
        let r = unsafe { jni!(self, CallStaticIntMethodA, class, id, args.as_ptr()) };
        self.check().map(|()| r)
    }

    /// Call `Platform.name(args)`, which returns nothing.
    ///
    /// # Safety
    /// `signature` ends in `)V`, and `args` are the arguments it names.
    pub unsafe fn call(
        self,
        name: &CStr,
        signature: &CStr,
        args: &[jvalue],
    ) -> Result<(), Exception> {
        let (class, id) = self.method(name, signature)?;
        // SAFETY: as in `call_int`.
        unsafe { jni!(self, CallStaticVoidMethodA, class, id, args.as_ptr()) };
        self.check()
    }

    /// Call `Platform.name(args)`, which returns a `byte[]` or null.
    ///
    /// # Safety
    /// `signature` ends in `)[B`, and `args` are the arguments it names.
    pub unsafe fn call_bytes(
        self,
        name: &CStr,
        signature: &CStr,
        args: &[jvalue],
    ) -> Result<Option<Vec<u8>>, Exception> {
        let (class, id) = self.method(name, signature)?;
        // SAFETY: as in `call_int`; the result is a `byte[]` or null, and is read before
        // the local frame it belongs to ends.
        unsafe {
            let r = jni!(self, CallStaticObjectMethodA, class, id, args.as_ptr());
            self.check()?;
            Ok((!r.is_null()).then(|| self.bytes(r)))
        }
    }
}

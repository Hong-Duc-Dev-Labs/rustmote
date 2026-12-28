//! Android Keystore-backed [`SecretStore`] implementation: Rust calls back into
//! the Kotlin `AndroidSecretStore` object (AES-GCM key in AndroidKeyStore +
//! SharedPreferences) so the `iroh::SecretKey` and paired ACL never touch
//! plaintext disk.

use std::sync::Arc;

use jni::JavaVM;
use jni::errors::Error as JniError;
use jni::objects::{GlobalRef, JByteArray, JValue};
use rustmote_transport::{SecretStore, TransportError};

pub const ACL_SECRET_NAME: &str = "rustmote/acl";

/// Local-reference frame capacity for one JNI secret-store call. Tokio worker
/// threads stay permanently attached, so every call must free its local refs.
const LOCAL_FRAME_CAPACITY: i32 = 16;

/// Wraps a Kotlin object exposing:
/// `load(name: String): ByteArray?`, `store(name: String, value: ByteArray)`,
/// `delete(name: String)`.
pub struct JniSecretStore {
    vm: Arc<JavaVM>,
    target: GlobalRef,
}

impl std::fmt::Debug for JniSecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JniSecretStore")
    }
}

impl JniSecretStore {
    pub fn new(vm: Arc<JavaVM>, target: GlobalRef) -> Self {
        Self { vm, target }
    }
}

fn jni_err(context: &str, err: impl std::fmt::Display) -> TransportError {
    TransportError::SecretStore(format!("{context}: {err}"))
}

/// Error type for the `with_local_frame` closure: `jni::JNIEnv::with_local_frame`
/// requires `E: From<jni::errors::Error>`, which the foreign `TransportError`
/// cannot implement.
enum FrameError {
    Jni(JniError),
    Store(TransportError),
}

impl From<JniError> for FrameError {
    fn from(err: JniError) -> Self {
        Self::Jni(err)
    }
}

impl From<TransportError> for FrameError {
    fn from(err: TransportError) -> Self {
        Self::Store(err)
    }
}

impl From<FrameError> for TransportError {
    fn from(err: FrameError) -> Self {
        match err {
            FrameError::Jni(err) => jni_err("keystore call", err),
            FrameError::Store(err) => err,
        }
    }
}

/// Inspect a JNI result: `jni 0.21` returns `Err(JavaException)` *without*
/// clearing the pending exception, and leaving it pending would abort the next
/// JNI call on this permanently attached Tokio worker thread.
fn checked<T>(
    env: &mut jni::JNIEnv<'_>,
    result: jni::errors::Result<T>,
    context: &str,
) -> Result<T, TransportError> {
    match result {
        Ok(value) => Ok(value),
        Err(JniError::JavaException) => {
            let _ = env.exception_clear();
            Err(TransportError::SecretStore(format!(
                "{context}: java exception"
            )))
        }
        Err(err) => {
            let _ = env.exception_clear();
            Err(jni_err(context, err))
        }
    }
}

impl SecretStore for JniSecretStore {
    fn load(&self, name: &str) -> Result<Option<Vec<u8>>, TransportError> {
        let mut env = self
            .vm
            .attach_current_thread()
            .map_err(|e| jni_err("attach", e))?;
        let target = &self.target;
        env.with_local_frame(LOCAL_FRAME_CAPACITY, |env| {
            let jname = checked(env, env.new_string(name), "new_string")?;
            let call = env.call_method(
                target.as_obj(),
                "load",
                "(Ljava/lang/String;)[B",
                &[JValue::Object(&jname)],
            );
            let result = checked(env, call, "load call")?;
            let obj = result.l().map_err(|e| jni_err("load result", e))?;
            if obj.is_null() {
                return Ok(None);
            }
            let arr = JByteArray::from(obj);
            let bytes = checked(env, env.convert_byte_array(&arr), "convert_byte_array")?;
            Ok::<_, FrameError>(Some(bytes))
        })
        .map_err(TransportError::from)
    }

    fn store(&self, name: &str, secret: &[u8]) -> Result<(), TransportError> {
        let mut env = self
            .vm
            .attach_current_thread()
            .map_err(|e| jni_err("attach", e))?;
        let target = &self.target;
        env.with_local_frame(LOCAL_FRAME_CAPACITY, |env| {
            let jname = checked(env, env.new_string(name), "new_string")?;
            let jvalue = checked(
                env,
                env.byte_array_from_slice(secret),
                "byte_array_from_slice",
            )?;
            let call = env.call_method(
                target.as_obj(),
                "store",
                "(Ljava/lang/String;[B)V",
                &[JValue::Object(&jname), JValue::Object(&jvalue)],
            );
            checked(env, call, "store call")?;
            Ok::<_, FrameError>(())
        })
        .map_err(TransportError::from)
    }

    fn delete(&self, name: &str) -> Result<(), TransportError> {
        let mut env = self
            .vm
            .attach_current_thread()
            .map_err(|e| jni_err("attach", e))?;
        let target = &self.target;
        env.with_local_frame(LOCAL_FRAME_CAPACITY, |env| {
            let jname = checked(env, env.new_string(name), "new_string")?;
            let call = env.call_method(
                target.as_obj(),
                "delete",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&jname)],
            );
            checked(env, call, "delete call")?;
            Ok::<_, FrameError>(())
        })
        .map_err(TransportError::from)
    }
}

//! Android Keystore-backed [`SecretStore`] implementation: Rust calls back into
//! the Kotlin `AndroidSecretStore` object (AES-GCM key in AndroidKeyStore +
//! SharedPreferences) so the `iroh::SecretKey` and paired ACL never touch
//! plaintext disk.

use std::sync::Arc;

use jni::JavaVM;
use jni::objects::{GlobalRef, JByteArray, JValue};
use rustmote_transport::{SecretStore, TransportError};

pub const ACL_SECRET_NAME: &str = "rustmote/acl";

/// Wraps a Kotlin object exposing:
/// `load(name: String): ByteArray?`, `store(name: String, value: ByteArray)`,
/// `delete(name: String)`.
pub struct JniSecretStore {
    vm: JavaVM,
    target: GlobalRef,
}

impl std::fmt::Debug for JniSecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JniSecretStore")
    }
}

impl JniSecretStore {
    pub fn new(vm: JavaVM, target: GlobalRef) -> Self {
        Self { vm, target }
    }
}

fn jni_err(context: &str, err: impl std::fmt::Display) -> TransportError {
    TransportError::SecretStore(format!("{context}: {err}"))
}

impl SecretStore for JniSecretStore {
    fn load(&self, name: &str) -> Result<Option<Vec<u8>>, TransportError> {
        let mut env = self
            .vm
            .attach_current_thread()
            .map_err(|e| jni_err("attach", e))?;
        let jname = env
            .new_string(name)
            .map_err(|e| jni_err("new_string", e))?;
        let result = env
            .call_method(
                self.target.as_obj(),
                "load",
                "(Ljava/lang/String;)[B",
                &[JValue::Object(&jname)],
            )
            .map_err(|e| jni_err("load call", e))?;
        if env
            .exception_check()
            .map_err(|e| jni_err("exception_check", e))?
        {
            let _ = env.exception_clear();
            return Err(TransportError::SecretStore("keystore load threw".into()));
        }
        let obj = result.l().map_err(|e| jni_err("load result", e))?;
        if obj.is_null() {
            return Ok(None);
        }
        let arr: JByteArray = JByteArray::from(obj);
        let bytes = env
            .convert_byte_array(&arr)
            .map_err(|e| jni_err("convert_byte_array", e))?;
        Ok(Some(bytes))
    }

    fn store(&self, name: &str, secret: &[u8]) -> Result<(), TransportError> {
        let mut env = self
            .vm
            .attach_current_thread()
            .map_err(|e| jni_err("attach", e))?;
        let jname = env
            .new_string(name)
            .map_err(|e| jni_err("new_string", e))?;
        let jvalue = env
            .byte_array_from_slice(secret)
            .map_err(|e| jni_err("byte_array_from_slice", e))?;
        env.call_method(
            self.target.as_obj(),
            "store",
            "(Ljava/lang/String;[B)V",
            &[JValue::Object(&jname), JValue::Object(&jvalue)],
        )
        .map_err(|e| jni_err("store call", e))?;
        if env
            .exception_check()
            .map_err(|e| jni_err("exception_check", e))?
        {
            let _ = env.exception_clear();
            return Err(TransportError::SecretStore("keystore store threw".into()));
        }
        Ok(())
    }

    fn delete(&self, name: &str) -> Result<(), TransportError> {
        let mut env = self
            .vm
            .attach_current_thread()
            .map_err(|e| jni_err("attach", e))?;
        let jname = env
            .new_string(name)
            .map_err(|e| jni_err("new_string", e))?;
        env.call_method(
            self.target.as_obj(),
            "delete",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&jname)],
        )
        .map_err(|e| jni_err("delete call", e))?;
        if env
            .exception_check()
            .map_err(|e| jni_err("exception_check", e))?
        {
            let _ = env.exception_clear();
            return Err(TransportError::SecretStore("keystore delete threw".into()));
        }
        Ok(())
    }
}

/// Compile-time helper: tests use `rustmote_transport::MemorySecretStore`
/// (the Android Keystore implementation is exercised on-device via JNI).
pub fn memory_store() -> Arc<dyn SecretStore> {
    Arc::new(rustmote_transport::MemorySecretStore::new())
}

//! Host-JVM regression tests for `JniSecretStore`.
//!
//! Runs against a real HotSpot JVM (`-Xcheck:jni`) with a tiny compiled Java
//! collaborator so the pending-exception clearing and local-frame scoping in
//! `keystore.rs` are exercised through the real JNI boundary. Skips cleanly
//! when no JDK is available on the test machine.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::process::Command;

use jni::objects::{GlobalRef, JObject};
use jni::{InitArgsBuilder, JNIVersion, JavaVM};
use rustmote_android::keystore::JniSecretStore;
use rustmote_transport::SecretStore;

const JAVA_SOURCE: &str = r#"
public class TestSecretStore {
    public byte[] load(String name) {
        if ("throw".equals(name)) throw new IllegalStateException("boom-load");
        if ("missing".equals(name)) return null;
        if ("value".equals(name)) return new byte[]{1, 2, 3};
        return null;
    }
    public void store(String name, byte[] value) {
        if ("throw".equals(name)) throw new IllegalStateException("boom-store");
    }
    public void delete(String name) {
        if ("throw".equals(name)) throw new IllegalStateException("boom-delete");
    }
}
"#;

fn java_home() -> Option<PathBuf> {
    let home = std::env::var_os("JAVA_HOME")?;
    let home = PathBuf::from(home);
    if !home.join("bin").is_dir() {
        return None;
    }
    Some(home)
}

fn javac_path(home: &Path) -> Option<PathBuf> {
    for name in ["javac.exe", "javac"] {
        let candidate = home.join("bin").join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn compile_fixture(dir: &Path) -> bool {
    let Some(home) = java_home() else {
        return false;
    };
    let Some(javac) = javac_path(&home) else {
        return false;
    };
    let source = dir.join("TestSecretStore.java");
    if std::fs::write(&source, JAVA_SOURCE).is_err() {
        return false;
    }
    Command::new(javac)
        .arg("-d")
        .arg(dir)
        .arg(&source)
        .status()
        .is_ok_and(|status| status.success())
}

#[test]
fn jni_secret_store_clears_exceptions_and_scopes_local_refs() {
    let dir = std::env::temp_dir().join(format!("rustmote-jni-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    if std::fs::create_dir_all(&dir).is_err() || !compile_fixture(&dir) {
        eprintln!("skipping JniSecretStore JNI test: no JDK/javac available");
        return;
    }

    let args = InitArgsBuilder::new()
        .version(JNIVersion::V8)
        .option("-Xcheck:jni")
        .option(format!("-Djava.class.path={}", dir.display()))
        .build()
        .expect("JVM init args");
    let vm = match JavaVM::new(args) {
        Ok(vm) => Arc::new(vm),
        Err(err) => {
            eprintln!("skipping JniSecretStore JNI test: cannot start JVM: {err}");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
    };

    let target: GlobalRef = {
        let mut env = vm.attach_current_thread().expect("attach");
        let class = env.find_class("TestSecretStore").expect("find fixture class");
        let instance = env
            .new_object(&class, "()V", &[])
            .expect("instantiate fixture");
        env.new_global_ref(&instance).expect("global ref")
    };
    let store = JniSecretStore::new(vm.clone(), target);

    // Happy path and "missing" semantics.
    assert_eq!(store.load("missing").expect("missing"), None);
    assert_eq!(
        store.load("value").expect("value"),
        Some(vec![1, 2, 3])
    );
    store.store("entry", &[9, 8, 7]).expect("store succeeds");
    store.delete("entry").expect("delete succeeds");

    // Every throwing method must return Err *and* leave no pending Java
    // exception on the permanently attached worker thread.
    assert!(store.load("throw").is_err());
    assert_no_pending_exception(&vm);
    assert_eq!(
        store.load("value").expect("usable after load throw"),
        Some(vec![1, 2, 3])
    );
    assert!(store.store("throw", &[1]).is_err());
    assert_no_pending_exception(&vm);
    assert!(store.delete("throw").is_err());
    assert_no_pending_exception(&vm);
    store.store("entry", &[1, 2]).expect("usable after delete throw");
    store.delete("entry").expect("delete after recovery");

    // LocalFrame scoping: 3000 JNI calls inside a tiny outer local frame must
    // not accumulate local refs on the attached thread.
    {
        let env = vm.attach_current_thread().expect("attach");
        env.push_local_frame(8).expect("push tiny frame");
        for i in 0..3000u32 {
            assert_eq!(
                store.load("value").expect("repeated load"),
                Some(vec![1, 2, 3])
            );
            store.store("loop", &[i as u8]).expect("repeated store");
            store.delete("loop").expect("repeated delete");
        }
        assert!(
            !env.exception_check().expect("exception check"),
            "no exception pending after repeated calls"
        );
        // SAFETY: pops only the test's own local frame.
        unsafe {
            env.pop_local_frame(&JObject::null())
                .expect("pop tiny frame");
        }
    }
    assert_no_pending_exception(&vm);

    let _ = std::fs::remove_dir_all(&dir);
}

fn assert_no_pending_exception(vm: &JavaVM) {
    let env = vm.attach_current_thread().expect("attach for exception check");
    assert!(
        !env.exception_check().expect("exception check"),
        "JNI pending exception was not cleared"
    );
}

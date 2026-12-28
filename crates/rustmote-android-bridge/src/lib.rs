//! `rustmote-android-bridge`: JNI bridge exposing the Rustmote protocol,
//! transport/media pipeline and Android Keystore-backed secret access to the
//! Kotlin `SurfaceView` app (Branch 2 architecture).

pub mod keystore;
pub mod events;
pub mod sps;
pub mod bridge;
mod jni_api;

//! JNI entrypoints for `dev.rustmote.bridge.RustmoteNative` (Kotlin object with
//! `@JvmStatic external fun` declarations). Every function catches panics at
//! the FFI boundary and reports errors via `nativeGetLastError`.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::{Arc, Mutex};

use jni::JNIEnv;
use jni::objects::{JByteBuffer, JClass, JLongArray, JObject, JString};
use jni::sys::{jfloat, jint, jlong, jstring};
use rustmote_proto as proto;
use rustmote_transport::SecretStore;

use crate::bridge::AppBridge;
use crate::events::decode_input_events;
use crate::keystore::JniSecretStore;

static BRIDGE: Mutex<Option<Arc<AppBridge>>> = Mutex::new(None);
static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

fn set_last_error(message: &str) {
    if let Ok(mut guard) = LAST_ERROR.lock() {
        *guard = message.to_string();
    }
}

fn get_bridge() -> Result<Arc<AppBridge>, String> {
    let guard = BRIDGE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .as_ref()
        .cloned()
        .ok_or_else(|| "bridge not initialized".to_string())
}

fn jstr(env: &mut JNIEnv, value: &JString) -> Result<String, String> {
    if value.is_null() {
        return Ok(String::new());
    }
    env.get_string(value)
        .map(String::from)
        .map_err(|e| format!("read java string: {e}"))
}

fn direct_buffer_range(
    env: &JNIEnv,
    buffer: &JByteBuffer,
    offset: jint,
    length: jint,
) -> Result<(*mut u8, usize), String> {
    if offset < 0 || length < 0 {
        return Err("negative buffer offset/length".to_string());
    }
    let ptr = env
        .get_direct_buffer_address(buffer)
        .map_err(|e| format!("direct buffer address: {e}"))?;
    let capacity = env
        .get_direct_buffer_capacity(buffer)
        .map_err(|e| format!("direct buffer capacity: {e}"))?;
    let start = offset as usize;
    let len = length as usize;
    let end = start
        .checked_add(len)
        .ok_or_else(|| "buffer range overflow".to_string())?;
    if end > capacity {
        return Err(format!(
            "buffer range {start}..{end} exceeds capacity {capacity}"
        ));
    }
    // SAFETY: bounds checked against the direct buffer capacity.
    Ok((unsafe { ptr.add(start) }, len))
}

macro_rules! jni_try {
    ($default:expr, $body:expr) => {{
        let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<_, String> { $body }));
        match outcome {
            Ok(Ok(value)) => value,
            Ok(Err(err)) => {
                set_last_error(&err);
                $default
            }
            Err(payload) => {
                let message = if let Some(text) = payload.downcast_ref::<&str>() {
                    (*text).to_string()
                } else if let Some(text) = payload.downcast_ref::<String>() {
                    text.clone()
                } else {
                    "unknown panic payload".to_string()
                };
                set_last_error(&format!("panic at JNI boundary: {message}"));
                $default
            }
        }
    }};
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeInit(
    mut env: JNIEnv,
    _class: JClass,
    device_name: JString,
    secret_store: JObject,
) -> jint {
    jni_try!(-1, {
        let device_name = jstr(&mut env, &device_name)?;
        let vm = env
            .get_java_vm()
            .map_err(|e| format!("java vm: {e}"))?;
        let global = env
            .new_global_ref(&secret_store)
            .map_err(|e| format!("global secret store ref: {e}"))?;
        let store: Arc<dyn SecretStore> = Arc::new(JniSecretStore::new(Arc::new(vm), global));
        let bridge = AppBridge::new(device_name, store)?;
        let previous = {
            let mut guard = BRIDGE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.replace(Arc::new(bridge))
        };
        if let Some(previous) = previous {
            previous.disconnect();
            previous.stop_host();
            drop(previous);
        }
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeGetLastError(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    jni_try!(ptr::null_mut(), {
        let message = LAST_ERROR
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        let value = env
            .new_string(message)
            .map_err(|e| format!("new_string: {e}"))?;
        Ok(value.into_raw())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeGetEndpointId(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    jni_try!(ptr::null_mut(), {
        let id = get_bridge().map(|b| b.endpoint_id()).unwrap_or_default();
        let value = env
            .new_string(id)
            .map_err(|e| format!("new_string: {e}"))?;
        Ok(value.into_raw())
    })
}

// The upper bits identify the session. A late permission callback or PCM
// worker cannot enable the microphone on a replacement connection.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeAudioState(
    _env: JNIEnv, _class: JClass,
) -> jlong {
    jni_try!(0, {
        Ok(get_bridge()?.shared().current_audio().map_or(0, |a| {
            ((a.id() << 8) | u64::from(a.flags())) as jlong
        }))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSetAudio(
    _env: JNIEnv, _class: JClass, session: jlong, microphone: jint, enabled: jint,
) -> jint {
    jni_try!(-1, {
        let Some(audio) = get_bridge()?.shared().audio_for(session as u64) else { return Ok(-1) };
        let applied = if microphone == 1 { audio.set_mic(enabled != 0) } else { audio.set_speaker(enabled != 0) };
        Ok(if applied { 0 } else { -1 })
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativePushAudioPcm(
    env: JNIEnv, _class: JClass, session: jlong, channel: jint, buffer: JByteBuffer, restart: jint,
) -> jint {
    jni_try!(-1, {
        let Some(audio) = get_bridge()?.shared().audio_for(session as u64) else { return Ok(-1) };
        let channel = match channel {
            0 => proto::AudioChannel::System,
            1 => proto::AudioChannel::Mic,
            _ => return Ok(-1),
        };
        let bytes = rustmote_media::audio_codec::FRAME_SAMPLES * usize::from(channel.channels()) * 2;
        let (ptr, len) = direct_buffer_range(&env, &buffer, 0, bytes as jint)?;
        // SAFETY: checked capacity, owned by the calling capture thread for this call only.
        let raw = unsafe { std::slice::from_raw_parts(ptr, len) };
        let pcm = bytemuck::try_cast_slice(raw).map_err(|_| "unaligned PCM".to_string())?;
        if restart != 0 { audio.restart_capture(channel); }
        Ok(i32::from(audio.capture(channel, pcm)))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativePullAudioPcm(
    env: JNIEnv, _class: JClass, session: jlong, buffer: JByteBuffer,
) -> jint {
    jni_try!(-1, {
        let Some(audio) = get_bridge()?.shared().audio_for(session as u64) else { return Ok(-1) };
        let bytes = rustmote_media::audio_codec::STEREO_SAMPLES * 2;
        let (ptr, len) = direct_buffer_range(&env, &buffer, 0, bytes as jint)?;
        // SAFETY: the private playback buffer is writable and not shared with other threads.
        let raw = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
        let pcm = bytemuck::try_cast_slice_mut::<u8, i16>(raw).map_err(|_| "unaligned PCM".to_string())?;
        audio.render(pcm.try_into().map_err(|_| "invalid PCM length".to_string())?);
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSetDownloadDir(
    mut env: JNIEnv, _class: JClass, dir: JString,
) -> jint {
    jni_try!(-1, {
        let path = jstr(&mut env, &dir)?;
        if path.is_empty() {
            return Ok(-1);
        }
        get_bridge()?.shared().set_download_dir(path);
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeTransfers(
    env: JNIEnv, _class: JClass,
) -> jstring {
    jni_try!(ptr::null_mut(), {
        Ok(env
            .new_string(get_bridge()?.shared().transfers_snapshot())
            .map_err(|e| e.to_string())?
            .into_raw())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeTransferDecide(
    _env: JNIEnv, _class: JClass, id: jlong, accept: jint,
) -> jint {
    jni_try!(-1, {
        let applied = get_bridge()?.shared().transfer_decide(id as u64, accept != 0);
        Ok(if applied { 0 } else { -1 })
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeTransferCancel(
    _env: JNIEnv, _class: JClass, id: jlong,
) -> jint {
    jni_try!(-1, {
        let applied = get_bridge()?.shared().transfer_cancel(id as u64);
        Ok(if applied { 0 } else { -1 })
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSendFile(
    mut env: JNIEnv, _class: JClass, path: JString,
) -> jlong {
    jni_try!(-1, {
        let path = jstr(&mut env, &path)?;
        if path.is_empty() {
            return Ok(-1);
        }
        Ok(get_bridge()?.shared().send_file_path(std::path::Path::new(&path))? as jlong)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSendFileDescriptor(
    mut env: JNIEnv, _class: JClass, fd: jint, name: JString,
) -> jlong {
    jni_try!(-1, {
        let name = jstr(&mut env, &name)?;
        Ok(get_bridge()?.shared().send_file_descriptor(fd, &name)? as jlong)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeListPeers(
    env: JNIEnv, _class: JClass,
) -> jstring {
    jni_try!(ptr::null_mut(), {
        Ok(env.new_string(get_bridge()?.list_peers()).map_err(|e| e.to_string())?.into_raw())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSetPeerPermissions(
    mut env: JNIEnv, _class: JClass, peer: JString, permissions: jint,
) -> jint {
    jni_try!(-1, {
        let bits = u8::try_from(permissions).map_err(|_| "invalid permissions".to_owned())?;
        get_bridge()?.set_peer_permissions(&jstr(&mut env, &peer)?, bits)?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeRelaySetting(
    env: JNIEnv, _class: JClass,
) -> jstring {
    jni_try!(ptr::null_mut(), {
        Ok(env.new_string(get_bridge()?.relay_setting()).map_err(|e| e.to_string())?.into_raw())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeRebindEndpoint(
    mut env: JNIEnv, _class: JClass, setting: JString,
) -> jint {
    jni_try!(-1, {
        get_bridge()?.rebind_endpoint(&jstr(&mut env, &setting)?)?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeStartHost(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    jni_try!(-1, {
        get_bridge()?.start_host()?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeStopHost(
    _env: JNIEnv,
    _class: JClass,
) {
    jni_try!((), {
        if let Ok(bridge) = get_bridge() {
            bridge.stop_host();
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeOpenPairingWindow(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    jni_try!(-1, {
        get_bridge()?.open_pairing_window()?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeClosePairingWindow(
    _env: JNIEnv,
    _class: JClass,
) {
    jni_try!((), {
        if let Ok(bridge) = get_bridge() {
            bridge.close_pairing_window();
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeApprovePairing(
    _env: JNIEnv,
    _class: JClass,
    request_id: jlong,
    permissions: jint,
) -> jint {
    jni_try!(-1, {
        let bridge = get_bridge()?;
        let bits = u8::try_from(permissions.clamp(0, 255)).unwrap_or(0);
        if bridge.approve_pairing(request_id as u64, bits) {
            Ok(0)
        } else {
            Err("pairing request not found".to_string())
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeStartPairingPin(
    mut env: JNIEnv,
    _class: JClass,
    host_endpoint_id: JString,
    pin: JString,
    device_name: JString,
) -> jint {
    jni_try!(-1, {
        let host_id = jstr(&mut env, &host_endpoint_id)?;
        let pin = jstr(&mut env, &pin)?;
        let device_name = jstr(&mut env, &device_name)?;
        get_bridge()?.start_pairing_pin(&host_id, &pin, &device_name)?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeStartPairingQr(
    mut env: JNIEnv,
    _class: JClass,
    qr_json: JString,
    device_name: JString,
) -> jint {
    jni_try!(-1, {
        let qr = jstr(&mut env, &qr_json)?;
        let device_name = jstr(&mut env, &device_name)?;
        get_bridge()?.start_pairing_qr(&qr, &device_name)?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeConnect(
    mut env: JNIEnv,
    _class: JClass,
    peer_endpoint_id: JString,
    device_name: JString,
) -> jint {
    jni_try!(-1, {
        let peer_id = jstr(&mut env, &peer_endpoint_id)?;
        let device_name = jstr(&mut env, &device_name)?;
        get_bridge()?.connect(&peer_id, &device_name)?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeDisconnect(
    _env: JNIEnv,
    _class: JClass,
) {
    jni_try!((), {
        if let Ok(bridge) = get_bridge() {
            bridge.disconnect();
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeDisconnectGracefully(
    _env: JNIEnv,
    _class: JClass,
) {
    jni_try!((), {
        if let Ok(bridge) = get_bridge() {
            bridge.disconnect_gracefully();
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeRevokePeer(
    mut env: JNIEnv,
    _class: JClass,
    endpoint_id: JString,
) -> jint {
    jni_try!(-1, {
        let endpoint_id = jstr(&mut env, &endpoint_id)?;
        get_bridge()?.revoke_peer(&endpoint_id)?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativePollEvents(
    env: JNIEnv,
    _class: JClass,
    buffer: JByteBuffer,
    max_bytes: jint,
) -> jint {
    jni_try!(0, {
        let bridge = get_bridge()?;
        let ptr = env
            .get_direct_buffer_address(&buffer)
            .map_err(|e| format!("poll buffer address: {e}"))?;
        let capacity = env
            .get_direct_buffer_capacity(&buffer)
            .map_err(|e| format!("poll buffer capacity: {e}"))?;
        let len = (max_bytes.max(0) as usize).min(capacity);
        if len == 0 {
            return Ok(0);
        }
        // SAFETY: direct buffer is owned by the caller and capacity-bounded.
        let slice = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
        let written = bridge.shared().events.drain_into(slice);
        Ok(written as jint)
    })
}

/// Copies the pending reassembled viewer frame directly into the caller-owned
/// direct `ByteBuffer` while holding the frame lock, then consumes the slot.
///
/// Returns `1` when a frame was copied (meta filled; `meta[5]` = byte length),
/// `0` when no frame is pending, and `-2` when the buffer is too small
/// (`meta[5]` = required size; the frame stays pending for a retry).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativePollVideoFrame(
    env: JNIEnv,
    _class: JClass,
    meta: JLongArray,
    buffer: JByteBuffer,
) -> jint {
    jni_try!(-1, {
        let bridge = get_bridge()?;
        let ptr = env
            .get_direct_buffer_address(&buffer)
            .map_err(|e| format!("frame buffer address: {e}"))?;
        let capacity = env
            .get_direct_buffer_capacity(&buffer)
            .map_err(|e| format!("frame buffer capacity: {e}"))?;
        // SAFETY: the direct buffer is owned by the caller for this call.
        let out = unsafe { std::slice::from_raw_parts_mut(ptr, capacity) };
        match bridge.shared().copy_pending_frame(out) {
            Ok(Some((frame, len))) => {
                let values: [jlong; 6] = [
                    i64::from(frame.monitor_id),
                    i64::from(frame.stream_gen),
                    i64::from(frame.frame_id),
                    i64::from(frame.flags),
                    frame.capture_ts_us as i64,
                    len as i64,
                ];
                env.set_long_array_region(&meta, 0, &values)
                    .map_err(|e| format!("write meta array: {e}"))?;
                Ok(1)
            }
            Ok(None) => Ok(0),
            Err(required) => {
                let values: [jlong; 6] = [0, 0, 0, 0, 0, required as i64];
                env.set_long_array_region(&meta, 0, &values)
                    .map_err(|e| format!("write meta array: {e}"))?;
                Ok(-2)
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSendAccessUnit(
    env: JNIEnv,
    _class: JClass,
    session: jlong,
    buffer: JByteBuffer,
    offset: jint,
    length: jint,
    width: jint,
    height: jint,
    rotation_deg: jint,
    capture_ts_us: jlong,
    flags: jint,
) -> jint {
    jni_try!(-1, {
        let bridge = get_bridge()?;
        let (ptr, len) = direct_buffer_range(&env, &buffer, offset, length)?;
        // SAFETY: range validated against the direct buffer capacity.
        let data = unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
        bridge.send_access_unit(
            session as u64,
            data,
            width.max(2) as u32,
            height.max(2) as u32,
            u16::try_from(rotation_deg.clamp(0, 359)).unwrap_or(0),
            capture_ts_us as u64,
            (flags & 0xFF) as u8,
        )?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSendInputBatch(
    env: JNIEnv,
    _class: JClass,
    buffer: JByteBuffer,
    offset: jint,
    length: jint,
) -> jint {
    jni_try!(-1, {
        let bridge = get_bridge()?;
        let (ptr, len) = direct_buffer_range(&env, &buffer, offset, length)?;
        // SAFETY: range validated against the direct buffer capacity.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
        let events = decode_input_events(bytes).map_err(|e| format!("decode input batch: {e}"))?;
        if events.is_empty() {
            return Ok(0);
        }
        if bridge.send_input_events(events) {
            Ok(0)
        } else {
            Err("no active session".to_string())
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSendIme(
    mut env: JNIEnv,
    _class: JClass,
    op: jint,
    text: JString,
    arg: jint,
) -> jint {
    jni_try!(-1, {
        let bridge = get_bridge()?;
        let text = jstr(&mut env, &text)?;
        let ime = match op {
            0 => proto::ImeEvent::Preedit {
                text,
                cursor: arg.max(0) as u32,
            },
            1 => proto::ImeEvent::Commit { text },
            2 => proto::ImeEvent::DeleteBackward {
                count: arg.max(0) as u32,
            },
            3 => proto::ImeEvent::EditorAction(match arg {
                0 => proto::EditorAction::Enter,
                1 => proto::EditorAction::Tab,
                2 => proto::EditorAction::Done,
                3 => proto::EditorAction::Next,
                4 => proto::EditorAction::Search,
                _ => proto::EditorAction::Send,
            }),
            other => return Err(format!("unknown IME op {other}")),
        };
        if bridge.send_input_events(vec![proto::InputEvent::Ime(ime)]) {
            Ok(0)
        } else {
            Err("no active session".to_string())
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSendSelectMonitor(
    _env: JNIEnv,
    _class: JClass,
    monitor_id: jint,
    max_width: jint,
    max_height: jint,
    target_fps: jint,
) -> jint {
    jni_try!(-1, {
        let bridge = get_bridge()?;
        let sent = bridge.send_select_monitor(
            monitor_id.clamp(0, 255) as u8,
            max_width.clamp(1, 65_535) as u16,
            max_height.clamp(1, 65_535) as u16,
            target_fps.clamp(1, 240) as u16,
        );
        if sent { Ok(0) } else { Err("no active session".to_string()) }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSendBitrateHint(
    _env: JNIEnv,
    _class: JClass,
    monitor_id: jint,
    target_kbps: jint,
    rtt_us: jint,
    loss_ppm: jint,
) -> jint {
    jni_try!(-1, {
        let bridge = get_bridge()?;
        let sent = bridge.send_bitrate_hint(
            monitor_id.clamp(0, 255) as u8,
            u32::try_from(target_kbps).unwrap_or(0).clamp(1, 1_000_000),
            u32::try_from(rtt_us).unwrap_or(0).min(60_000_000),
            u32::try_from(loss_ppm).unwrap_or(0).min(1_000_000),
        );
        if sent { Ok(0) } else { Err("no active session".to_string()) }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSendPli(
    _env: JNIEnv,
    _class: JClass,
    monitor_id: jint,
    last_good_frame_id: jint,
) -> jint {
    jni_try!(-1, {
        let bridge = get_bridge()?;
        let sent = bridge.send_pli(
            monitor_id.clamp(0, 255) as u8,
            u32::try_from(last_good_frame_id).unwrap_or(0),
        );
        if sent { Ok(0) } else { Err("no active session".to_string()) }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSendClipboardText(
    mut env: JNIEnv,
    _class: JClass,
    text: JString,
) -> jint {
    jni_try!(-1, {
        let bridge = get_bridge()?;
        let text = jstr(&mut env, &text)?;
        if text.is_empty() {
            return Err("clipboard is empty".to_string());
        }
        bridge.send_clipboard_text(&text)?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeDisconnectHostSession(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    jni_try!(-1, {
        if get_bridge()?.disconnect_host_session() {
            Ok(0)
        } else {
            Err("no active host session".to_string())
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSendVirtualDisplayRequest(
    _env: JNIEnv,
    _class: JClass,
    width: jint,
    height: jint,
    refresh_mhz: jint,
    dpi_scale: jfloat,
    orientation: jint,
    position_x: jint,
    position_y: jint,
) -> jint {
    jni_try!(-1, {
        let bridge = get_bridge()?;
        let position_hint = if position_x == 0 && position_y == 0 {
            None
        } else {
            Some(proto::PositionHint {
                x: position_x,
                y: position_y,
            })
        };
        let dpi_scale = if dpi_scale.is_finite() {
            dpi_scale.clamp(0.5, 4.0)
        } else {
            1.0
        };
        let sent = bridge.send_virtual_display_request(
            width.clamp(2, 16_384) as u16,
            height.clamp(2, 16_384) as u16,
            refresh_mhz.clamp(1, 240_000) as u32,
            dpi_scale,
            orientation.clamp(0, 3) as u8,
            position_hint,
        );
        if sent { Ok(0) } else { Err("no active session".to_string()) }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeSendVirtualDisplayStop(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    jni_try!(-1, {
        let bridge = get_bridge()?;
        if bridge.send_virtual_display_stop() {
            Ok(0)
        } else {
            Err("no active session".to_string())
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeReportDisplay(
    _env: JNIEnv,
    _class: JClass,
    width: jint,
    height: jint,
    dpi_scale: jfloat,
    refresh_mhz: jint,
    rotation_deg: jint,
) {
    jni_try!((), {
        if let Ok(bridge) = get_bridge() {
            bridge.report_display(
                width.max(2) as u32,
                height.max(2) as u32,
                dpi_scale,
                refresh_mhz.max(1) as u32,
                u16::try_from(rotation_deg.clamp(0, 359)).unwrap_or(0),
            );
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rustmote_bridge_RustmoteNative_nativeHostCaptureStopped(
    _env: JNIEnv,
    _class: JClass,
    session: jlong,
) {
    jni_try!((), {
        if let Ok(bridge) = get_bridge() {
            bridge.host_capture_stopped(session as u64);
        }
        Ok(())
    })
}

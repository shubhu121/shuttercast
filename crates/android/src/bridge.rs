use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::OnceLock;

use jni::errors::{Result as JniResult, ThrowRuntimeExAndDefault};
use jni::objects::{JByteArray, JByteBuffer, JClass, JObject, JObjectArray, JString, JValue};
use jni::refs::Global;
use jni::{Env, EnvUnowned, JavaVM};

use crate::log_to_logcat;
use crate::phone::{self, StartConfig};
use shuttercast_core::control::AudioInputInfo;
use shuttercast_core::session::{CameraInfo, Facing, QualityProfile, VideoTarget};

static JVM: OnceLock<JavaVM> = OnceLock::new();
/// `FindClass` on a native thread attached by Tokio uses the system class loader
/// and cannot see app classes (`NoClassDefFoundError`). Cache a global reference
/// to `Commands` while `JNI_OnLoad` runs on the Java main thread, then use it on
/// every background-thread call.
static COMMANDS_CLASS: OnceLock<Global<JClass<'static>>> = OnceLock::new();

const COMMANDS_PATH: &str = "app/shuttercast/Commands";

fn commands_class() -> JniResult<&'static Global<JClass<'static>>> {
    COMMANDS_CLASS
        .get()
        .ok_or_else(|| jni::errors::Error::ClassNotFound {
            name: COMMANDS_PATH.to_string(),
        })
}

/// Idempotent JVM registration (called from both `JNI_OnLoad` and `android_main`).
pub fn set_jvm(vm: *mut jni::sys::JavaVM) {
    if vm.is_null() {
        log_to_logcat(tracing::Level::WARN, "set_jvm: null JavaVM pointer");
        return;
    }
    let _ = JVM.set(unsafe { JavaVM::from_raw(vm) });
    log_to_logcat(tracing::Level::INFO, "set_jvm: JavaVM registered");
}

/// Cache the `Commands` class using a thread that has the app class loader
/// (`JNI_OnLoad` on the Java main thread or `android_main` via android-activity).
/// Idempotent; safe to call from both entry points.
pub fn cache_commands_class() {
    if COMMANDS_CLASS.get().is_some() {
        return;
    }
    let Some(vm) = JVM.get() else {
        return;
    };
    let result = vm.attach_current_thread(|env| -> JniResult<()> {
        let class = env.find_class(jni::jni_str!("app/shuttercast/Commands"))?;
        let global = env.new_global_ref(class)?;
        let _ = COMMANDS_CLASS.set(global);
        Ok(())
    });
    match result {
        Ok(()) => log_to_logcat(tracing::Level::INFO, "cached Commands class global ref"),
        // Expected on the android_main thread (ART uses the system class loader
        // for FindClass from native threads); JNI_OnLoad retries on the Java
        // main thread where the app class loader is active.
        Err(err) => log_to_logcat(
            tracing::Level::WARN,
            &format!("cannot cache Commands class on this thread: {err}"),
        ),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn JNI_OnLoad(
    vm: *mut jni::sys::JavaVM,
    _reserved: *mut std::ffi::c_void,
) -> jni::sys::jint {
    set_jvm(vm);
    log_to_logcat(tracing::Level::INFO, "JNI_OnLoad: JavaVM registered");
    cache_commands_class();
    jni::sys::JNI_VERSION_1_6
}

fn text(env: &Env, value: &JString) -> JniResult<String> {
    Ok(value.mutf8_chars(env)?.into())
}

/// Clear a pending JNI exception so subsequent calls on the attached thread
/// cannot fail with a stale pending exception.
fn clear_exception(env: &Env) {
    if env.exception_check() {
        env.exception_describe();
        env.exception_clear();
    }
}

fn report_jni_failure(context: &str, err: &jni::errors::Error) {
    tracing::error!(%err, "{context}");
    log_to_logcat(
        tracing::Level::ERROR,
        &format!("jni_call_failed: {context}: {err}"),
    );
    phone::report_error("jni_call_failed", &format!("{context}: {err}"));
}

pub fn start_camera(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    camera_id: &str,
    quality: QualityProfile,
    audio_bitrate_kbps: u32,
) {
    log_to_logcat(
        tracing::Level::INFO,
        &format!(
            "bridge::start_camera entry: {width}x{height}@{fps} {bitrate_kbps}kbps camera={camera_id:?} quality={} audio={audio_bitrate_kbps}kbps",
            quality.as_str()
        ),
    );
    let Some(vm) = JVM.get() else {
        log_to_logcat(
            tracing::Level::ERROR,
            "bridge::start_camera: JavaVM is not available",
        );
        phone::report_error(
            "jni_unavailable",
            "JavaVM is not available to start the camera",
        );
        return;
    };
    let result = vm.attach_current_thread(|env| -> JniResult<()> {
        let id = env.new_string(camera_id)?;
        let quality = env.new_string(quality.as_str())?;
        let result = env.call_static_method(
            commands_class()?,
            jni::jni_str!("startCamera"),
            jni::jni_sig!("(IIIILjava/lang/String;Ljava/lang/String;I)V"),
            &[
                JValue::Int(width as i32),
                JValue::Int(height as i32),
                JValue::Int(fps as i32),
                JValue::Int(bitrate_kbps as i32),
                JValue::Object(&JObject::from(id)),
                JValue::Object(&JObject::from(quality)),
                JValue::Int(audio_bitrate_kbps as i32),
            ],
        );
        clear_exception(env);
        result?;
        Ok(())
    });
    if let Err(err) = result {
        report_jni_failure("cannot start the camera service", &err);
    } else {
        log_to_logcat(
            tracing::Level::INFO,
            "bridge::start_camera: Commands.startCamera returned",
        );
    }
}

pub fn stop_camera() {
    let Some(vm) = JVM.get() else {
        return;
    };
    let result = vm.attach_current_thread(|env| -> JniResult<()> {
        env.call_static_method(
            commands_class()?,
            jni::jni_str!("stopCamera"),
            jni::jni_sig!("()V"),
            &[],
        )?;
        Ok(())
    });
    if let Err(err) = result {
        tracing::warn!(%err, "cannot stop the camera service");
    }
}

pub fn request_keyframe() {
    let Some(vm) = JVM.get() else {
        return;
    };
    let result = vm.attach_current_thread(|env| -> JniResult<()> {
        env.call_static_method(
            commands_class()?,
            jni::jni_str!("requestKeyFrame"),
            jni::jni_sig!("()V"),
            &[],
        )?;
        Ok(())
    });
    if let Err(err) = result {
        tracing::warn!(%err, "cannot request a keyframe");
    }
}

pub fn set_bitrate(kbps: u32) {
    let Some(vm) = JVM.get() else {
        return;
    };
    let result = vm.attach_current_thread(|env| -> JniResult<()> {
        env.call_static_method(
            commands_class()?,
            jni::jni_str!("setBitrate"),
            jni::jni_sig!("(I)V"),
            &[JValue::Int(kbps as i32)],
        )?;
        Ok(())
    });
    if let Err(err) = result {
        tracing::warn!(%err, "cannot change the bitrate");
    }
}

pub fn set_torch(on: bool) {
    let Some(vm) = JVM.get() else {
        return;
    };
    let result = vm.attach_current_thread(|env| -> JniResult<()> {
        env.call_static_method(
            commands_class()?,
            jni::jni_str!("setTorch"),
            jni::jni_sig!("(Z)V"),
            &[JValue::Bool(on)],
        )?;
        Ok(())
    });
    if let Err(err) = result {
        tracing::warn!(%err, "cannot switch the torch");
    }
}

pub fn set_zoom(factor: f32) {
    let Some(vm) = JVM.get() else {
        return;
    };
    let result = vm.attach_current_thread(|env| -> JniResult<()> {
        env.call_static_method(
            commands_class()?,
            jni::jni_str!("setZoom"),
            jni::jni_sig!("(F)V"),
            &[JValue::Float(factor)],
        )?;
        Ok(())
    });
    if let Err(err) = result {
        tracing::warn!(%err, "cannot change the zoom");
    }
}

pub fn set_mirror(on: bool) {
    let Some(vm) = JVM.get() else {
        return;
    };
    let result = vm.attach_current_thread(|env| -> JniResult<()> {
        env.call_static_method(
            commands_class()?,
            jni::jni_str!("setMirror"),
            jni::jni_sig!("(Z)V"),
            &[JValue::Bool(on)],
        )?;
        Ok(())
    });
    if let Err(err) = result {
        tracing::warn!(%err, "cannot change the mirror setting");
    }
}

pub fn set_rotation(degrees: u16) {
    let Some(vm) = JVM.get() else {
        return;
    };
    let result = vm.attach_current_thread(|env| -> JniResult<()> {
        env.call_static_method(
            commands_class()?,
            jni::jni_str!("setRotation"),
            jni::jni_sig!("(I)V"),
            &[JValue::Int(i32::from(degrees))],
        )?;
        Ok(())
    });
    if let Err(err) = result {
        tracing::warn!(%err, "cannot change the rotation");
    }
}

pub fn set_audio_mute(muted: bool) {
    let Some(vm) = JVM.get() else {
        return;
    };
    let result = vm.attach_current_thread(|env| -> JniResult<()> {
        env.call_static_method(
            commands_class()?,
            jni::jni_str!("setAudioMute"),
            jni::jni_sig!("(Z)V"),
            &[JValue::Bool(muted)],
        )?;
        Ok(())
    });
    if let Err(err) = result {
        tracing::warn!(%err, "cannot change the audio mute state");
    }
}

pub fn set_audio_gain(gain: f32) {
    let Some(vm) = JVM.get() else {
        return;
    };
    let result = vm.attach_current_thread(|env| -> JniResult<()> {
        env.call_static_method(
            commands_class()?,
            jni::jni_str!("setAudioGain"),
            jni::jni_sig!("(F)V"),
            &[JValue::Float(gain)],
        )?;
        Ok(())
    });
    if let Err(err) = result {
        tracing::warn!(%err, "cannot change the audio gain");
    }
}

pub fn set_audio_input(input_id: &str) {
    let Some(vm) = JVM.get() else {
        return;
    };
    let result = vm.attach_current_thread(|env| -> JniResult<()> {
        let input_id = env.new_string(input_id)?;
        let result = env.call_static_method(
            commands_class()?,
            jni::jni_str!("setAudioInput"),
            jni::jni_sig!("(Ljava/lang/String;)V"),
            &[JValue::Object(&JObject::from(input_id))],
        );
        clear_exception(env);
        result?;
        Ok(())
    });
    if let Err(err) = result {
        tracing::warn!(%err, "cannot select the audio input");
    }
}

#[jni::jni_mangle("app.shuttercast.Native")]
pub fn start<'local>(
    mut unowned: EnvUnowned<'local>,
    _class: JObject<'local>,
    address: JString<'local>,
    device_name: JString<'local>,
    model: JString<'local>,
    os: JString<'local>,
    files_dir: JString<'local>,
) {
    unowned
        .with_env(|env| -> JniResult<()> {
            let address = text(env, &address)?;
            let parsed = address
                .parse::<IpAddr>()
                .unwrap_or(IpAddr::from([0, 0, 0, 0]));
            phone::start(StartConfig {
                files_dir: PathBuf::from(text(env, &files_dir)?),
                address: parsed,
                device_name: text(env, &device_name)?,
                model: text(env, &model)?,
                os: text(env, &os)?,
            });
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

/// Refresh the advertised LAN IP when the phone's network changes.
#[jni::jni_mangle("app.shuttercast.Native")]
pub fn set_address<'local>(
    mut unowned: EnvUnowned<'local>,
    _class: JObject<'local>,
    address: JString<'local>,
) {
    unowned
        .with_env(|env| -> JniResult<()> {
            let address = text(env, &address)?;
            match address.parse::<IpAddr>() {
                Ok(parsed) => phone::set_address(parsed),
                Err(err) => {
                    tracing::warn!(%err, %address, "ignoring an invalid advertised address");
                }
            }
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

/// Parses `w:h:fps:sensor_fps:max_kbps` entries joined by `;` as produced by
/// `MainActivity.cameraInfo()`.
fn parse_targets(spec: &str) -> Vec<VideoTarget> {
    spec.split(';')
        .filter_map(|entry| {
            let parts: Vec<&str> = entry.split(':').collect();
            if parts.len() < 5 {
                return None;
            }
            Some(VideoTarget {
                width: parts[0].parse().ok()?,
                height: parts[1].parse().ok()?,
                fps: parts[2].parse().ok()?,
                sensor_fps: parts[3].parse().ok()?,
                max_bitrate_kbps: parts[4].parse().ok()?,
            })
        })
        .collect()
}

#[jni::jni_mangle("app.shuttercast.Native")]
pub fn set_camera_info<'local>(
    mut unowned: EnvUnowned<'local>,
    _class: JObject<'local>,
    cameras: JObjectArray<'local, JString<'local>>,
) {
    unowned
        .with_env(|env| -> JniResult<()> {
            let count = cameras.len(env)?;
            let mut parsed = Vec::with_capacity(count);
            for index in 0..count {
                let item = cameras.get_element(env, index)?;
                let fields: Vec<String> =
                    text(env, &item)?.split('|').map(str::to_string).collect();
                if fields.len() < 4 {
                    continue;
                }
                parsed.push(CameraInfo {
                    id: fields[0].clone(),
                    label: fields[1].clone(),
                    facing: match fields[2].as_str() {
                        "front" => Facing::Front,
                        "external" => Facing::External,
                        _ => Facing::Back,
                    },
                    rotation: fields[3].parse().unwrap_or_default(),
                    targets: fields
                        .get(7)
                        .map(|spec| parse_targets(spec))
                        .unwrap_or_default(),
                });
            }
            phone::set_cameras(parsed);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

/// Microphone inputs enumerated by `AudioInputCatalog.encode` as
/// `id|name|kind` entries, in the order Android reports them.
#[jni::jni_mangle("app.shuttercast.Native")]
pub fn set_audio_inputs<'local>(
    mut unowned: EnvUnowned<'local>,
    _class: JObject<'local>,
    inputs: JObjectArray<'local, JString<'local>>,
) {
    unowned
        .with_env(|env| -> JniResult<()> {
            let count = inputs.len(env)?;
            let mut parsed = Vec::with_capacity(count);
            for index in 0..count {
                let item = inputs.get_element(env, index)?;
                let raw = text(env, &item)?;
                let mut fields = raw.splitn(3, '|');
                let Some(id) = fields.next() else { continue };
                let Some(name) = fields.next() else { continue };
                if id.is_empty() || name.is_empty() {
                    continue;
                }
                parsed.push(AudioInputInfo {
                    id: id.to_string(),
                    name: name.to_string(),
                    kind: fields.next().unwrap_or("other").to_string(),
                });
            }
            phone::set_audio_inputs(parsed);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

#[jni::jni_mangle("app.shuttercast.Native")]
pub fn set_audio_capability<'local>(
    mut unowned: EnvUnowned<'local>,
    _class: JObject<'local>,
    supported: bool,
) {
    unowned
        .with_env(|_env| -> JniResult<()> {
            phone::set_audio_capability(supported);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

#[jni::jni_mangle("app.shuttercast.Native")]
pub fn set_audio_permission<'local>(
    mut unowned: EnvUnowned<'local>,
    _class: JObject<'local>,
    granted: bool,
) {
    unowned
        .with_env(|_env| -> JniResult<()> {
            phone::set_audio_permission(granted);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

#[jni::jni_mangle("app.shuttercast.Native")]
pub fn report_audio_capture_state<'local>(
    mut unowned: EnvUnowned<'local>,
    _class: JObject<'local>,
    active: bool,
) {
    unowned
        .with_env(|_env| -> JniResult<()> {
            phone::report_audio_capture_state(active);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

#[jni::jni_mangle("app.shuttercast.Native")]
pub fn set_codec_config<'local>(
    mut unowned: EnvUnowned<'local>,
    _class: JObject<'local>,
    data: JByteArray<'local>,
) {
    unowned
        .with_env(|env| -> JniResult<()> {
            phone::set_codec_config(env.convert_byte_array(&data)?);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

#[jni::jni_mangle("app.shuttercast.Native")]
pub fn push_audio<'local>(
    mut unowned: EnvUnowned<'local>,
    _class: JObject<'local>,
    buffer: JByteBuffer<'local>,
    size: jni::sys::jint,
    _timestamp_us: jni::sys::jlong,
    _flags: jni::sys::jint,
) {
    unowned
        .with_env(|env| -> JniResult<()> {
            if let Some(data) = direct_bytes(env, &buffer, size) {
                phone::push_audio(data);
            }
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

#[jni::jni_mangle("app.shuttercast.Native")]
pub fn push_video<'local>(
    mut unowned: EnvUnowned<'local>,
    _class: JObject<'local>,
    buffer: JByteBuffer<'local>,
    size: jni::sys::jint,
    _timestamp_us: jni::sys::jlong,
    keyframe: bool,
    rotation: jni::sys::jint,
    mirror: bool,
) {
    unowned
        .with_env(|env| -> JniResult<()> {
            if let Some(data) = direct_bytes(env, &buffer, size) {
                phone::push_video(data, keyframe, rotation as u16, mirror);
            }
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

/// G10: Kotlin -> Rust error callback (`Commands.reportError` -> `Native.reportError`).
#[jni::jni_mangle("app.shuttercast.Native")]
pub fn report_error<'local>(
    mut unowned: EnvUnowned<'local>,
    _class: JObject<'local>,
    code: JString<'local>,
    message: JString<'local>,
) {
    unowned
        .with_env(|env| -> JniResult<()> {
            phone::report_error(&text(env, &code)?, &text(env, &message)?);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

/// G34: result of `MainActivity.requestPermissions`.
#[jni::jni_mangle("app.shuttercast.Native")]
pub fn report_permission_result<'local>(
    mut unowned: EnvUnowned<'local>,
    _class: JObject<'local>,
    _request_code: jni::sys::jint,
    granted: bool,
) {
    unowned
        .with_env(|_env| -> JniResult<()> {
            phone::report_permission_result(granted);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

fn direct_bytes<'a>(
    env: &mut Env,
    buffer: &'a JByteBuffer,
    size: jni::sys::jint,
) -> Option<&'a [u8]> {
    if size <= 0 {
        return None;
    }
    let position = env
        .call_method(buffer, jni::jni_str!("position"), jni::jni_sig!("()I"), &[])
        .and_then(|value| value.i())
        .ok()?;
    let capacity = env
        .call_method(buffer, jni::jni_str!("capacity"), jni::jni_sig!("()I"), &[])
        .and_then(|value| value.i())
        .ok()?;
    let start = usize::try_from(position).ok()?;
    let length = usize::try_from(size).ok()?;
    if start.checked_add(length)? > usize::try_from(capacity).ok()? {
        return None;
    }
    let address = env.get_direct_buffer_address(buffer).ok()?;
    if address.is_null() {
        return None;
    }
    Some(unsafe { std::slice::from_raw_parts(address.add(start), length) })
}

#![cfg_attr(not(target_os = "android"), allow(dead_code))]

slint::include_modules!();

mod bridge;
mod phone;

#[cfg(target_os = "android")]
#[link(name = "log")]
unsafe extern "C" {
    fn __android_log_write(
        prio: i32,
        tag: *const core::ffi::c_char,
        text: *const core::ffi::c_char,
    ) -> i32;
}

const LOGCAT_TAG: &[u8] = b"Shuttercast\0";

/// Emit a Rust tracing event to Android logcat so HIL failures are visible with
/// `adb logcat -s Shuttercast` (the Android app has no tracing subscriber otherwise).
pub(crate) fn log_to_logcat(level: tracing::Level, message: &str) {
    #[cfg(target_os = "android")]
    {
        let priority: i32 = match level {
            tracing::Level::ERROR => 6, // ANDROID_LOG_ERROR
            tracing::Level::WARN => 5,  // ANDROID_LOG_WARN
            tracing::Level::INFO => 4,  // ANDROID_LOG_INFO
            tracing::Level::DEBUG => 3, // ANDROID_LOG_DEBUG
            tracing::Level::TRACE => 2, // ANDROID_LOG_TRACE
        };
        let text = std::ffi::CString::new(message.replace('\0', "�"))
            .unwrap_or_else(|_| std::ffi::CString::new("log message contained NUL").unwrap());
        // SAFETY: both pointers are NUL-terminated C strings with static lifetime
        // for the tag and the local CString for the message.
        unsafe {
            __android_log_write(priority, LOGCAT_TAG.as_ptr().cast(), text.as_ptr());
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        eprintln!("[Shuttercast:{level}] {message}");
    }
}

#[cfg(target_os = "android")]
struct LogcatSubscriber {
    next_span: std::sync::atomic::AtomicU64,
}

#[cfg(target_os = "android")]
impl LogcatSubscriber {
    fn new() -> Self {
        Self {
            next_span: std::sync::atomic::AtomicU64::new(1),
        }
    }
}

#[cfg(target_os = "android")]
struct FieldVisitor(String);

#[cfg(target_os = "android")]
impl tracing::field::Visit for FieldVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        let _ = write!(self.0, " {}={value:?}", field.name());
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        use std::fmt::Write;
        let _ = write!(self.0, " {}={value}", field.name());
    }
}

#[cfg(target_os = "android")]
impl tracing::Subscriber for LogcatSubscriber {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::INFO
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(tracing::level_filters::LevelFilter::INFO)
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(
            self.next_span
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        )
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = FieldVisitor(String::new());
        event.record(&mut fields);
        log_to_logcat(
            *event.metadata().level(),
            &format!(
                "{}: {}{}",
                event.metadata().target(),
                event.metadata().name(),
                fields.0
            ),
        );
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// Slint's prebuilt Skia renderer on Android references
/// `std::__ndk1::__hash_memory(void const*, size_t)`, exported by libc++ in
/// NDK r30+. NDK r26/r29 omit it, so `libshuttercast_android.so` fails to load
/// with `UnsatisfiedLinkError` on startup (HIL-02). This 64-bit FNV-1a shim
/// matches libc++'s implementation and is harmlessly interposed when an NDK
/// r30 `libc++_shared.so` is bundled in `jniLibs/arm64-v8a/`.
#[cfg(target_os = "android")]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
#[unsafe(no_mangle)]
pub extern "C" fn _ZNSt6__ndk113__hash_memoryEPKvm(ptr: *const u8, len: usize) -> usize {
    const FNV_OFFSET_BASIS_64: usize = 14695981039346656037;
    const FNV_PRIME_64: usize = 1099511628211;
    let mut hash = FNV_OFFSET_BASIS_64;
    if len > 0 && !ptr.is_null() {
        for &byte in unsafe { std::slice::from_raw_parts(ptr, len) } {
            hash ^= usize::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME_64);
        }
    }
    hash
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    let _ = tracing::subscriber::set_global_default(LogcatSubscriber::new());
    // Belt and suspenders: JNI_OnLoad normally sets JVM, but android-activity's
    // AndroidApp carries the same JavaVM pointer; set it before Slint init so
    // bridge::start_camera can always reach Commands.
    bridge::set_jvm(app.vm_as_ptr() as *mut jni::sys::JavaVM);
    bridge::cache_commands_class();
    slint::android::init(app).expect("the Slint Android backend can be initialised");
    phone::run_ui();
}

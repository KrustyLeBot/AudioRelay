//! Native part of the AudioRelay Android app: the phone replaces the
//! Raspberry Pi as the receiver the USB headset dongle is plugged into.
//! The Java side (android/) only handles the UI, the foreground service and
//! device selection; everything audio and network runs here.

pub mod engine;

#[cfg(target_os = "android")]
mod aaudio;
#[cfg(target_os = "android")]
mod controller;
#[cfg(target_os = "android")]
mod jni_api;

/// Writes to logcat on Android, stderr elsewhere.
pub fn platform_log(msg: &str) {
    #[cfg(target_os = "android")]
    {
        #[link(name = "log")]
        extern "C" {
            fn __android_log_write(
                prio: i32,
                tag: *const std::ffi::c_char,
                text: *const std::ffi::c_char,
            ) -> i32;
        }
        if let Ok(t) = std::ffi::CString::new(msg.replace('\0', " ")) {
            // 4 = ANDROID_LOG_INFO.
            unsafe { __android_log_write(4, c"AudioRelay".as_ptr(), t.as_ptr()) };
        }
    }
    #[cfg(not(target_os = "android"))]
    eprintln!("{msg}");
}

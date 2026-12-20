//! Minimal AAudio bindings (libaaudio.so, Android 8.1 / API 27+).

#![allow(non_camel_case_types, dead_code)]

use std::ffi::{c_char, c_void, CStr};

pub type AAudioStreamBuilder = c_void;
pub type AAudioStream = c_void;

pub const OK: i32 = 0;
pub const DIRECTION_OUTPUT: i32 = 0;
pub const DIRECTION_INPUT: i32 = 1;
pub const FORMAT_PCM_I16: i32 = 1;
pub const FORMAT_PCM_FLOAT: i32 = 2;
pub const SHARING_MODE_EXCLUSIVE: i32 = 0;
pub const SHARING_MODE_SHARED: i32 = 1;
pub const PERFORMANCE_MODE_LOW_LATENCY: i32 = 12;
pub const CALLBACK_RESULT_CONTINUE: i32 = 0;
pub const ERROR_DISCONNECTED: i32 = -899;
pub const CLOCK_MONOTONIC: i32 = 1;

pub type DataCallback = unsafe extern "C" fn(
    stream: *mut AAudioStream,
    user: *mut c_void,
    data: *mut c_void,
    frames: i32,
) -> i32;
pub type ErrorCallback =
    unsafe extern "C" fn(stream: *mut AAudioStream, user: *mut c_void, error: i32);

#[link(name = "aaudio")]
extern "C" {
    pub fn AAudio_createStreamBuilder(builder: *mut *mut AAudioStreamBuilder) -> i32;
    pub fn AAudio_convertResultToText(result: i32) -> *const c_char;
    pub fn AAudioStreamBuilder_setDeviceId(b: *mut AAudioStreamBuilder, id: i32);
    pub fn AAudioStreamBuilder_setDirection(b: *mut AAudioStreamBuilder, dir: i32);
    pub fn AAudioStreamBuilder_setSharingMode(b: *mut AAudioStreamBuilder, mode: i32);
    pub fn AAudioStreamBuilder_setSampleRate(b: *mut AAudioStreamBuilder, rate: i32);
    pub fn AAudioStreamBuilder_setChannelCount(b: *mut AAudioStreamBuilder, n: i32);
    pub fn AAudioStreamBuilder_setFormat(b: *mut AAudioStreamBuilder, format: i32);
    pub fn AAudioStreamBuilder_setPerformanceMode(b: *mut AAudioStreamBuilder, mode: i32);
    pub fn AAudioStreamBuilder_setBufferCapacityInFrames(b: *mut AAudioStreamBuilder, frames: i32);
    pub fn AAudioStreamBuilder_setDataCallback(
        b: *mut AAudioStreamBuilder,
        cb: Option<DataCallback>,
        user: *mut c_void,
    );
    pub fn AAudioStreamBuilder_setErrorCallback(
        b: *mut AAudioStreamBuilder,
        cb: Option<ErrorCallback>,
        user: *mut c_void,
    );
    pub fn AAudioStreamBuilder_openStream(
        b: *mut AAudioStreamBuilder,
        stream: *mut *mut AAudioStream,
    ) -> i32;
    pub fn AAudioStreamBuilder_delete(b: *mut AAudioStreamBuilder) -> i32;

    pub fn AAudioStream_requestStart(s: *mut AAudioStream) -> i32;
    pub fn AAudioStream_requestStop(s: *mut AAudioStream) -> i32;
    pub fn AAudioStream_close(s: *mut AAudioStream) -> i32;
    pub fn AAudioStream_read(
        s: *mut AAudioStream,
        buffer: *mut c_void,
        frames: i32,
        timeout_ns: i64,
    ) -> i32;
    pub fn AAudioStream_getSampleRate(s: *mut AAudioStream) -> i32;
    pub fn AAudioStream_getChannelCount(s: *mut AAudioStream) -> i32;
    pub fn AAudioStream_getFormat(s: *mut AAudioStream) -> i32;
    pub fn AAudioStream_getDeviceId(s: *mut AAudioStream) -> i32;
    pub fn AAudioStream_getSharingMode(s: *mut AAudioStream) -> i32;
    pub fn AAudioStream_getPerformanceMode(s: *mut AAudioStream) -> i32;
    pub fn AAudioStream_getFramesPerBurst(s: *mut AAudioStream) -> i32;
    pub fn AAudioStream_getBufferSizeInFrames(s: *mut AAudioStream) -> i32;
    pub fn AAudioStream_setBufferSizeInFrames(s: *mut AAudioStream, frames: i32) -> i32;
    pub fn AAudioStream_getBufferCapacityInFrames(s: *mut AAudioStream) -> i32;
    pub fn AAudioStream_getXRunCount(s: *mut AAudioStream) -> i32;
    pub fn AAudioStream_getFramesWritten(s: *mut AAudioStream) -> i64;
    pub fn AAudioStream_getFramesRead(s: *mut AAudioStream) -> i64;
    pub fn AAudioStream_getTimestamp(
        s: *mut AAudioStream,
        clock: i32,
        frame_position: *mut i64,
        time_ns: *mut i64,
    ) -> i32;
}

pub fn result_text(r: i32) -> String {
    unsafe {
        let p = AAudio_convertResultToText(r);
        if p.is_null() {
            format!("erreur {r}")
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

/// Stream parameters requested from AAudio.
pub struct Request {
    pub direction: i32,
    pub device_id: i32,
    pub channels: i32,
    pub data_cb: Option<DataCallback>,
    pub error_cb: Option<ErrorCallback>,
    pub user: *mut c_void,
}

pub fn open(r: &Request) -> Result<*mut AAudioStream, String> {
    unsafe {
        let mut b: *mut AAudioStreamBuilder = std::ptr::null_mut();
        let res = AAudio_createStreamBuilder(&mut b);
        if res != OK {
            return Err(result_text(res));
        }
        AAudioStreamBuilder_setDirection(b, r.direction);
        if r.device_id > 0 {
            AAudioStreamBuilder_setDeviceId(b, r.device_id);
        }
        AAudioStreamBuilder_setSharingMode(b, SHARING_MODE_EXCLUSIVE);
        AAudioStreamBuilder_setPerformanceMode(b, PERFORMANCE_MODE_LOW_LATENCY);
        AAudioStreamBuilder_setSampleRate(b, 48000);
        AAudioStreamBuilder_setChannelCount(b, r.channels);
        AAudioStreamBuilder_setFormat(b, FORMAT_PCM_I16);
        if r.data_cb.is_some() {
            AAudioStreamBuilder_setDataCallback(b, r.data_cb, r.user);
        }
        if r.error_cb.is_some() {
            AAudioStreamBuilder_setErrorCallback(b, r.error_cb, r.user);
        }
        let mut s: *mut AAudioStream = std::ptr::null_mut();
        let res = AAudioStreamBuilder_openStream(b, &mut s);
        AAudioStreamBuilder_delete(b);
        if res != OK || s.is_null() {
            return Err(result_text(res));
        }
        Ok(s)
    }
}

pub fn close(s: &mut *mut AAudioStream) {
    if !s.is_null() {
        unsafe {
            AAudioStream_requestStop(*s);
            AAudioStream_close(*s);
        }
        *s = std::ptr::null_mut();
    }
}

/// `(frame_position, time_ns)` of a recently presented / captured frame.
pub fn timestamp(s: *mut AAudioStream) -> Option<(i64, i64)> {
    let mut pos = 0i64;
    let mut t = 0i64;
    let r = unsafe { AAudioStream_getTimestamp(s, CLOCK_MONOTONIC, &mut pos, &mut t) };
    (r == OK && t > 0).then_some((pos, t))
}

pub fn describe(s: *mut AAudioStream) -> String {
    unsafe {
        let rate = AAudioStream_getSampleRate(s);
        let burst = AAudioStream_getFramesPerBurst(s);
        let size = AAudioStream_getBufferSizeInFrames(s);
        format!(
            "{} Hz, {} canal(aux), {}, rafale {} trames ({:.1} ms), tampon {} trames ({:.1} ms), {}, {}",
            rate,
            AAudioStream_getChannelCount(s),
            if AAudioStream_getFormat(s) == FORMAT_PCM_FLOAT { "float" } else { "16 bits" },
            burst,
            burst as f64 * 1000.0 / rate.max(1) as f64,
            size,
            size as f64 * 1000.0 / rate.max(1) as f64,
            if AAudioStream_getSharingMode(s) == SHARING_MODE_EXCLUSIVE { "exclusif (MMAP)" } else { "partagé" },
            if AAudioStream_getPerformanceMode(s) == PERFORMANCE_MODE_LOW_LATENCY { "basse latence" } else { "latence normale" },
        )
    }
}

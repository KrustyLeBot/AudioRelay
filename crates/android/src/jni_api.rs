//! JNI entry points for `com.krustylebot.audiorelay.Native`.

use crate::controller::{self, Controller, Devices};
use crate::engine::{self, Config, Engine};
use audiorelay_core::{auth, proto};
use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jint, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

struct Running {
    engine: Engine,
    controller: Controller,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

fn string(env: &mut JNIEnv, s: &JString) -> String {
    env.get_string(s).map(|s| s.into()).unwrap_or_default()
}

#[no_mangle]
pub extern "system" fn Java_com_krustylebot_audiorelay_Native_start(
    mut env: JNIEnv,
    _: JClass,
    password: JString,
    name: JString,
    port: jint,
    packet_us: jint,
    coverage_permille: jint,
) -> jboolean {
    let password = string(&mut env, &password);
    let name = string(&mut env, &name);
    let mut g = RUNNING.lock().unwrap();
    if g.is_some() {
        return JNI_TRUE;
    }
    let config = Config {
        key: (!password.is_empty()).then(|| auth::derive_key(&password)),
        name: if name.is_empty() {
            "audiorelay-android".into()
        } else {
            name
        },
        port: if port > 0 {
            port as u16
        } else {
            proto::DEFAULT_PORT
        },
        packet_us: if packet_us > 0 {
            packet_us as u32
        } else {
            2500
        },
        jitter_min_us: 500,
        coverage_permille: if (500..=1000).contains(&coverage_permille) {
            coverage_permille as u32
        } else {
            990
        },
    };
    match Engine::start(config) {
        Ok(mut engine) => {
            let renderer = engine.renderer.take().unwrap();
            let controller = Controller::start(engine.shared.clone(), renderer);
            *g = Some(Running { engine, controller });
            JNI_TRUE
        }
        Err(e) => {
            engine::log(&format!("Démarrage impossible : {e}"));
            *LAST_ERROR.lock().unwrap() = format!("Démarrage impossible : {e}");
            JNI_FALSE
        }
    }
}

static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

#[no_mangle]
pub extern "system" fn Java_com_krustylebot_audiorelay_Native_stop(_env: JNIEnv, _: JClass) {
    let r = RUNNING.lock().unwrap().take();
    if let Some(r) = r {
        r.controller.stop();
        r.engine.stop();
    }
}

#[no_mangle]
pub extern "system" fn Java_com_krustylebot_audiorelay_Native_setDevices(
    mut env: JNIEnv,
    _: JClass,
    out_id: jint,
    in_id: jint,
    out_name: JString,
    in_name: JString,
) {
    let d = Devices {
        out_id,
        in_id,
        out_name: string(&mut env, &out_name),
        in_name: string(&mut env, &in_name),
    };
    controller::set_devices(d);
}

#[no_mangle]
pub extern "system" fn Java_com_krustylebot_audiorelay_Native_setNetwork(
    _env: JNIEnv,
    _: JClass,
    link: jint,
    dbm: jint,
    quality: jint,
) {
    if let Some(r) = RUNNING.lock().unwrap().as_ref() {
        let s = &r.engine.shared;
        s.link.store(link as u8, Ordering::Relaxed);
        s.wifi_dbm.store(dbm as i64, Ordering::Relaxed);
        s.wifi_quality
            .store(quality.clamp(0, 255) as u8, Ordering::Relaxed);
    }
}

#[no_mangle]
pub extern "system" fn Java_com_krustylebot_audiorelay_Native_log(
    mut env: JNIEnv,
    _: JClass,
    msg: JString,
) {
    let m = string(&mut env, &msg);
    engine::log(&m);
}

#[no_mangle]
pub extern "system" fn Java_com_krustylebot_audiorelay_Native_status(
    env: JNIEnv,
    _: JClass,
) -> jstring {
    let text = match RUNNING.lock().unwrap().as_ref() {
        Some(r) => r.engine.status_text(),
        None => {
            let e = LAST_ERROR.lock().unwrap().clone();
            if e.is_empty() {
                "Service arrêté.".to_string()
            } else {
                e
            }
        }
    };
    env.new_string(text)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// Current latency of the best connected PC in µs (0 = none), or -1 when stopped.
#[no_mangle]
pub extern "system" fn Java_com_krustylebot_audiorelay_Native_latencyUs(
    _env: JNIEnv,
    _: JClass,
) -> jint {
    match RUNNING.lock().unwrap().as_ref() {
        Some(r) => r.engine.shared.latency_us.load(Ordering::Relaxed) as jint,
        None => -1,
    }
}

#[no_mangle]
pub extern "system" fn Java_com_krustylebot_audiorelay_Native_clients(
    _env: JNIEnv,
    _: JClass,
) -> jint {
    match RUNNING.lock().unwrap().as_ref() {
        Some(r) => r.engine.shared.clients.load(Ordering::Relaxed) as jint,
        None => 0,
    }
}

#[no_mangle]
pub extern "system" fn Java_com_krustylebot_audiorelay_Native_version(
    env: JNIEnv,
    _: JClass,
) -> jstring {
    let v = format!(
        "{} (protocole {})",
        audiorelay_core::version_string(),
        proto::PROTOCOL_VERSION
    );
    env.new_string(v)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_com_krustylebot_audiorelay_Native_build(
    _env: JNIEnv,
    _: JClass,
) -> jint {
    audiorelay_core::BUILD as jint
}

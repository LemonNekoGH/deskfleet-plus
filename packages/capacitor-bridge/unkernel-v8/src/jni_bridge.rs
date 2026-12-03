// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Ultra-thin 3-function JSON JNI bridge over `UnkernelManager` (used by Android Kotlin host).
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use jni::JNIEnv;
use jni::objects::{JClass, JObject, JString, JValue};
use jni::sys::{jlong, jstring};

use crate::DefaultV8Backend;
use crate::manager::{HostHooks, JsonHostBridge, ManagerConfig, UnkernelManager};

fn read_jstring(env: &mut JNIEnv, s: JString) -> Option<String> {
    if s.is_null() { None } else { env.get_string(&s).ok().map(String::from) }
}

fn throw_illegal_state(env: &mut JNIEnv, msg: &str) {
    let _ = env.throw_new("java/lang/IllegalStateException", msg);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeCreate(
    mut env: JNIEnv,
    _class: JClass,
    config_json: JString,
    callbacks: JObject,
) -> jlong {
    let res = std::panic::catch_unwind(AssertUnwindSafe(|| -> Result<jlong, String> {
        let raw_cfg = read_jstring(&mut env, config_json)
            .ok_or_else(|| "configJson is required".to_string())?;
        let config: ManagerConfig =
            serde_json::from_str(&raw_cfg).map_err(|e| format!("invalid configJson: {e}"))?;

        let hooks: Arc<dyn HostHooks> = if callbacks.is_null() {
            struct NoopHooks;
            impl HostHooks for NoopHooks {}
            Arc::new(NoopHooks)
        } else {
            let jvm = env.get_java_vm().map_err(|e| format!("get_java_vm failed: {e}"))?;
            let global = env
                .new_global_ref(callbacks)
                .map_err(|e| format!("new_global_ref failed: {e}"))?;
            let jvm_ev = env.get_java_vm().map_err(|e| format!("get_java_vm failed: {e}"))?;
            let cb_ev = global.clone();
            Arc::new(JsonHostBridge::new(
                move |kind, payload| {
                    if let Ok(mut e) = jvm_ev.attach_current_thread()
                        && let (Ok(jk), Ok(jp)) = (e.new_string(kind), e.new_string(payload))
                    {
                        let _ = e.call_method(
                            cb_ev.as_obj(),
                            "onEvent",
                            "(Ljava/lang/String;Ljava/lang/String;)V",
                            &[JValue::Object(&jk), JValue::Object(&jp)],
                        );
                        let _ = e.exception_clear();
                    }
                },
                move |op, arg| {
                    let mut e = jvm
                        .attach_current_thread()
                        .map_err(|err| format!("JNI attach failed: {err}"))?;
                    let jo = e.new_string(op).map_err(|err| format!("new_string: {err}"))?;
                    let ja = e.new_string(arg).map_err(|err| format!("new_string: {err}"))?;
                    let res = e
                        .call_method(
                            global.as_obj(),
                            "onHostCall",
                            "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
                            &[JValue::Object(&jo), JValue::Object(&ja)],
                        )
                        .map_err(|err| {
                            let _ = e.exception_clear();
                            format!("onHostCall({op}) failed: {err}")
                        })?;
                    let obj = res.l().map_err(|err| format!("onHostCall return: {err}"))?;
                    if obj.is_null() {
                        return Ok(None);
                    }
                    let jstr = JString::from(obj);
                    let out = e.get_string(&jstr).ok().map(String::from);
                    let _ = e.exception_clear();
                    Ok(out)
                },
            ))
        };

        let mgr = UnkernelManager::new(config, hooks, Arc::new(DefaultV8Backend));
        Ok(Box::into_raw(Box::new(mgr)) as jlong)
    }));

    match res {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(msg)) => {
            throw_illegal_state(&mut env, &msg);
            0
        }
        Err(_) => {
            throw_illegal_state(&mut env, "Rust panic in nativeCreate");
            0
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeCall(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    method: JString,
    params_json: JString,
) -> jstring {
    let res = std::panic::catch_unwind(AssertUnwindSafe(|| -> Result<String, String> {
        if handle == 0 {
            return Err("Unkernel manager not initialized".into());
        }
        let mgr = unsafe { &*(handle as *const Arc<UnkernelManager>) };
        let method_str = read_jstring(&mut env, method)
            .ok_or_else(|| "Missing method".to_string())?;
        let params = read_jstring(&mut env, params_json).unwrap_or_else(|| "{}".into());
        mgr.call_json(&method_str, &params)
    }));

    match res {
        Ok(Ok(json)) => env.new_string(&json).map(|s| s.into_raw()).unwrap_or(std::ptr::null_mut()),
        Ok(Err(msg)) => {
            throw_illegal_state(&mut env, &msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            throw_illegal_state(&mut env, "Rust panic in nativeCall");
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_yet_1another_1ai_deskfleet_nativedesktop_UnkernelV8Native_nativeDestroy(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if handle != 0 {
        let _ = std::panic::catch_unwind(|| {
            let boxed = unsafe { Box::from_raw(handle as *mut Arc<UnkernelManager>) };
            boxed.stop();
        });
    }
}

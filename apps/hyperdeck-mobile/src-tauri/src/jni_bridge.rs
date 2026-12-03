#![cfg(target_os = "android")]

use jni::objects::{GlobalRef, JByteArray, JClass, JObject, JString, JValue};
use jni::sys::{jboolean, jbyteArray, jint, jstring, JNI_FALSE, JNI_TRUE};
use jni::{JNIEnv, JavaVM};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use crate::pairing::discover_lan_hosts;
use crate::transport::{AgentLink, MobileEventSink};

static AGENT_LINK: OnceLock<Arc<AgentLink>> = OnceLock::new();

struct AndroidSink {
    jvm: JavaVM,
    native_cls: GlobalRef,
}

impl MobileEventSink for AndroidSink {
    fn on_stream_event(&self, event: &str, data: &str) {
        call_kotlin_two_strings(&self.jvm, &self.native_cls, "onNativeStreamEvent", event, data);
    }

    fn on_bridge_event(&self, event: &str, data: &str) {
        call_kotlin_two_strings(&self.jvm, &self.native_cls, "onNativeBridgeEvent", event, data);
    }

    fn on_voice_event(&self, json: &str) {
        call_kotlin_one_string(&self.jvm, &self.native_cls, "onNativeVoiceEvent", json);
    }

    fn on_voice_audio(&self, pcm: &[u8]) {
        call_kotlin_byte_array(&self.jvm, &self.native_cls, "onNativeVoiceAudio", pcm);
    }
}

fn call_kotlin_two_strings(jvm: &JavaVM, cls: &GlobalRef, method: &str, a: &str, b: &str) {
    let Ok(mut env) = jvm.attach_current_thread() else {
        return;
    };
    let _ = env.with_local_frame(8, |env| -> jni::errors::Result<()> {
        let ja = env.new_string(a)?;
        let jb = env.new_string(b)?;
        let class_obj: &JClass = cls.as_obj().into();
        let _ = env.call_static_method(
            class_obj,
            method,
            "(Ljava/lang/String;Ljava/lang/String;)V",
            &[JValue::Object(&ja), JValue::Object(&jb)],
        );
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        Ok(())
    });
}

fn call_kotlin_one_string(jvm: &JavaVM, cls: &GlobalRef, method: &str, a: &str) {
    let Ok(mut env) = jvm.attach_current_thread() else {
        return;
    };
    let _ = env.with_local_frame(8, |env| -> jni::errors::Result<()> {
        let ja = env.new_string(a)?;
        let class_obj: &JClass = cls.as_obj().into();
        let _ = env.call_static_method(
            class_obj,
            method,
            "(Ljava/lang/String;)V",
            &[JValue::Object(&ja)],
        );
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        Ok(())
    });
}

fn call_kotlin_byte_array(jvm: &JavaVM, cls: &GlobalRef, method: &str, bytes: &[u8]) {
    let Ok(mut env) = jvm.attach_current_thread() else {
        return;
    };
    let _ = env.with_local_frame(8, |env| -> jni::errors::Result<()> {
        let jarr = env.byte_array_from_slice(bytes)?;
        let class_obj: &JClass = cls.as_obj().into();
        let _ = env.call_static_method(
            class_obj,
            method,
            "([B)V",
            &[JValue::Object(&jarr)],
        );
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        Ok(())
    });
}

fn get_str(env: &mut JNIEnv, s: &JString) -> String {
    if s.is_null() {
        return String::new();
    }
    env.get_string(s)
        .map(|js| js.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn ret_str(env: &mut JNIEnv, s: &str) -> jstring {
    env.new_string(s)
        .map(|js| js.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn link_opt() -> Option<&'static Arc<AgentLink>> {
    AGENT_LINK.get()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeInit(
    mut env: JNIEnv,
    _thiz: JObject,
    data_dir: JString,
    usb_key: JString,
    usb_pin: JString,
    app_version: JString,
    device_model: JString,
    webview_version: JString,
) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("HyperDeckRust"),
    );

    let dir = get_str(&mut env, &data_dir);
    let key = get_str(&mut env, &usb_key);
    let pin = get_str(&mut env, &usb_pin);
    let app_v = get_str(&mut env, &app_version);
    let model = get_str(&mut env, &device_model);
    let wv = get_str(&mut env, &webview_version);

    let link = AGENT_LINK.get_or_init(|| {
        AgentLink::new(
            PathBuf::from(dir),
            if key.is_empty() { None } else { Some(key) },
            if pin.is_empty() { None } else { Some(pin) },
            app_v,
            model,
            wv,
        )
    });

    if let Ok(native_cls) = env.find_class("com/prabhat/hyperdeck/plugin/HyperDeckNative") {
        if let (Ok(jvm), Ok(global_cls)) = (env.get_java_vm(), env.new_global_ref(native_cls)) {
            link.set_sink(Arc::new(AndroidSink {
                jvm,
                native_cls: global_cls,
            }));
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeSetUsbPin(
    mut env: JNIEnv,
    _thiz: JObject,
    pin: JString,
) {
    let pin_s = get_str(&mut env, &pin);
    if let Some(link) = link_opt() {
        link.set_usb_pin(&pin_s);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeProxyHttp(
    mut env: JNIEnv,
    _thiz: JObject,
    method: JString,
    path_query: JString,
    headers_json: JString,
    body: JByteArray,
) -> jbyteArray {
    let m = get_str(&mut env, &method);
    let pq = get_str(&mut env, &path_query);
    let hj = get_str(&mut env, &headers_json);
    let req_body = if body.is_null() {
        Vec::new()
    } else {
        env.convert_byte_array(&body).unwrap_or_default()
    };

    let headers: HashMap<String, String> = serde_json::from_str(&hj).unwrap_or_default();
    let resp = if let Some(link) = link_opt() {
        link.proxy_http_blocking(&m, &pq, &headers, req_body)
    } else {
        crate::models::ProxyResponse {
            status: 503,
            content_type: "application/json".to_string(),
            headers: Vec::new(),
            body: br#"{"error":"not initialized"}"#.to_vec(),
        }
    };

    let meta = serde_json::json!({
        "status": resp.status,
        "contentType": resp.content_type,
        "headers": resp.headers,
    })
    .to_string();
    let meta_bytes = meta.as_bytes();
    let len_be = (meta_bytes.len() as u32).to_be_bytes();
    let mut packed = Vec::with_capacity(4 + meta_bytes.len() + resp.body.len());
    packed.extend_from_slice(&len_be);
    packed.extend_from_slice(meta_bytes);
    packed.extend_from_slice(&resp.body);

    env.byte_array_from_slice(&packed)
        .map(|arr| arr.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeSetAppPaused(
    _env: JNIEnv,
    _thiz: JObject,
    paused: jboolean,
) {
    if let Some(link) = link_opt() {
        link.set_paused(paused != JNI_FALSE);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeTrackpadSend(
    mut env: JNIEnv,
    _thiz: JObject,
    json_msg: JString,
) {
    let raw = get_str(&mut env, &json_msg);
    if let (Some(link), Ok(val)) = (link_opt(), serde_json::from_str::<Value>(&raw)) {
        link.send_trackpad(val);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeGetConnectionSnapshot(
    mut env: JNIEnv,
    _thiz: JObject,
) -> jstring {
    let json = link_opt()
        .and_then(|l| serde_json::to_string(&l.connection_snapshot()).ok())
        .unwrap_or_else(|| "{}".to_string());
    ret_str(&mut env, &json)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeGetPcsPanelJson(
    mut env: JNIEnv,
    _thiz: JObject,
) -> jstring {
    let json = link_opt()
        .map(|l| l.pcs_for_panel_json())
        .unwrap_or_else(|| "[]".to_string());
    ret_str(&mut env, &json)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeGetTransport(
    mut env: JNIEnv,
    _thiz: JObject,
) -> jstring {
    let t = link_opt().map(|l| l.transport_label()).unwrap_or_default();
    ret_str(&mut env, &t)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeGetDeviceId(
    mut env: JNIEnv,
    _thiz: JObject,
) -> jstring {
    let id = link_opt().map(|l| l.device_id()).unwrap_or_default();
    ret_str(&mut env, &id)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeGetUsbKey(
    mut env: JNIEnv,
    _thiz: JObject,
) -> jstring {
    let k = link_opt().map(|l| l.usb_key()).unwrap_or_default();
    ret_str(&mut env, &k)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeSelectPc(
    mut env: JNIEnv,
    _thiz: JObject,
    id: JString,
) -> jboolean {
    let id_s = get_str(&mut env, &id);
    if link_opt().is_some_and(|l| l.select_pc(&id_s)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeForgetPc(
    mut env: JNIEnv,
    _thiz: JObject,
    id: JString,
) -> jboolean {
    let id_s = get_str(&mut env, &id);
    if link_opt().is_some_and(|l| l.forget_pc(&id_s)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeCanWake(
    _env: JNIEnv,
    _thiz: JObject,
) -> jboolean {
    if link_opt().is_some_and(|l| l.can_wake()) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeWakePc(
    mut env: JNIEnv,
    _thiz: JObject,
    id: JString,
) -> jboolean {
    let id_s = get_str(&mut env, &id);
    if link_opt().is_some_and(|l| l.wake_pc(&id_s)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativePairFromLink(
    mut env: JNIEnv,
    _thiz: JObject,
    raw_link: JString,
) -> jstring {
    let link_s = get_str(&mut env, &raw_link);
    let out = match link_opt() {
        Some(l) => match l.pair_from_link_blocking(&link_s) {
            Ok(pc) => serde_json::json!({ "ok": true, "pc": pc }).to_string(),
            Err(err) => serde_json::json!({ "ok": false, "error": err }).to_string(),
        },
        None => serde_json::json!({ "ok": false, "error": "Not initialized" }).to_string(),
    };
    ret_str(&mut env, &out)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativePairManual(
    mut env: JNIEnv,
    _thiz: JObject,
    host: JString,
    port: jint,
    fingerprint: JString,
    code: JString,
) -> jstring {
    let host_s = get_str(&mut env, &host);
    let fp_s = get_str(&mut env, &fingerprint);
    let code_s = get_str(&mut env, &code);
    let p = u16::try_from(port).unwrap_or(8766);
    let out = match link_opt() {
        Some(l) => match l.pair_manual_blocking(&host_s, p, &fp_s, &code_s) {
            Ok(pc) => serde_json::json!({ "ok": true, "pc": pc }).to_string(),
            Err(err) => serde_json::json!({ "ok": false, "error": err }).to_string(),
        },
        None => serde_json::json!({ "ok": false, "error": "Not initialized" }).to_string(),
    };
    ret_str(&mut env, &out)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeDiscoverLan(
    mut env: JNIEnv,
    _thiz: JObject,
    port: jint,
    local_ips_csv: JString,
) -> jstring {
    let csv = get_str(&mut env, &local_ips_csv);
    let ips: Vec<String> = csv
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let p = u16::try_from(port).unwrap_or(8766);
    let out = match link_opt() {
        Some(l) => {
            let found = l.runtime.block_on(discover_lan_hosts(p, &ips));
            serde_json::to_string(&found).unwrap_or_else(|_| "[]".to_string())
        }
        None => "[]".to_string(),
    };
    ret_str(&mut env, &out)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativePostBridgeClipboard(
    mut env: JNIEnv,
    _thiz: JObject,
    text: JString,
) -> jstring {
    let t = get_str(&mut env, &text);
    let out = match link_opt() {
        Some(l) => {
            let res = l.runtime.block_on(
                l.post_bridge_json("/api/bridge/clipboard", &serde_json::json!({ "text": t })),
            );
            match res {
                Ok(()) => serde_json::json!({ "ok": true }).to_string(),
                Err(err) => serde_json::json!({ "ok": false, "error": err }).to_string(),
            }
        }
        None => serde_json::json!({ "ok": false, "error": "Not initialized" }).to_string(),
    };
    ret_str(&mut env, &out)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativePostBridgeNotification(
    mut env: JNIEnv,
    _thiz: JObject,
    payload_json: JString,
) -> jstring {
    let raw = get_str(&mut env, &payload_json);
    let out = match (link_opt(), serde_json::from_str::<Value>(&raw)) {
        (Some(l), Ok(val)) => {
            let res = l
                .runtime
                .block_on(l.post_bridge_json("/api/bridge/notification", &val));
            match res {
                Ok(()) => serde_json::json!({ "ok": true }).to_string(),
                Err(err) => serde_json::json!({ "ok": false, "error": err }).to_string(),
            }
        }
        (None, _) => serde_json::json!({ "ok": false, "error": "Not initialized" }).to_string(),
        (_, Err(e)) => serde_json::json!({ "ok": false, "error": e.to_string() }).to_string(),
    };
    ret_str(&mut env, &out)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeGetBridgePrefs(
    mut env: JNIEnv,
    _thiz: JObject,
) -> jstring {
    let out = link_opt()
        .and_then(|l| serde_json::to_string(&l.bridge_prefs()).ok())
        .unwrap_or_else(|| "{}".to_string());
    ret_str(&mut env, &out)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeSetBridgePrefs(
    mut env: JNIEnv,
    _thiz: JObject,
    prefs_json: JString,
) {
    let raw = get_str(&mut env, &prefs_json);
    if let (Some(l), Ok(val)) = (link_opt(), serde_json::from_str::<Value>(&raw)) {
        let obj = val.as_object();
        let b = |k: &str| obj.and_then(|m| m.get(k)).and_then(|v| v.as_bool());
        let apps = obj.and_then(|m| m.get("allowedApps")).and_then(|v| {
            v.as_array().map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
        });
        l.set_bridge_prefs(
            b("clipboardEnabled"),
            b("notificationsEnabled"),
            b("allApps"),
            apps,
            b("phoneMediaEnabled"),
        );
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeVoiceStart(
    mut env: JNIEnv,
    _thiz: JObject,
    options_json: JString,
) -> jboolean {
    let opts = get_str(&mut env, &options_json);
    if link_opt().is_some_and(|l| l.start_voice(&opts)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeVoiceStop(
    mut env: JNIEnv,
    _thiz: JObject,
    disposition: JString,
) -> jboolean {
    let disp = get_str(&mut env, &disposition);
    if link_opt().is_some_and(|l| l.stop_voice(&disp)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeVoiceCommand(
    mut env: JNIEnv,
    _thiz: JObject,
    cmd_json: JString,
) -> jboolean {
    let cmd = get_str(&mut env, &cmd_json);
    if link_opt().is_some_and(|l| l.send_voice_command(&cmd)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativeVoiceSendPcm(
    env: JNIEnv,
    _thiz: JObject,
    pcm: JByteArray,
) {
    if pcm.is_null() {
        return;
    }
    if let (Some(l), Ok(bytes)) = (link_opt(), env.convert_byte_array(&pcm)) {
        l.send_voice_pcm(&bytes);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativePhoneMicStart(
    _env: JNIEnv,
    _thiz: JObject,
    sample_rate_hz: jint,
) -> jboolean {
    let hz = u32::try_from(sample_rate_hz).unwrap_or(24_000);
    if link_opt().is_some_and(|l| l.start_phone_mic(hz)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativePhoneMicStop(
    _env: JNIEnv,
    _thiz: JObject,
) -> jboolean {
    if link_opt().is_some_and(|l| l.stop_phone_mic()) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_prabhat_hyperdeck_plugin_HyperDeckNative_nativePhoneMicSendPcm(
    env: JNIEnv,
    _thiz: JObject,
    pcm: JByteArray,
) {
    if pcm.is_null() {
        return;
    }
    if let (Some(l), Ok(bytes)) = (link_opt(), env.convert_byte_array(&pcm)) {
        l.send_phone_mic_pcm(&bytes);
    }
}

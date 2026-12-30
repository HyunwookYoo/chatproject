pub mod api;
#[cfg(target_os = "android")]
mod android_jni;
mod convert;
#[cfg_attr(not(any(target_os = "android", target_os = "ios", target_os = "macos")), allow(dead_code))]
mod device_log;
mod frb_generated;
mod global;
mod native;
pub mod platform_keys;

uniffi::setup_scaffolding!();

uniffi::setup_scaffolding!();

#[cfg_attr(unix, path = "native.rs")]
pub mod platform;

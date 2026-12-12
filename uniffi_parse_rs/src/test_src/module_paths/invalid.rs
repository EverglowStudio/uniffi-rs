#[cfg(feature = "missing")]
#[cfg_attr(unix, path = "missing.rs")]
pub mod platform;

#[cfg(feature = "duplicate")]
#[path = "platform.rs"]
#[cfg_attr(unix, path = "native.rs")]
pub mod platform;

#[cfg(feature = "nonliteral")]
#[cfg_attr(unix, path = concat!("native", ".rs"))]
pub mod platform;

#[cfg(feature = "cycle")]
#[cfg_attr(unix, path = "./invalid.rs")]
pub mod platform;

#[cfg(feature = "missing_default")]
#[cfg_attr(windows, path = "platform.rs")]
pub mod absent;

#![cfg_attr(
    feature = "desktop",
    cfg(any(target_os = "macos", target_os = "linux"))
)]

uniffi::setup_scaffolding!();

#[cfg(unix)]
type Word = u64;
#[cfg(not(unix))]
type Word = u16;

#[cfg(windows)]
use std::primitive::u16 as Code;
#[cfg(not(windows))]
use std::primitive::u32 as Code;

#[cfg(windows)]
#[derive(uniffi::Record)]
pub struct Response {
    pub code: Code,
}

#[cfg(not(windows))]
#[derive(uniffi::Record)]
pub struct Response {
    pub code: Code,
    #[cfg(target_family = "unix")]
    pub native: bool,
}

#[uniffi::export]
pub fn response(input: Word) -> Response {
    Response {
        code: input as Code,
        #[cfg(target_family = "unix")]
        native: true,
    }
}

#[cfg_attr(unix, cfg_attr(feature = "api", uniffi::export(name = "native")))]
pub fn optional_export() {}

#[cfg_attr(feature = "api", cfg(not(windows)))]
#[uniffi::export]
pub fn portable() {}

#[cfg(all(
    target_vendor = "apple",
    target_os = "macos",
    target_env = "",
    target_abi = ""
))]
#[uniffi::export]
pub fn darwin() {}

#[cfg(all(target_os = "ios", target_abi = "macabi"))]
#[uniffi::export]
pub fn catalyst() {}

#[cfg(all(
    windows,
    target_family = "windows",
    target_arch = "x86",
    target_env = "msvc"
))]
#[uniffi::export]
pub fn win32() {}

#[cfg(all(
    target_family = "wasm",
    target_pointer_width = "32",
    target_endian = "little"
))]
#[uniffi::export]
pub fn wasm() {}

#[cfg_attr(not(unix), cfg(any()))]
pub mod posix {
    #[uniffi::export]
    pub fn posix_only() {}
}

#[cfg(feature = "unused")]
uniffi::include_scaffolding!("disabled");

#[cfg(test)]
mod tests {
    #[uniffi::export]
    pub fn test_only() {}
}

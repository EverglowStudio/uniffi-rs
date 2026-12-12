uniffi::setup_scaffolding!();

#[uniffi::export]
pub fn bump(view: &mut [u8]) -> u32 {
    for byte in view.iter_mut() {
        *byte = byte.wrapping_add(1);
    }
    view.len() as u32
}

#[uniffi::export]
pub fn overlap(first: &mut [u8], second: &mut [u8], read: &[u8]) -> Vec<u8> {
    first.fill(10);
    let mut result = second.to_vec();
    second.fill(20);
    result.extend_from_slice(read);
    result
}

#[derive(Debug, uniffi::Error)]
pub enum WriteError {
    Rejected,
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for WriteError {}

#[derive(uniffi::Object)]
pub struct ByteWriter;

#[uniffi::export]
impl ByteWriter {
    #[uniffi::constructor]
    pub fn new() -> Self {
        Self
    }

    pub fn write(&self, view: &mut [u8], fail: bool) -> Result<(), WriteError> {
        if let Some(first) = view.first_mut() {
            *first ^= 0xff;
        }
        if fail {
            return Err(WriteError::Rejected);
        }
        Ok(())
    }
}

#[uniffi::export(foreign)]
pub trait ByteCallback: Send + Sync {
    fn observe(&self) -> u32;
}

#[uniffi::export(callback(
    path = "argument[0]",
    retention = "scoped",
    threading = "calling_thread",
    reentrancy = "allowed"
))]
pub fn reenter(callback: std::sync::Arc<dyn ByteCallback>, view: &mut [u8]) -> u32 {
    view.fill(42);
    let seen = callback.observe();
    if let Some(last) = view.last_mut() {
        *last = 43;
    }
    seen
}

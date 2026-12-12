use crate::platform::host::aliases::Word;

#[uniffi::export]
pub fn native(value: Word) -> Word {
    value
}

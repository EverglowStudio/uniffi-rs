uniffi::setup_scaffolding!();

macro_rules! unit_enum {
    ($name:ident) => {
        #[derive(uniffi::Enum)]
        pub enum $name {
            One,
        }
    };
}

unit_enum!(Generated);

#[uniffi::export]
pub fn echo(input: Generated) -> Generated {
    input
}

#[derive(uniffi::Record)]
struct Invalid { future: rust_runtime::BoxFuture<'static, u32> }
uniffi::setup_scaffolding!();
fn main() {}

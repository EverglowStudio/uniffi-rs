use std::sync::Arc;

uniffi::setup_scaffolding!();

#[uniffi::export(foreign)]
pub trait Reply: Send + Sync {
    fn deliver(&self, value: String);
}

#[derive(uniffi::Object)]
#[uniffi(name = "Bridge")]
pub struct Transport;

#[uniffi::export(name = "Bridge")]
impl Transport {
    #[uniffi::constructor(
        name = "open",
        callback(path = "argument[0]", retention = scoped, threading = calling_thread, reentrancy = forbidden),
    )]
    pub fn new(reply: Arc<dyn Reply>) -> Arc<Self> {
        reply.deliver("open".into());
        Arc::new(Self)
    }

    #[uniffi::method(
        name = "callback",
        callback(path = "argument[2]", retention = retained, threading = may_cross_thread, reentrancy = allowed),
    )]
    pub fn send(&self, ticket: String, value: String, reply: Arc<dyn Reply>) {
        reply.deliver(format!("{ticket}: {value}"));
    }

    // The enclosing export macro sees cfg_attr before its arguments are expanded.
    #[cfg_attr(unix, uniffi::method(
        name = "renamed",
        callback(path = "argument[0]", retention = retained, threading = may_cross_thread, reentrancy = allowed),
    ))]
    pub fn conditional(&self, reply: Arc<dyn Reply>) {
        reply.deliver("conditional".into());
    }
}

#[uniffi::export(rust, foreign)]
pub trait Handler: Send + Sync {
    #[uniffi::method(
        name = "handle",
        callback(path = "argument[0]", retention = retained, threading = may_cross_thread, reentrancy = allowed),
    )]
    fn notify(&self, reply: Arc<dyn Reply>);
}

#[cfg_attr(unix, uniffi::export(
    name = "roundtrip",
    callback(path = "argument[0].item", retention = "scoped", threading = "calling_thread", reentrancy = "forbidden"),
    callback(path = "return.item", retention = retained, threading = may_cross_thread, reentrancy = allowed),
))]
pub fn echo(handlers: Vec<Arc<dyn Handler>>) -> Vec<Arc<dyn Handler>> {
    handlers
}

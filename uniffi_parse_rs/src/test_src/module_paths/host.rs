// An explicit path in host.rs resolves beside the source file.
#[cfg_attr(unix, cfg_attr(target_family = "unix", path = "types.rs"))]
pub mod aliases;

pub mod inline {
    #[path = "api"]
    pub mod interface {
        #[path = "call.rs"]
        pub mod functions;
    }
}

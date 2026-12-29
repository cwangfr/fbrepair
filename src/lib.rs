pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(windows)]
pub mod fb;
#[cfg(windows)]
pub mod runtime;
#[cfg(windows)]
pub mod worker;

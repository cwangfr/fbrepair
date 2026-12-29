// 测试用的注入点绝不能进入交付的 exe。
#[cfg(all(feature = "test-hooks", not(debug_assertions)))]
compile_error!("test-hooks 只能用于调试构建");

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod census;
pub mod header;
pub mod pointer;
pub mod rawpage;

#[cfg(windows)]
pub mod fb;
#[cfg(windows)]
pub mod gui;
#[cfg(windows)]
pub mod repair;
#[cfg(windows)]
pub mod runtime;
#[cfg(windows)]
pub mod salvage;
#[cfg(windows)]
pub mod worker;

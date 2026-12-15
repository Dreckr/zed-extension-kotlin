#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
#[allow(unused_imports)]
pub use unix::spawn_parent_monitor;
#[cfg(windows)]
#[allow(unused_imports)]
pub use windows::spawn_parent_monitor;

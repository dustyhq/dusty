use super::Sink;

#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
#[path = "output/pipe.rs"]
mod platform;

#[cfg(any(target_os = "macos", target_os = "windows"))]
#[path = "output/native.rs"]
mod platform;

#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    target_os = "macos",
    target_os = "windows"
)))]
mod platform {
    pub(super) fn open() -> Option<Box<dyn super::Sink>> {
        None
    }
}

pub(super) fn open() -> Option<Box<dyn Sink>> {
    platform::open()
}

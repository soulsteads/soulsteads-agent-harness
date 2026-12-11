//! Landlock confinement is a Linux kernel feature.

use std::{io, os::fd::RawFd, path::Path};

pub const MIN_ABI: i32 = 4;

pub fn landlock_abi() -> Option<i32> {
    None
}

pub enum Ruleset {}

impl Ruleset {
    pub fn describe(&self, _writable: usize) -> String {
        match *self {}
    }

    pub fn new(_writable_dirs: &[&Path], _deny_network: bool) -> io::Result<Self> {
        Err(unavailable())
    }

    pub fn raw_fd(&self) -> RawFd {
        match *self {}
    }

    /// Refuse to apply a Landlock ruleset on an unsupported kernel.
    ///
    /// # Safety
    /// The Linux implementation requires a live Landlock descriptor.
    pub unsafe fn restrict_self_raw(_fd: RawFd) -> io::Result<()> {
        Err(unavailable())
    }
}

fn unavailable() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "Landlock requires Linux")
}

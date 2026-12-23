//! Files, folders and programs of the operating system: `big-os-kit` on Linux,
//! its few functions BigLace calls written over the standard library elsewhere.

#[cfg(target_os = "linux")]
pub use big_os_kit::{file_io, random, settings, storage, subprocess};

#[cfg(not(target_os = "linux"))]
mod portable;
#[cfg(not(target_os = "linux"))]
pub use portable::{file_io, random, storage, subprocess};

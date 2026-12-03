//! Isolate the allocation observer from the library test executable.
// The same committed adapter source is measured without exposing test hooks
// or adding a dependency between the checked machine and the runtime.
#[cfg(target_os = "linux")]
#[path = "../../../test-support/filesystem_stream_owned.rs"]
mod census;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../src/fs_stream_host.rs"]
mod host;

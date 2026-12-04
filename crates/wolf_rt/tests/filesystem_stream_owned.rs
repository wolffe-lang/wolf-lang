//! Isolate the capped Linux allocation observer from library test allocators.
#![cfg(target_os = "linux")]
// The same committed adapter source is measured without exposing test hooks
// or adding a dependency between the checked machine and the runtime.
#[path = "../../../test-support/filesystem_stream_owned.rs"]
mod census;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../src/fs_stream_host.rs"]
mod host;

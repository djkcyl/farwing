//! Runtime-loaded VA-API declarations from libva 2.24.1. See generate.sh and LICENSE.
#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]
#![allow(clippy::all, reason = "generated libva ABI bindings")]

mod drm;
mod va;

pub use drm::LibVaDrm;
pub use va::*;

//! The network and file guards (AGE-2571): the product's defence against an
//! agent tricked into calling an internal address or writing outside its
//! workspace. No unsafe code is allowed here.
#![forbid(unsafe_code)]

pub mod filesystem_service;
pub mod http_client;
pub mod no_follow_write;
pub mod path_validator;
pub mod process;
pub mod ssrf_guard;

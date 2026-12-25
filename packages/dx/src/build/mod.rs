//! The core build module for `dx`, enabling building, bundling, and runtime hot-patching of Rust
//! applications. This module defines the entire end-to-end build process, including bundling for
//! all major platforms including Mac, Windows, Linux, iOS, Android, and WebAssembly.
//!
//! The bulk of the builder code is contained within the [`request`] module which establishes the
//! arguments and flow of the build process. The [`context`] module contains the context for the build
//! including status updates and build customization. The [`patch`] module contains the logic for
//! hot-patching Rust code through binary analysis and a custom linker. The [`builder`] module contains
//! the management of the ongoing build and methods to open the build as a running app.

// Platform-specific build code
mod android;
mod android_host;
mod apple;
mod web;
mod windows;

mod assets;
mod body_edits;
mod builder;
mod context;
mod held_files;
mod link;
mod near_crates;
mod patch;
mod patch_session;
mod renderer;
mod request;
mod shapes;
mod statics;
mod steady_lines;

pub(crate) use android::AndroidTools;
pub(crate) use assets::*;
pub(crate) use body_edits::*;
pub(crate) use builder::*;
pub(crate) use context::*;
pub(crate) use held_files::*;
pub(crate) use near_crates::*;
pub(crate) use patch::*;
pub(crate) use patch_session::*;
pub(crate) use request::*;
pub(crate) use shapes::*;
pub(crate) use steady_lines::*;

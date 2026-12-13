//! Shared data model and traits for Recorder.
//!
//! Every other crate depends on this one. Keep it free of heavy dependencies.

pub mod media;
pub mod process;
pub mod scene;
pub mod settings;
pub mod source;

pub use media::*;
pub use scene::*;
pub use settings::*;
pub use source::*;

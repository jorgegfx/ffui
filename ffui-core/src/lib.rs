//! ffui-core: all FFmpeg UI logic, no UI code.
//!
//! `locator` → `capabilities` → `probe` → `resolver` → `runner`, driven per file by `queue`.

pub mod analysis;
pub mod jobfile;
pub mod preview;
pub mod aspect;
pub mod capabilities;
pub mod diagnostics;
pub mod encoders;
pub mod locator;
pub mod probe;
pub mod process;
pub mod profiles;
pub mod queue;
pub mod resolver;
pub mod runner;
pub mod settings;
pub mod steps;
pub mod thumbnail;
pub mod verify;

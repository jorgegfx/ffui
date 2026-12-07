//! ffui-core: all FFmpeg UI logic, no UI code.
//!
//! `locator` → `capabilities` → `probe` → `resolver` → `runner`.

pub mod capabilities;
pub mod encoders;
pub mod locator;
pub mod probe;
pub mod process;
pub mod profiles;
pub mod resolver;
pub mod runner;
pub mod verify;

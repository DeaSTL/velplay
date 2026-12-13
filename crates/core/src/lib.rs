//! The parts of velplay every front end shares: the pluggable music backend
//! abstraction and domain model, audio playback and the play queue, signing in,
//! and the protocol and command dispatch a running player is controlled by.

mod audio;
mod catalog;
mod credentials;
mod stream;

pub mod backend;
pub mod config;
pub mod control;
pub mod covers;
pub mod engine;
pub mod library;
pub mod login;
pub mod model;
pub mod omni;
pub mod queue;

pub use crate::backend::OmniProfileInfo;
pub use crate::model::ItemSource;
#[cfg(feature = "backend-jellyfin")]
pub mod jellyfin;
#[cfg(feature = "backend-local")]
pub mod local;
#[cfg(feature = "backend-plex")]
pub mod plex;
#[cfg(feature = "backend-radio")]
pub mod radio;
#[cfg(feature = "backend-subsonic")]
pub mod subsonic;
#[cfg(feature = "backend-ytmusic")]
pub mod ytmusic;

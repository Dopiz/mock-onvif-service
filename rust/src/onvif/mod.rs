//! ONVIF Device + Media services.
//!
//! `soap` renders the responses (pure functions); `server` serves them, one
//! listener per camera, all inside this process.

pub mod server;
pub mod soap;

pub use server::OnvifServers;
pub use soap::OnvifContext;

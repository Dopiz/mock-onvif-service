//! Mock ONVIF camera service.
//!
//! One process: REST/Web UI on `SERVER_PORT`, one in-process ONVIF listener
//! per camera, and one FFmpeg child per stream pushing to mediamtx.

pub mod api;
pub mod app;
pub mod cleaner;
pub mod config;
pub mod db;
pub mod error;
pub mod ffmpeg;
pub mod ipnet;
pub mod lifecycle;
pub mod onvif;
pub mod ports;
pub mod registry;
pub mod rollback;
pub mod rotlog;
pub mod schemas;
pub mod supervisor;
pub mod transcoder;
pub mod util;
pub mod watchdog;

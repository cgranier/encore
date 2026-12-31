//! Encore: session save and restore for Hyprland on Omarchy.
//!
//! The library holds everything the CLI and the UI share: the Hyprland IPC
//! client, the layout model, on-disk storage, and the capture/restore logic.

pub mod agent;
pub mod browser;
pub mod busy;
pub mod capture;
pub mod config;
pub mod desktop;
pub mod doctor;
pub mod editor;
pub mod gecko;
pub mod guard;
pub mod herdr;
pub mod hypr;
pub mod mode_memory;
pub mod model;
pub mod new_window;
pub mod preflight;
pub mod profile;
pub mod quit;
pub mod restore;
pub mod store;
pub mod terminal;
pub mod tiling;
pub mod update;
pub mod watch;

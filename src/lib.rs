//! Storely: install and update every Windows app, without the jams.

pub mod admin;
pub mod app;
pub mod background;
pub mod browse;
pub mod catalog;
pub mod debloat;
pub mod download;
pub mod engine;
pub mod error;
pub mod fe3;
pub mod health;
pub mod helper;
#[allow(non_snake_case, non_camel_case_types, non_upper_case_globals, dead_code, clippy::all)]
pub mod installcontrol;
pub mod links;
pub mod log;
pub mod net;
pub mod paths;
pub mod pages;
pub mod perms;
pub mod pics;
pub mod queue;
pub mod records;
pub mod secure;
pub mod settings;
pub mod storequeue;
pub mod tasks;
pub mod unjam;
pub mod updater;
pub mod view;
pub mod volumes;
pub mod win;
pub mod winapps;
pub mod winget;
pub mod wpm;

//! The browser, minus the window.
//!
//! Tabs, navigation, session history mirroring, session save/restore, downloads,
//! bookmarks queries and address parsing belong here — everything a frontend needs to
//! decide *what* to show, with no opinion about *how*. Nothing in this crate may depend
//! on GTK, egui, winit or any other toolkit; that constraint is the whole point.

pub mod activity;
pub mod address_parser;
pub mod beacon;
pub mod build_info;
pub mod cli;
pub mod command;
pub mod devtools;
pub mod dive;
pub mod dns_question;
pub mod download;
pub mod engine;
pub mod error_page;
pub mod event;
pub mod export;
pub mod isolation;
pub mod locale;
pub mod not_found_page;
pub mod origins;
pub mod page_report;
pub mod pane;
pub mod paths;
pub mod platform;
pub mod processes;
pub mod search;
pub mod session;
pub mod settings;
#[cfg(test)]
mod settings_audit;
pub mod settings_dns;
pub mod settings_layout;
pub mod source_page;
pub mod startup;
pub mod state;
pub mod tab;
pub mod timeline;

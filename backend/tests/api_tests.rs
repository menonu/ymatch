// Integration tests, split into per-domain modules (see #375).
// This file is the single test-binary entry; the modules below are
// subdirectories and are NOT promoted to separate test binaries.

mod admin;
mod auth_users;
mod common;
mod event_members;
mod event_views;
mod events;
mod favorites;
mod group_members;
mod groups;
mod images;
mod inventory_projection;
mod match_lifecycle;
mod matcher;
mod merch_inventory;
mod notifications;
mod push;
mod rbac;
mod system;
mod trades;

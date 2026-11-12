//! Erno Core - Shared infrastructure
//!
//! This crate provides reusable components that can be shared across
//! multiple applications, including job processing, configuration,
//! and other common utilities.

#![allow(missing_docs)]

// Modules will be added as we migrate functionality

pub mod account;
pub mod admin;
pub mod admin_events;
pub mod api;
pub mod app;
pub mod app_info;
pub mod auth;
pub mod billing;
pub mod boot;
pub mod cli;
pub mod commands;
pub mod config;
pub mod database;
pub mod dev;
pub mod email_templates;
pub mod emails;
pub mod environment;
pub mod error_reporting;
pub mod health;
pub mod job_queue;
pub mod jobs;
pub mod mailer;
pub mod metrics;
pub mod password;
pub mod policy;
pub mod rate_limiting;
pub mod router;
pub mod setup_tracing;
pub mod share;
pub mod shutdown;
pub mod storage;
pub mod sync;
pub mod token;
pub mod tracing_otel;
pub mod web_app;
pub mod websocket;

#[cfg(any(test, feature = "test-utils"))]
pub mod tests;

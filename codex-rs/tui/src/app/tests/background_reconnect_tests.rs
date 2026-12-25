#![cfg(test)]

//! Recovery of a daemon that disconnects while Cloud owns the selected editor.

use super::*;
use crate::app::backend_sessions::BackendSessions;
use crate::app::backend_sessions::BackendUpdate;
use crate::app::view_navigation::Direction;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::ChannelClient;
use pretty_assertions::assert_eq;

//! Mumbot: headless bots that are ordinary Mumble clients built on `mumble-client-protocol`, so they
//! work against any unmodified standard Mumble server.
//!
//! [`Bot`] is the shared core (connect, persistent certificate, waiting on server state). Built on
//! it: the production [`modules`] ([`webhook`], [`peer`], [`history`], [`music`] and [`plugins`]) that share one connection, and, with
//! the `tester` feature, the scripted test bot behind the `mumbot` CLI subcommands (chat, state,
//! ACL helpers, `expect` checks) with voice in `voice`, used by Mumcord's E2E and smoke tests.

#[cfg(feature = "tester")]
mod acl;
pub mod avatar;
mod bot;
pub mod cert;
pub mod checks;
pub mod env;
pub mod hello;
pub mod history;
pub mod modules;
pub mod music;
pub mod peer;
pub mod plugins;
#[cfg(feature = "tester")]
pub mod samples;
pub mod shutdown;
#[cfg(feature = "tester")]
pub mod voice;
pub mod voice_out;
pub mod voice_settings;
pub mod webhook;

#[cfg(feature = "tester")]
pub use bot::Moderation;
pub use bot::{Bot, BotConfig, DEFAULT_TIMEOUT};
#[cfg(feature = "tester")]
pub use checks::{MessageCheck, UserCheck};
pub use modules::Module;
pub use mumble_client_protocol as protocol;

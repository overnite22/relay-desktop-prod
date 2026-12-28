//! Data layer of the native Relay desktop client: a shared model, the
//! [`DataSource`] trait and its two implementations (local encrypted
//! database, paired Relay server).

pub mod admin;
pub mod backup;
pub mod cast;
pub mod charset;
pub mod command;
pub mod conn;
pub mod credhistory;
pub mod guac;
pub mod highlight;
pub mod history;
pub mod imports;
pub mod inventory;
pub mod layout;
pub mod local;
pub mod markdown;
pub mod model;
pub mod moves;
pub mod nettools;
pub mod organize;
pub mod pairing;
pub mod passgen;
pub mod probe;
pub mod rdmimport;
pub mod reach;
pub mod route;
pub mod server;
pub mod sftp;
pub mod snippets;
pub mod source;
pub mod ssh;
pub mod termsel;
pub mod termtheme;
pub mod tlscert;
pub mod totp;
pub mod tunnel;
pub mod update;
pub mod vault;
pub mod wake;
pub mod webfill;

pub use credhistory::CredentialVersion;
pub use history::Recycle;
pub use local::LocalSource;
pub use model::*;
pub use server::ServerSource;
pub use source::{effective_credential, DataSource, Error, Result};

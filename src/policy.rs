//! This machine's own switch. Only local processes write the file; the server has no way
//! to change it, and a missing or damaged file means closed.
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{load, store};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    /// Whether commands, terminals, SSH and process lists are answered at all.
    pub remote: bool,
    /// The loopback port offered to SSH tunnels; 22 if not given. Never another host.
    pub ssh_port: Option<u16>,
}

impl Policy {
    pub fn read(home: &Path) -> Self {
        load(&home.join("policy.json")).unwrap_or_default()
    }
    pub fn save(&self, home: &Path) -> Result<()> {
        store(&home.join("policy.json"), self)
    }
}

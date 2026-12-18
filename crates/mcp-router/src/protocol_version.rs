use std::fmt::{self, Display};

use crate::error::McpRouterError;

#[derive(Debug)]
pub enum ProtocolVersion {
    V2024_11_05,
    V2025_03_26,
    V2025_06_18,
}

impl ProtocolVersion {
    /// The latest version this server implements.
    pub const LATEST: Self = Self::V2025_06_18;

    /// Pick the version to answer an `initialize` request with.
    ///
    /// Per the [spec](https://modelcontextprotocol.io/specification/2025-06-18/basic/lifecycle#version-negotiation),
    /// the server responds with the client's version if it supports it. Otherwise (for example,
    /// when the client is newer than this server), it responds with another version it supports,
    /// preferably its latest, and lets the client decide whether to continue.
    pub fn negotiate(requested: Option<&str>) -> Self {
        requested
            .and_then(|requested| Self::try_from(requested).ok())
            .unwrap_or(Self::LATEST)
    }
}

impl Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V2024_11_05 => write!(f, "2024-11-05"),
            Self::V2025_03_26 => write!(f, "2025-03-26"),
            Self::V2025_06_18 => write!(f, "2025-06-18"),
        }
    }
}

impl TryFrom<&str> for ProtocolVersion {
    type Error = McpRouterError;
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "2024-11-05" => Ok(Self::V2024_11_05),
            "2025-03-26" => Ok(Self::V2025_03_26),
            "2025-06-18" => Ok(Self::V2025_06_18),
            _ => Err(McpRouterError::InvalidProtocolVersion(s.to_string())),
        }
    }
}

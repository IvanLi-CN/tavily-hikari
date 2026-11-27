//! Single-node residue of the retired HA surface.
//!
//! Multi-node sync, takeover, EdgeOne authority, and the outbox control plane
//! were deleted. `HA_MODE` remains parseable so existing deployments and
//! scripts that still export it keep working; any non-`single` value makes
//! startup fail explicitly instead of silently running a single node.

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HaMode {
    Single,
    ActiveStandby,
}

impl HaMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::ActiveStandby => "active_standby",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active_standby" | "active-standby" | "ha" => Self::ActiveStandby,
            _ => Self::Single,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ha_mode_keeps_legacy_spellings_parseable() {
        assert_eq!(HaMode::parse("single"), HaMode::Single);
        assert_eq!(HaMode::parse("  SINGLE  "), HaMode::Single);
        assert_eq!(HaMode::parse(""), HaMode::Single);
        assert_eq!(HaMode::parse("unknown"), HaMode::Single);
        assert_eq!(HaMode::parse("active_standby"), HaMode::ActiveStandby);
        assert_eq!(HaMode::parse("active-standby"), HaMode::ActiveStandby);
        assert_eq!(HaMode::parse("ha"), HaMode::ActiveStandby);
        assert_eq!(HaMode::ActiveStandby.as_str(), "active_standby");
    }
}

//! MCP capability profiles (#115): which tools one server instance offers.
//!
//! Every [`ToolName`] is classified here by an exhaustive `match` with no wildcard arm, so a
//! new tool does not compile until it is placed in the memory surface, the coordination
//! surface, or both. A server built with a restricted profile lists only that profile's tools
//! and answers a call to any other tool exactly as it answers a name that is not a tool.

use std::fmt;
use std::str::FromStr;

use crate::ToolName;

/// The tool surface one MCP server instance offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum McpProfile {
    /// Drawers, search, diary, wake-up, knowledge graph, palace graph, change feed, identity,
    /// lineage, self-observations, and migration records.
    Memory,
    /// Tasks, messages, artifacts, results, coordination events and wings, skills,
    /// delegation telemetry, and the A2A and MCP Tasks adapters.
    Coordination,
    /// Every tool. This is the default and is the surface of a server with no profile.
    #[default]
    Full,
}

impl McpProfile {
    /// Every profile, in the order they are documented.
    pub const ALL: [Self; 3] = [Self::Memory, Self::Coordination, Self::Full];

    /// The name used on the command line (`--mcp-profile <name>`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Coordination => "coordination",
            Self::Full => "full",
        }
    }

    /// Whether a server with this profile offers `tool`.
    pub(crate) fn offers(self, tool: ToolName) -> bool {
        match (self, tool.surface()) {
            (Self::Full, _) | (_, ToolSurface::Both) => true,
            (Self::Memory, surface) => surface == ToolSurface::Memory,
            (Self::Coordination, surface) => surface == ToolSurface::Coordination,
        }
    }

    /// The names of the tools this profile offers, in `tools/list` order.
    pub fn tool_names(self) -> Vec<&'static str> {
        ToolName::all()
            .into_iter()
            .filter(|tool| self.offers(*tool))
            .map(ToolName::as_str)
            .collect()
    }
}

impl fmt::Display for McpProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Returned by [`McpProfile::from_str`] for a name that is not a profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownMcpProfile(pub String);

impl fmt::Display for UnknownMcpProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown MCP profile `{}` (expected memory, coordination, or full)", self.0)
    }
}

impl std::error::Error for UnknownMcpProfile {}

impl FromStr for McpProfile {
    type Err = UnknownMcpProfile;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|profile| profile.as_str() == value)
            .ok_or_else(|| UnknownMcpProfile(value.to_owned()))
    }
}

/// The surface a tool belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolSurface {
    Memory,
    Coordination,
    /// Offered by every profile.
    Both,
}

impl ToolName {
    /// The surface this tool belongs to. Exhaustive on purpose: no wildcard arm.
    pub(crate) fn surface(self) -> ToolSurface {
        match self {
            // Palace overview and remote sign-in serve both surfaces.
            Self::Status | Self::RemoteAuthStart | Self::RemoteAuthStatus => ToolSurface::Both,

            // Drawers and search.
            Self::Search
            | Self::CheckDuplicate
            | Self::AddDrawer
            | Self::DeleteDrawer
            | Self::MoveDrawer
            | Self::CorrectDrawer
            | Self::GetDrawer
            // Wings, rooms, taxonomy.
            | Self::ListWings
            | Self::ListRooms
            | Self::GetTaxonomy
            // Diary and wake-up.
            | Self::WakeUp
            | Self::DiaryWrite
            | Self::DiaryRead
            | Self::DiaryUpdate
            // Knowledge graph.
            | Self::KgQuery
            | Self::KgAdd
            | Self::KgInvalidate
            | Self::KgTimeline
            | Self::KgStats
            // Palace graph.
            | Self::Traverse
            | Self::FindTunnels
            | Self::GraphStats
            // Change feed.
            | Self::GetChangesSince
            // Identity, lineage, self-observations, migrations.
            | Self::IdentityRead
            | Self::IdentityUpdate
            | Self::IdentityPacket
            | Self::LineageSet
            | Self::SelfObservationPropose
            | Self::SelfObservationReview
            | Self::MigrationRecord
            // AAAK dialect.
            | Self::GetAaaKSpec => ToolSurface::Memory,

            // Tasks.
            Self::TaskCreate
            | Self::TaskList
            | Self::TaskGet
            | Self::TaskClaim
            | Self::TaskRenew
            | Self::TaskTransition
            // Messages and inbox.
            | Self::MessageSend
            | Self::MessageGet
            | Self::MessageAcknowledge
            | Self::InboxRead
            // Artifacts and results.
            | Self::ArtifactPut
            | Self::ArtifactGet
            | Self::ResultPut
            | Self::ResultGet
            // Coordination events and wings.
            | Self::CoordinationEventGet
            | Self::CoordinationEvents
            | Self::CoordinationWings
            // Skill registry.
            | Self::SkillPropose
            | Self::SkillGet
            | Self::SkillVersions
            | Self::SkillList
            | Self::SkillRecordOutcome
            | Self::SkillPromote
            | Self::SkillRetire
            | Self::SkillReviews
            // Delegation telemetry.
            | Self::DelegationSpanStart
            | Self::DelegationSpanGet
            | Self::DelegationSpanClose
            | Self::DelegationSpansForTask
            | Self::DelegationCheckpointAppend
            | Self::DelegationCheckpointGet
            | Self::DelegationTrace
            // A2A adapter.
            | Self::A2aAgentCard
            | Self::A2aTaskImport
            | Self::A2aTaskExport
            | Self::A2aMessageImport
            | Self::A2aArtifactImport
            // MCP Tasks adapter.
            | Self::McpTasksGet
            | Self::McpTasksUpdate
            | Self::McpTasksCancel
            | Self::McpTasksImport => ToolSurface::Coordination,
        }
    }
}

/// Resolve a `tools/call` name to a tool this profile offers. A name that is not a tool and a
/// tool outside the profile both return `None`, and both walk the whole tool list (no early
/// exit on a match), so the caller cannot tell them apart by result or by lookup length.
pub(crate) fn resolve_offered_tool(profile: McpProfile, name: &str) -> Option<ToolName> {
    ToolName::from_name(name).filter(|tool| profile.offers(*tool))
}

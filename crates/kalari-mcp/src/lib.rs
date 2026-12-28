mod audit;
mod drift;
pub mod elicitation;
pub mod inspect;
pub mod launcher;
pub mod naming;
pub mod redactor;
pub mod server;
mod skills;
mod stderr;

pub use stderr::StderrSink;

use rmcp::model::ProtocolVersion;

/// Default MCP protocol version targeted by Kalari v1.
pub const MCP_PROTOCOL_VERSION: &str = "2025-11-25";

/// Supported MCP protocol versions (legacy stateful 2025-xx and stateless 2026-07-28).
pub const SUPPORTED_PROTOCOL_VERSIONS: &[ProtocolVersion] = &[
    ProtocolVersion::V_2025_06_18,
    ProtocolVersion::V_2025_11_25,
    ProtocolVersion::V_2026_07_28,
];

/// Maximum exposed `<server>__<tool>` length (leaves headroom for agent prefixes
/// like `mcp__kalari__` within 64-character model tool-name limits).
pub const MAX_EXPOSED_TOOL_NAME_LEN: usize = 48;

/// Maximum upstream tool response payload size in bytes (4 MiB).
pub const MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

/// MCP protocol version targeted by Kalari v1.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

/// Maximum exposed `<server>__<tool>` length (leaves headroom for agent prefixes
/// like `mcp__kalari__` within 64-character model tool-name limits).
pub const MAX_EXPOSED_TOOL_NAME_LEN: usize = 48;

/// Maximum upstream tool response payload size in bytes (4 MiB).
pub const MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

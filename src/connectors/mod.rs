//! Connector support: pure data and wire parsing for vendor APIs (no credentials, no I/O).
//! Real transport goes through MCP servers (see `mcp_client`); these modules classify what comes back.
pub mod github;

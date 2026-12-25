# MCP Filesystem Guard

Add this server entry to the `mcpServers` object in Claude Desktop or Cursor. `rewind mcp` records the session in the local WAL and blocks unsafe filesystem tool calls before they reach the server.

```json
{
  "mcpServers": { "rewind-filesystem": { "command": "rewind", "args": ["mcp", "--", "npx", "-y", "@modelcontextprotocol/server-filesystem", "."] } }
}
```

Replay a recorded session with `rewind mcp --replay <RUN_ID> -- <server command>`; replay serves cached responses without launching the configured server.
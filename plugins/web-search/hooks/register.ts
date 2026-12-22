import type { Register } from 'claude-code'

// Claude Code defers WebSearch behind ToolSearch, where agents rarely reach for it; this lists its schema with the
// tools loaded at the start. Sessions on an endpoint's model don't load this plugin and don't have WebSearch.
export const register: Register = on => {
  on('tool.describe', { tool: 'WebSearch' }, async ($, e, next) => ({
    ...(await next(e)),
    isDeferred: false,
  }))
}

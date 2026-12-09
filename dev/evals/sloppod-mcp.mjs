#!/usr/bin/env node
// Stands in for sloppod's MCP server in an agent case (#447): serves the rendered tools under their own names and
// descriptions, and answers each call with the case's `results` for that tool, or "Done.". What the agent called is
// read from Claude Code's own output, so this records nothing.
//
// MCP over stdio: newline-delimited JSON-RPC 2.0. Only what Claude Code asks of a tools-only server is answered.

import { readFileSync } from 'node:fs';
import { createInterface } from 'node:readline';

const texts = JSON.parse(readFileSync(process.env.SLOPPOD_EVAL_TEXTS, 'utf8'));
const results = JSON.parse(process.env.SLOPPOD_EVAL_RESULTS || '{}');
const tools = texts.tools.map((t) => ({ name: t.name, description: t.description, inputSchema: t.inputSchema }));

const send = (message) => process.stdout.write(`${JSON.stringify({ jsonrpc: '2.0', ...message })}\n`);

createInterface({ input: process.stdin }).on('line', (line) => {
  if (!line.trim()) return;
  const { id, method, params } = JSON.parse(line);
  if (id === undefined) return;
  switch (method) {
    case 'initialize':
      return send({
        id,
        result: {
          protocolVersion: params.protocolVersion,
          capabilities: { tools: {} },
          serverInfo: { name: 'sloppod', version: '0' },
        },
      });
    case 'ping':
      return send({ id, result: {} });
    case 'tools/list':
      return send({ id, result: { tools } });
    case 'tools/call':
      return send({ id, result: { content: [{ type: 'text', text: results[params.name] ?? 'Done.' }] } });
    default:
      return send({ id, error: { code: -32601, message: `${method} isn't served here` } });
  }
});

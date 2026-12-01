#!/usr/bin/env node
// Minimal Anthropic Messages API mock for driving the REAL `claude` binary
// without credentials or network: ANTHROPIC_BASE_URL=http://127.0.0.1:<port>
// ANTHROPIC_API_KEY=dummy. Every reply states what context the model saw, so
// fork/resume behaviour can be checked from the outside.
//
//   node tools/mock-anthropic/server.mjs [port]      (default 8787)
//
// Prompt switches: "TOOL:<cmd>" (to end of prompt) makes the model call Bash with <cmd> once;
// "SLOW" streams a long reply slowly (for interrupt tests).
import http from 'node:http';
import fs from 'node:fs';

const port = Number(process.argv[2] || process.env.PORT || 8787);
const log = process.env.MOCK_LOG;
let n = 0;

function userTexts(messages) {
  const out = [];
  for (const m of messages) {
    if (m.role !== 'user') continue;
    const c = typeof m.content === 'string' ? [{ type: 'text', text: m.content }] : m.content;
    for (const b of c) {
      if (b.type === 'text' && !b.text.startsWith('<system-reminder>')) out.push(b.text.replace(/\s+/g, ' ').slice(0, 40));
    }
  }
  return out;
}

function reply(body) {
  const msgs = body.messages || [];
  const last = msgs[msgs.length - 1];
  const lastHasToolResult = Array.isArray(last?.content) && last.content.some((b) => b.type === 'tool_result');
  const texts = userTexts(msgs);
  const lastText = texts[texts.length - 1] || '';
  const tool = /TOOL:(.+)$/.exec(lastText);
  n++;
  if (tool && !lastHasToolResult) {
    return { tool: { id: `toolu_mock${n}`, name: 'Bash', input: { command: tool[1], description: 'mock' } } };
  }
  const slow = lastText.includes('SLOW');
  const text = `Mock reply ${n}. I see ${texts.length} user texts: [${texts.join(' | ')}]`;
  return { text: slow ? text + ' tick'.repeat(200) : text, slow };
}

function sse(res, ev, data) { res.write(`event: ${ev}\ndata: ${JSON.stringify({ type: ev, ...data })}\n\n`); }

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

http.createServer((req, res) => {
  let raw = '';
  req.on('data', (d) => (raw += d));
  req.on('end', async () => {
    if (log) fs.appendFileSync(log, `${req.method} ${req.url} ${raw.slice(0, 20000)}\n`);
    if (!(req.method === 'POST' && req.url.startsWith('/v1/messages'))) {
      res.writeHead(200, { 'content-type': 'application/json' }); res.end('{}'); return;
    }
    let body = {}; try { body = JSON.parse(raw); } catch {}
    if (req.url.includes('count_tokens')) { res.writeHead(200, { 'content-type': 'application/json' }); res.end('{"input_tokens":100}'); return; }
    const r = reply(body);
    const id = `msg_mock${n}`;
    const usage = { input_tokens: 100, output_tokens: 20, cache_creation_input_tokens: 0, cache_read_input_tokens: 0 };
    const block = r.tool ? { type: 'tool_use', ...r.tool } : { type: 'text', text: r.text };
    const stop = r.tool ? 'tool_use' : 'end_turn';
    if (!body.stream) {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ id, type: 'message', role: 'assistant', model: body.model, content: [block], stop_reason: stop, stop_sequence: null, usage }));
      return;
    }
    res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' });
    sse(res, 'message_start', { message: { id, type: 'message', role: 'assistant', model: body.model, content: [], stop_reason: null, stop_sequence: null, usage } });
    if (r.tool) {
      sse(res, 'content_block_start', { index: 0, content_block: { type: 'tool_use', id: r.tool.id, name: r.tool.name, input: {} } });
      sse(res, 'content_block_delta', { index: 0, delta: { type: 'input_json_delta', partial_json: JSON.stringify(r.tool.input) } });
    } else {
      sse(res, 'content_block_start', { index: 0, content_block: { type: 'text', text: '' } });
      for (let i = 0; i < r.text.length; i += 16) {
        if (res.destroyed) return;
        sse(res, 'content_block_delta', { index: 0, delta: { type: 'text_delta', text: r.text.slice(i, i + 16) } });
        if (r.slow) await sleep(100);
      }
    }
    sse(res, 'content_block_stop', { index: 0 });
    sse(res, 'message_delta', { delta: { stop_reason: stop, stop_sequence: null }, usage: { output_tokens: 20 } });
    sse(res, 'message_stop', {});
    res.end();
  });
}).listen(port, '127.0.0.1', () => console.error(`mock anthropic on http://127.0.0.1:${port}`));

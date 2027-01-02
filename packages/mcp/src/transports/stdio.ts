// SPDX-License-Identifier: MIT OR Apache-2.0
import type { Transport } from '../types.ts';
export type Streams = { input: ReadableStream<Uint8Array>; output: WritableStream<Uint8Array> } |
  { readable: ReadableStream<Uint8Array>; writable: WritableStream<Uint8Array> };
/** Newline-delimited JSON, never Content-Length framing. EOF must end at a newline. */
export function stdio(streams: Streams, maxBytes = 1024 * 1024): Transport {
  const reader = ('input' in streams ? streams.input : streams.readable).getReader();
  const writer = ('output' in streams ? streams.output : streams.writable).getWriter();
  const encoder = new TextEncoder();
  let closed = false;
  let started = false;
  return {
    async send(message) {
      if (closed) throw new Error('stdio is closed.');
      const bytes = encoder.encode(`${JSON.stringify(message)}\n`);
      if (bytes.length > maxBytes) throw new Error('stdio message is too large.');
      await writer.write(bytes);
    },
    start(receive, end) {
      if (started) throw new Error('stdio was started already.');
      started = true;
      void (async () => {
        // One growing buffer: each chunk is copied and scanned once, however long the line is.
        let buffer = new Uint8Array(4096);
        let length = 0;
        try {
          for (;;) {
            const { done, value } = await reader.read();
            if (done) {
              if (length) throw new Error('stdio ended with an incomplete message.');
              end(); break;
            }
            if (length + value.length > buffer.length) {
              const grown = new Uint8Array(Math.max(buffer.length * 2, length + value.length));
              grown.set(buffer.subarray(0, length));
              buffer = grown;
            }
            buffer.set(value, length);
            let scanned = length;
            length += value.length;
            const filled = buffer.subarray(0, length);
            let start = 0;
            for (let index = filled.indexOf(10, scanned); index >= 0; index = filled.indexOf(10, scanned)) {
              if (index - start > maxBytes) throw new Error('stdio message is too large.');
              const text = new TextDecoder('utf-8', { fatal: true }).decode(filled.subarray(start, index)).replace(/\r$/, '');
              start = index + 1;
              scanned = start;
              if (!text.trim()) continue;
              try { receive(JSON.parse(text)); } catch (error) {
                if (!(error instanceof SyntaxError)) throw error;
                await writer.write(encoder.encode(`${JSON.stringify({ jsonrpc: '2.0', id: null, error: { code: -32700, message: 'Parse error.' } })}\n`));
              }
            }
            if (start) { buffer.copyWithin(0, start, length); length -= start; }
            if (length > maxBytes) throw new Error('stdio message is too large.');
          }
        } catch (error) { if (!closed) end(error); }
        finally { reader.releaseLock(); }
      })();
    },
    async close() {
      if (closed) return;
      closed = true;
      // Abort rather than wait for a peer that no longer consumes stdout.
      await Promise.allSettled([reader.cancel(), writer.abort()]);
      writer.releaseLock();
      if (!started) reader.releaseLock();
    },
  };
}

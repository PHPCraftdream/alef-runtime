// SPDX-License-Identifier: MIT OR Apache-2.0
import { openWritable } from '../core/stream.ts';
import type { Cancelable } from '../core/events.ts';

/** A body up to this size travels with the call; a bigger one, and a stream, go up as a stream. */
export const UNARY_BODY = 192 * 1024;

export type Body = string | Uint8Array<ArrayBuffer> | ReadableStream<Uint8Array<ArrayBuffer>>;

const encoder = new TextEncoder();

export const pairs = (headers: HeadersInit | undefined): Array<[string, string]> => (headers === undefined ? [] : [...new Headers(headers)]);

/**
 * Writes a stream or a big body up to the runtime, which sends it as it comes. A source that is not
 * read yet is cancelled when the signal aborts, and the reader is cancelled and released on any error.
 */
export async function upload(id: number, body: Body, options: Cancelable): Promise<void> {
  const writable = await openWritable(id);
  let reader: ReadableStreamDefaultReader<Uint8Array<ArrayBuffer>> | undefined;
  const onAbort = (): void => { void reader?.cancel(options.signal?.reason).catch(() => undefined); };
  if (options.signal) options.signal.addEventListener('abort', onAbort, { once: true });
  try {
    if (typeof body === 'string') await writable.write(encoder.encode(body));
    else if (body instanceof Uint8Array) await writable.write(body);
    else {
      reader = body.getReader();
      for (;;) {
        options.signal?.throwIfAborted();
        const { done, value } = await reader.read();
        if (done) {
          // A source cancelled by the signal ends too: a cut body must not be ended as a whole one.
          options.signal?.throwIfAborted();
          break;
        }
        await writable.write(value);
      }
    }
    await writable.end();
  } catch (error) {
    if (reader) await reader.cancel(error).catch(() => undefined);
    await writable.abort().catch(() => undefined);
    throw error;
  } finally {
    options.signal?.removeEventListener('abort', onAbort);
    reader?.releaseLock();
  }
}

/** The bytes of a stream, whole. */
export async function collect(body: ReadableStream<Uint8Array> | null): Promise<Uint8Array<ArrayBuffer>> {
  if (body === null) return new Uint8Array(0);
  const pieces: Uint8Array[] = [];
  let length = 0;
  const reader = body.getReader();
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    pieces.push(value);
    length += value.length;
  }
  const all = new Uint8Array(length);
  let at = 0;
  for (const piece of pieces) {
    all.set(piece, at);
    at += piece.length;
  }
  return all;
}

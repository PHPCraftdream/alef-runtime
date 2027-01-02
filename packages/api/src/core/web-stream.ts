// SPDX-License-Identifier: MIT OR Apache-2.0
// The streams of the runtime as the streams of the web platform, with backpressure both ways.
import { openReadable, openWritable, type Readable, type StreamFrame, type Writable } from './stream.ts';

/** How a readable wraps a runtime stream: how to open it, and what to make of frames without bytes. */
export interface RuntimeReadable {
  /** Opens the runtime stream when the web stream starts. */
  open(): Promise<Readable>;
  /** Sees every frame that carries JSON instead of bytes. */
  onFrame?: (frame: Extract<StreamFrame, { kind: 'json' }>) => void;
}

/**
 * A web readable of the binary frames of a runtime stream. Cancelling it closes the runtime stream;
 * a stream cancelled before it was opened closes the runtime stream as soon as it opens.
 */
export function readableOf({ open, onFrame }: RuntimeReadable): ReadableStream<Uint8Array> {
  let readable: Readable | undefined;
  let frames: AsyncIterator<StreamFrame> | undefined;
  let cancelled = false;
  return new ReadableStream<Uint8Array>({
    async start() {
      const opened = await open();
      if (cancelled) {
        await opened.close();
        return;
      }
      readable = opened;
      frames = opened[Symbol.asyncIterator]();
    },
    async pull(controller) {
      for (;;) {
        const next = await frames!.next();
        if (next.done) {
          controller.close();
          return;
        }
        if (next.value.kind === 'binary') {
          controller.enqueue(next.value.data);
          return;
        }
        onFrame?.(next.value);
      }
    },
    async cancel() {
      cancelled = true;
      await readable?.close();
    },
  });
}

/** The bytes of the runtime stream `id`; a stream that is cancelled is closed on the runtime side. */
export function bytesOf(id: number): ReadableStream<Uint8Array> {
  return readableOf({ open: () => openReadable(id) });
}

/** A sink that writes to the incoming runtime stream `id`: closing it ends the stream, aborting it closes the stream. */
export function sinkOf(id: number): WritableStream<Uint8Array> {
  let writable: Writable | undefined;
  return new WritableStream<Uint8Array>({
    async start() {
      writable = await openWritable(id);
    },
    async write(chunk) {
      await writable!.write(chunk as Uint8Array<ArrayBuffer>);
    },
    async close() {
      await writable!.end();
    },
    async abort() {
      await writable!.abort();
    },
  });
}

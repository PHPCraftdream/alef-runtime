// SPDX-License-Identifier: MIT OR Apache-2.0
import assert from 'node:assert/strict';
import test from 'node:test';
import { AlefError, openReadable, openWritable } from '../src/index.ts';
import { bytesOf } from '../src/core/web-stream.ts';
import {
  binaryFrame, chunked, endFrame, errorFrame, frame, installRuntime, join, jsonFrame, liveStream,
} from './fake-runtime.mjs';

/** Rejects with `label` when `promise` does not settle within 2000 ms; clears the timer. */
async function bounded(promise, label) {
  let timer;
  try {
    return await Promise.race([
      promise,
      new Promise((_, reject) => { timer = setTimeout(() => reject(new Error(label)), 2000); }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

/** An AbortSignal stand-in that records adds and removes of listeners. */
function countingSignal() {
  const listeners = new Map();
  const signal = {
    aborted: false,
    adds: 0,
    removes: 0,
    throwIfAborted() {},
    addEventListener(type, listener) {
      signal.adds += 1;
      const set = listeners.get(type) ?? new Set();
      set.add(listener);
      listeners.set(type, set);
    },
    removeEventListener(type, listener) {
      signal.removes += 1;
      listeners.get(type)?.delete(listener);
    },
  };
  return signal;
}

// stream id -> reply; control calls are answered with {}.
const streams = new Map();
// stream id -> promise the fake runtime waits on before it hands out the stream body.
const gates = new Map();
const callWaiters = new Set();
let ackGate = null; // while set, acks stay unanswered
let ackHook = null; // while set, sees every ack (credit model of a test)
const runtime = installRuntime({
  async handler(request) {
    for (const waiter of [...callWaiters]) waiter(request);
    if (request.url === 'native://call/runtime.stream.ack' && ackGate) await ackGate;
    if (request.url === 'native://call/runtime.stream.ack' && ackHook) ackHook(runtime.argsOf(request));
    const match = /^native:\/\/stream\/(\d+)$/.exec(request.url);
    if (!match) return undefined;
    const id = Number(match[1]);
    const gate = gates.get(id);
    if (gate) await gate;
    return streams.get(id) ?? { status: 404, json: { code: 'NOT_FOUND', message: 'stream not found' } };
  },
});
const sent = name => runtime.calls(name).map(runtime.argsOf);

async function closed(id, action) {
  let resolve;
  let reject;
  const done = new Promise((yes, no) => { resolve = yes; reject = no; });
  const timer = setTimeout(() => reject(new Error(`missing stream ${id} close call`)), 2000);
  const waiter = request => {
    if (request.url === 'native://call/runtime.stream.close' && runtime.argsOf(request).id === id) resolve();
  };
  callWaiters.add(waiter);
  try {
    await action();
    await done;
  } finally {
    callWaiters.delete(waiter);
    clearTimeout(timer);
    resolve();
  }
}

// Resolves with the acks of stream `id` once there are `count` of them.
async function acks(id, count) {
  const seen = () => sent('runtime.stream.ack').filter(args => args.id === id);
  if (seen().length >= count) return seen();
  let waiter;
  let timer;
  const arrived = new Promise((resolve, reject) => {
    waiter = request => {
      if (request.url === 'native://call/runtime.stream.ack' && seen().length >= count) resolve();
    };
    timer = setTimeout(() => reject(new Error(`missing ack ${count} of stream ${id}`)), 2000);
  });
  callWaiters.add(waiter);
  try {
    await arrived;
  } finally {
    callWaiters.delete(waiter);
    clearTimeout(timer);
  }
  return seen();
}

async function collect(readable) {
  const frames = [];
  for await (const item of readable) frames.push(item);
  return frames;
}

test('json and binary frames decode identically whatever the chunk boundaries', async () => {
  const wire = join(jsonFrame({ a: 'привет' }), binaryFrame(new Uint8Array([1, 2, 3])), jsonFrame([1]), endFrame());
  const expected = [
    { kind: 'json', value: { a: 'привет' } },
    { kind: 'binary', data: new Uint8Array([1, 2, 3]) },
    { kind: 'json', value: [1] },
  ];
  for (const size of [1, 2, 3, 5, 7, wire.length]) {
    streams.set(1, { chunks: chunked(wire, size) });
    const frames = await collect(await openReadable(1));
    assert.deepEqual(frames, expected, `chunk size ${size}`);
  }
  assert.equal(runtime.calls('runtime.stream.close').length, 0, 'a stream that ended by itself is not closed again');
});

test('an error frame ends the iteration with the runtime error', async () => {
  streams.set(2, { chunks: [join(jsonFrame(1), errorFrame({ code: 'BUSY', message: 'event subscriber too slow' }))] });
  const readable = await openReadable(2);
  const seen = [];
  const error = await (async () => {
    try {
      for await (const item of readable) seen.push(item);
    } catch (reason) {
      return reason;
    }
    return undefined;
  })();
  assert.deepEqual(seen, [{ kind: 'json', value: 1 }]);
  assert.ok(error instanceof AlefError);
  assert.equal(error.code, 'BUSY');
});

test('consumed bytes are acked in batches, json frames included', async () => {
  const piece = new Uint8Array(100 * 1024);
  const note = { text: 'x'.repeat(50) };
  const noteBytes = JSON.stringify(note).length;
  streams.set(3, { chunks: [join(binaryFrame(piece), binaryFrame(piece), jsonFrame(note), binaryFrame(piece), endFrame())] });
  await collect(await openReadable(3));
  const total = 3 * piece.length + noteBytes;
  assert.deepEqual(await acks(3, 1), [{ id: 3, bytes: total }], 'one ack once 256 KiB were consumed; it counts every payload byte');
});

test('the reader does not wait for an ack reply; one ack is in flight and the rest accumulates', async () => {
  const piece = new Uint8Array(300 * 1024);
  streams.set(9, { chunks: [join(binaryFrame(piece), binaryFrame(piece), binaryFrame(piece), endFrame())] });
  let release;
  ackGate = new Promise(resolve => { release = resolve; });
  const iterator = (await openReadable(9))[Symbol.asyncIterator]();
  try {
    for (let index = 0; index < 3; index += 1) {
      const item = await iterator.next();
      assert.equal(item.done, false, `frame ${index + 1} is delivered while the first ack is unanswered`);
    }
    assert.deepEqual(await acks(9, 1), [{ id: 9, bytes: piece.length }], 'a single ack is in flight');
    ackGate = null;
    release();
    assert.deepEqual(
      await acks(9, 2),
      [{ id: 9, bytes: piece.length }, { id: 9, bytes: 2 * piece.length }],
      'the next ack carries everything consumed meanwhile',
    );
  } finally {
    ackGate = null;
    release();
    await iterator.return();
  }
});

test('a reader that stays under the batch size acks nothing yet', async () => {
  streams.set(4, { chunks: [join(binaryFrame(new Uint8Array(1000)), endFrame())] });
  const before = runtime.calls('runtime.stream.ack').length;
  await collect(await openReadable(4));
  assert.equal(runtime.calls('runtime.stream.ack').length, before);
});

test('leaving the loop early aborts the request and closes the stream in the runtime', async () => {
  streams.set(5, { chunks: [join(jsonFrame(1), jsonFrame(2), jsonFrame(3))] });
  const readable = await openReadable(5);
  for await (const item of readable) {
    assert.deepEqual(item, { kind: 'json', value: 1 });
    break;
  }
  const request = runtime.requests.findLast(item => item.url === 'native://stream/5');
  assert.equal(request.signal.aborted, true);
  assert.deepEqual(sent('runtime.stream.close').filter(args => args.id === 5), [{ id: 5 }]);
  await readable.close();
  assert.equal(sent('runtime.stream.close').filter(args => args.id === 5).length, 1, 'close is idempotent');
});

test('aborting the signal closes the stream', async () => {
  streams.set(6, { chunks: [jsonFrame(1)] });
  const controller = new AbortController();
  await openReadable(6, { signal: controller.signal });
  await closed(6, () => controller.abort());
  assert.deepEqual(sent('runtime.stream.close').filter(args => args.id === 6), [{ id: 6 }]);
  await assert.rejects(openReadable(6, { signal: controller.signal }), { name: 'AbortError' });
});

test('an unknown stream is a NOT_FOUND error and a corrupt length is refused', async () => {
  await assert.rejects(openReadable(99), error => error instanceof AlefError && error.code === 'NOT_FOUND' && error.status === 404);
  const corrupt = new Uint8Array(5);
  corrupt[0] = 2;
  new DataView(corrupt.buffer).setUint32(1, 16 * 1024 * 1024 + 1, true);
  streams.set(7, { chunks: [corrupt] });
  const readable = await openReadable(7);
  await assert.rejects(collect(readable), error => error instanceof AlefError && error.code === 'INTERNAL');
});

test('an unknown frame kind is an error, not silently skipped', async () => {
  streams.set(8, { chunks: [frame(9, new Uint8Array([1]))] });
  await assert.rejects(collect(await openReadable(8)), error => error instanceof AlefError && error.code === 'INTERNAL');
});

test('a writable splits large chunks to the runtime chunk size and keeps the order', async () => {
  const writable = await openWritable(70);
  const before = runtime.calls('runtime.stream.write').length;
  await writable.write(new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8, 9, 10]));
  const writes = runtime.calls('runtime.stream.write').slice(before);
  assert.deepEqual(writes.map(request => [...request.body]), [[1, 2, 3, 4], [5, 6, 7, 8], [9, 10]]);
  for (const request of writes) {
    assert.deepEqual(runtime.argsOf(request), { id: 70 });
    assert.equal(request.headers['content-type'], 'application/octet-stream');
  }
  await writable.end();
  assert.deepEqual(sent('runtime.stream.end'), [{ id: 70 }]);
  await writable.abort();
  assert.deepEqual(sent('runtime.stream.close').filter(args => args.id === 70), [{ id: 70 }]);
});

test('end and abort still reach the runtime when the signal is already aborted', async () => {
  const controller = new AbortController();
  const writable = await openWritable(71, { signal: controller.signal });
  controller.abort();
  await writable.end();
  await writable.abort();
  assert.deepEqual(sent('runtime.stream.end').filter(args => args.id === 71), [{ id: 71 }]);
  assert.deepEqual(sent('runtime.stream.close').filter(args => args.id === 71), [{ id: 71 }]);
});

test('a partial batch is acked before a blocking read so the runtime can send the next frame', async () => {
  const WINDOW = 1024 * 1024;
  const first = new Uint8Array(200 * 1024);
  const second = new Uint8Array(900 * 1024);
  const feed = liveStream();
  streams.set(10, feed.reply);
  let used = 0;
  let queued = [binaryFrame(first), binaryFrame(second), endFrame()];
  let pushed = 0;
  // A frame is released only when the window has credit for all of its payload.
  const push = () => {
    while (queued.length > 0) {
      const next = queued[0];
      const payload = next.length - 5;
      if (payload > 0 && WINDOW - used < payload) return;
      used += payload;
      queued = queued.slice(1);
      feed.push(next);
      pushed += 1;
    }
  };
  ackHook = args => {
    if (args.id !== 10) return;
    used -= args.bytes;
    push();
  };
  const readable = await openReadable(10);
  try {
    push();
    assert.equal(pushed, 1, 'only the 200 KiB first frame fits the 1 MiB window; the 900 KiB frame waits');
    const iterator = readable[Symbol.asyncIterator]();
    const seen = [];
    for (let index = 0; index < 2; index += 1) {
      const item = await bounded(iterator.next(), `frame ${index + 1} stalled: the remainder was never acked`);
      assert.equal(item.done, false);
      seen.push(item.value.data.length);
    }
    assert.deepEqual(seen, [first.length, second.length]);
    assert.equal((await bounded(iterator.next(), 'the end frame never arrived')).done, true);
  } finally {
    ackHook = null;
    await readable.close();
  }
});

test('a stream that ends by itself removes its abort listener from the signal', async () => {
  const signal = countingSignal();
  streams.set(11, { chunks: [join(jsonFrame(1), endFrame())] });
  await collect(await openReadable(11, { signal }));
  assert.equal(signal.adds, 1);
  assert.equal(signal.removes, 1, 'the abort listener is removed when the stream completes');
});

test('bytesOf closes a runtime stream that was cancelled before the open finished', async () => {
  let release;
  gates.set(40, new Promise(resolve => { release = resolve; }));
  streams.set(40, { chunks: [join(binaryFrame(new Uint8Array([1])), endFrame())] });
  const body = bytesOf(40);
  await body.cancel();
  await closed(40, () => release());
});

test('bytesOf delivers the binary frames of its runtime stream and ends', async () => {
  const wire = join(
    binaryFrame(new Uint8Array([1, 2])), jsonFrame({ ignored: true }), binaryFrame(new Uint8Array([3])), endFrame(),
  );
  streams.set(41, { chunks: [wire] });
  assert.deepEqual(await collect(bytesOf(41)), [new Uint8Array([1, 2]), new Uint8Array([3])]);
});

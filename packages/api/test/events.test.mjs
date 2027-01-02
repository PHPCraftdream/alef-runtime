// SPDX-License-Identifier: MIT OR Apache-2.0
import assert from 'node:assert/strict';
import test from 'node:test';
import { AlefError, nativeWindow, on } from '../src/index.ts';
import { barrier, errorFrame, installRuntime, jsonFrame, liveStream } from './fake-runtime.mjs';

const feed = liveStream();
let readGate;
let readEntered;
const body = feed.reply.body.pipeThrough(new TransformStream({
  async transform(bytes, controller) {
    if (readGate) {
      readEntered();
      await readGate;
    }
    controller.enqueue(bytes);
  },
}));
let subscribeStatus = 200;
let subscribeFailures = 0;
let currentFeed = feed;
let streamBody = () => ({ ...feed.reply, body });
let windowRead = 0;
const runtime = installRuntime({
  handler(request) {
    if (request.url === 'native://call/runtime.events.subscribe') {
      const status = subscribeFailures > 0 ? 500 : subscribeStatus;
      if (subscribeFailures > 0) subscribeFailures -= 1;
      return status === 200
        ? { json: { stream: 5 } }
        : { status, json: { code: 'INTERNAL', message: 'subscribe failed' } };
    }
    if (request.url === 'native://stream/5') return streamBody();
    if (request.url === 'native://call/window.apply') {
      const { action } = JSON.parse(request.body);
      if (action === 'getState') {
        windowRead += 1;
        return { json: { revision: windowRead, label: 'main', title: 'snapshot' } };
      }
    }
    return undefined;
  },
});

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

const emit = (name, payload) => feed.push(jsonFrame({ name, payload }));
const settle = () => barrier(feed, on, 'test.events.marker');

/** Waits for a real-time condition; the reconnect backoff needs a timer before it acts. */
async function waitFor(check, label, timeout = 2500) {
  const deadline = Date.now() + timeout;
  while (!check()) {
    if (Date.now() >= deadline) throw new Error(`missing ${label}`);
    await new Promise(resolve => setTimeout(resolve, 20));
  }
}

test('a failed subscription rejects, leaves no handler behind and is retried by the next on()', async () => {
  subscribeStatus = 500;
  const seen = [];
  await assert.rejects(on('early', value => seen.push(value)), error => error instanceof AlefError && error.code === 'INTERNAL');
  subscribeStatus = 200;
  const off = await on('late', () => {});
  emit('early', 'must not arrive');
  await settle();
  assert.deepEqual(seen, [], 'the handler of the failed on() was removed');
  off();
});

test('the barrier waits for a blocked read even when the requests of the runtime stay unchanged', { timeout: 3000 }, async () => {
  let release;
  let entered;
  readGate = new Promise(resolve => { release = resolve; });
  let readingTimer;
  const reading = new Promise(resolve => { entered = resolve; });
  readEntered = entered;
  const seen = [];
  let off;
  let completed = false;
  let pending;
  try {
    off = await on('blocked', value => seen.push(value));
    const before = runtime.requests.length;
    emit('blocked', 1);
    pending = settle().then(() => { completed = true; });
    await Promise.race([
      reading,
      new Promise((resolve, reject) => {
        readingTimer = setTimeout(() => reject(new Error('missing blocked read')), 1000);
      }),
    ]);
    clearTimeout(readingTimer);
    // Longer than the five polls of 10 ms that a wait for request silence would need.
    await new Promise(resolve => setTimeout(resolve, 100));
    assert.equal(runtime.requests.length, before, 'request silence cannot establish delivery');
    assert.deepEqual(seen, []);
    assert.equal(completed, false, 'the marker cannot overtake the blocked frame');
    release();
    await pending;
    assert.deepEqual(seen, [1]);
    off();
    emit('blocked', 2);
    await settle();
    assert.deepEqual(seen, [1], 'the ignored frame was read before the marker');
  } finally {
    clearTimeout(readingTimer);
    release();
    readGate = undefined;
    readEntered = undefined;
    off?.();
    await pending;
  }
});

test('the barrier gives up when the stream delivers nothing', { timeout: 3000 }, async () => {
  let release;
  readGate = new Promise(resolve => { release = resolve; });
  readEntered = () => {};
  try {
    await assert.rejects(barrier(feed, on, 'test.events.never', 100), /missing test\.events\.never/);
  } finally {
    release();
    readGate = undefined;
    readEntered = undefined;
  }
  await settle();
});

test('one subscription serves every handler; events are matched by name', async () => {
  const before = runtime.calls('runtime.events.subscribe').length;
  const first = [];
  const second = [];
  const offFirst = await on('backend.greeting', payload => first.push(payload));
  const offSecond = await on('runtime.window.state', payload => second.push(payload));
  assert.equal(runtime.calls('runtime.events.subscribe').length, before, 'the document already has its subscription');

  emit('backend.greeting', { message: 'hi' });
  emit('runtime.window.state', { revision: 2 });
  emit('someone.else', 1);
  await settle();
  assert.deepEqual(first, [{ message: 'hi' }]);
  assert.deepEqual(second, [{ revision: 2 }]);

  offFirst();
  emit('backend.greeting', { message: 'after off' });
  emit('runtime.window.state', { revision: 3 });
  await settle();
  assert.deepEqual(first, [{ message: 'hi' }], 'no delivery after unsubscribing');
  assert.deepEqual(second, [{ revision: 2 }, { revision: 3 }], 'the other handler is unaffected');
  offSecond();
});

test('aborting the signal unsubscribes; an aborted signal or an empty name is refused', async () => {
  const seen = [];
  const controller = new AbortController();
  await on('signalled', payload => seen.push(payload), { signal: controller.signal });
  emit('signalled', 1);
  await settle();
  controller.abort();
  emit('signalled', 2);
  await settle();
  assert.deepEqual(seen, [1]);
  await assert.rejects(on('x', () => {}, { signal: controller.signal }), { name: 'AbortError' });
  await assert.rejects(on('', () => {}), error => error instanceof AlefError && error.code === 'INVALID_ARGUMENT');
});

test('a handler that throws neither stops the others nor the stream', async (t) => {
  t.mock.method(console, 'error', () => {});
  const seen = [];
  const offBad = await on('boom', () => { throw new Error('handler bug'); });
  const offGood = await on('boom', payload => seen.push(payload));
  emit('boom', 1);
  emit('boom', 2);
  await settle();
  assert.deepEqual(seen, [1, 2]);
  offBad();
  offGood();
});

test('two subscriptions of the same callback are independent leases', async () => {
  const seen = [];
  const handler = value => seen.push(value);
  const offFirst = await on('duplicate', handler);
  const offSecond = await on('duplicate', handler);
  offFirst();
  emit('duplicate', 1);
  await settle();
  assert.deepEqual(seen, [1], 'one lease remains after the first off()');
  offSecond();
  emit('duplicate', 2);
  await settle();
  assert.deepEqual(seen, [1], 'no delivery after the last off()');
});

test('a broken event stream resubscribes and watched state is read again', { timeout: 3000 }, async (t) => {
  t.mock.method(console, 'error', () => {});
  const snapshots = [];
  const stopWatch = await nativeWindow.watch(state => snapshots.push(state.revision));
  assert.deepEqual(snapshots, [1], 'the initial snapshot is read');
  const before = runtime.calls('runtime.events.subscribe').length;
  const seen = [];
  const off = await on('recovering', value => seen.push(value));
  const nextFeed = liveStream();
  currentFeed = nextFeed;
  streamBody = () => nextFeed.reply;
  feed.push(errorFrame({ code: 'INTERNAL', message: 'stream broke' }));
  await waitFor(() => runtime.calls('runtime.events.subscribe').length > before, 'resubscribe call');
  nextFeed.push(jsonFrame({ name: 'recovering', payload: 'again' }));
  await waitFor(() => seen.length > 0, 'delivery after recovery');
  await waitFor(() => snapshots.length >= 2, 'state re-read');
  assert.deepEqual(seen, ['again']);
  assert.deepEqual(snapshots, [1, 2], 'the restored watch re-read the newer revision');
  off();
  stopWatch();
});

test('unsubscribing removes the abort listener it added to the signal', async () => {
  const signal = countingSignal();
  for (let index = 0; index < 5; index += 1) {
    const off = await on('repeated', () => {}, { signal });
    off();
  }
  assert.equal(signal.adds, 5);
  assert.equal(signal.removes, 5, 'every abort listener is removed by off()');
});

test('a broken stream retries failed resubscriptions until one succeeds', { timeout: 5000 }, async (t) => {
  t.mock.method(console, 'error', () => {});
  let off;
  try {
    const seen = [];
    off = await on('reconnecting', value => seen.push(value));
    const before = runtime.calls('runtime.events.subscribe').length;
    const broken = currentFeed;
    const nextFeed = liveStream();
    currentFeed = nextFeed;
    streamBody = () => nextFeed.reply;
    subscribeStatus = 200;
    subscribeFailures = 2;
    broken.push(errorFrame({ code: 'INTERNAL', message: 'stream broke' }));
    await waitFor(() => runtime.calls('runtime.events.subscribe').length >= before + 3, 'third subscribe', 4000);
    nextFeed.push(jsonFrame({ name: 'reconnecting', payload: 'again' }));
    await waitFor(() => seen.length > 0, 'delivery after repeated failures');
    assert.deepEqual(seen, ['again']);
  } finally {
    subscribeFailures = 0;
    subscribeStatus = 200;
    off?.();
  }
});

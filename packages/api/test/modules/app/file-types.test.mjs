// SPDX-License-Identifier: MIT OR Apache-2.0
import assert from 'node:assert/strict';
import test from 'node:test';
import { AlefError, app } from '../../../src/index.ts';
import { installRuntime } from '../../fake-runtime.mjs';

let failure;
const runtime = installRuntime({ handler(request) {
  if (failure) return { status: 501, json: { code: failure, message: 'registration refused' } };
  return { json: request.url.endsWith('.fileTypesRegistered') ? true : null };
} });

const methods = ['registerFileTypes', 'unregisterFileTypes', 'fileTypesRegistered'];

test('file type commands are argument-free and forward options', async () => {
  const controller = new AbortController();
  for (const method of methods) {
    const answer = await app[method]({ signal: controller.signal });
    assert.equal(answer ?? null, method === 'fileTypesRegistered' ? true : null);
    const request = runtime.calls(`app.${method}`).at(-1);
    assert.equal(runtime.argsOf(request), null);
    assert.equal(request.signal, controller.signal);
  }
});

test('file type errors and aborts propagate', async () => {
  for (const code of ['PERMISSION_DENIED', 'NOT_AVAILABLE']) {
    failure = code;
    for (const method of methods) {
      await assert.rejects(app[method](), error => error instanceof AlefError && error.code === code);
    }
  }
  failure = undefined;
  const controller = new AbortController();
  controller.abort();
  for (const method of methods) {
    await assert.rejects(app[method]({ signal: controller.signal }), { name: 'AbortError' });
  }
});

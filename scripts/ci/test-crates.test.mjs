// SPDX-License-Identifier: MIT OR Apache-2.0
import assert from 'node:assert/strict';
import test from 'node:test';
import { readFileSync } from 'node:fs';
import { parseCrates, requestedCrates } from './test-crates.mjs';
import { cargoArgs } from '../cargo.mjs';

test('a_comma_list_gives_the_crates_in_order_without_duplicates', () => {
  assert.deepEqual(parseCrates('alef,alef-runtime,alef'), ['alef', 'alef-runtime']);
});

test('spaces_and_empty_items_are_ignored', () => {
  assert.deepEqual(parseCrates(' alef , ,alef-core '), ['alef', 'alef-core']);
});

test('an_empty_or_missing_list_gives_nothing', () => {
  assert.deepEqual(parseCrates(''), []);
  assert.deepEqual(parseCrates(undefined), []);
});

test('names_that_could_inject_arguments_are_dropped', () => {
  assert.deepEqual(parseCrates('alef,--manifest-path,$(x),a;b'), ['alef']);
});

test('cargo_wrapper_keeps_one_job_by_default_and_reads_ALEF_CARGO_JOBS', () => {
  assert.deepEqual(cargoArgs('test', ['--locked', '-p', 'alef'], {}),
    ['test', '--manifest-path', 'backend/Cargo.toml', '--jobs', '1', '--locked', '-p', 'alef']);
  assert.deepEqual(cargoArgs('build', [], { ALEF_CARGO_JOBS: '2' }),
    ['build', '--manifest-path', 'backend/Cargo.toml', '--jobs', '2']);
  assert.deepEqual(cargoArgs('check', [], { ALEF_CARGO_JOBS: ' 4 ' }),
    ['check', '--manifest-path', 'backend/Cargo.toml', '--jobs', '4']);
});

test('an_empty_or_invalid_ALEF_CARGO_JOBS_falls_back_to_one_job', () => {
  for (const value of ['', '0', '-1', 'two', '2;rm']) {
    assert.deepEqual(cargoArgs('test', [], { ALEF_CARGO_JOBS: value }),
      ['test', '--manifest-path', 'backend/Cargo.toml', '--jobs', '1'], value);
  }
});

test('fmt_keeps_--all_and_gets_no_--jobs_flag', () => {
  assert.deepEqual(cargoArgs('fmt', ['--', '--check'], { ALEF_CARGO_JOBS: '4' }),
    ['fmt', '--manifest-path', 'backend/Cargo.toml', '--all', '--', '--check']);
});

test('without_an_argument_the_list_comes_from_the_CRATES_variable', () => {
  assert.deepEqual(requestedCrates(undefined, { CRATES: 'alef,alef-core' }), ['alef', 'alef-core']);
  assert.deepEqual(requestedCrates('alef-package', { CRATES: 'alef' }), ['alef-package']);
  assert.deepEqual(requestedCrates(undefined, {}), []);
});

// On Windows the step runs in PowerShell, where "$CRATES" is an empty variable: it would test nothing and pass.
test('the_rust_tests_step_hands_the_crates_over_without_shell_syntax', () => {
  const workflow = readFileSync(new URL('../../.github/workflows/ci.yml', import.meta.url), 'utf8').replaceAll('\r\n', '\n');
  assert.match(workflow, /run: node scripts\/ci\/test-crates\.mjs\n/);
  assert.ok(workflow.includes('CRATES: ${{ needs.plan.outputs.crates }}'));
});

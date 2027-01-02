// node --test scripts/release/tests/publish-package.test.mjs: the `files` staging of publish-package.mjs.
import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { copyInto, decidePublish, publishedIntegrity, registryVersionUrl, stagedManifest } from '../publish-package.mjs';

const manifest = name => ({ name, files: ['dist', 'README.md'] });

test('copyInto_stages_exactly_the_files_entries_directories_included_and_nothing_else', () => {
  const root = mkdtempSync(path.join(tmpdir(), 'alef-publish-'));
  try {
    mkdirSync(path.join(root, 'dist', 'src'), { recursive: true });
    writeFileSync(path.join(root, 'dist', 'src', 'index.js'), 'export {};\n');
    writeFileSync(path.join(root, 'README.md'), '# x\n');
    writeFileSync(path.join(root, 'secret.txt'), 'do not ship\n');
    const staging = path.join(root, 'staging');
    mkdirSync(staging);
    copyInto(root, staging, manifest('x'));
    assert.equal(readFileSync(path.join(staging, 'dist', 'src', 'index.js'), 'utf8'), 'export {};\n');
    assert.equal(readFileSync(path.join(staging, 'README.md'), 'utf8'), '# x\n');
    assert.ok(!existsSync(path.join(staging, 'secret.txt')), 'files outside "files" must not be staged');
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('copyInto_refuses_to_stage_a_package_whose_files_entry_is_missing', () => {
  const root = mkdtempSync(path.join(tmpdir(), 'alef-publish-'));
  try {
    // dist/ is a build artifact: staging without it would publish a manifest without an implementation.
    assert.throws(() => copyInto(root, path.join(root, 'staging'), manifest('x')), /"files" entry "dist" is missing/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('the_staged_manifest_of_a_built_files_package_drops_the_build_lifecycle_that_needs_sources', () => {
  const staged = stagedManifest({ name: 'x', private: true, version: '0.0.0', files: ['dist'],
    scripts: { prepack: 'node build.mjs', prepare: 'node build.mjs', test: 'node --test' } }, '1.2.3');
  assert.equal(staged.version, '1.2.3');
  assert.equal(staged.private, undefined);
  assert.deepEqual(staged.scripts, { test: 'node --test' });
  const only = stagedManifest({ name: 'y', files: ['dist'], scripts: { prepack: 'node build.mjs' } }, '1.0.0');
  assert.equal(only.scripts, undefined, 'an emptied scripts object is removed');
});

test('a_package_staged_whole_keeps_its_scripts_because_its_sources_are_staged_too', () => {
  const staged = stagedManifest({ name: 'z', scripts: { prepare: 'node gen.mjs' } }, '1.0.0');
  assert.deepEqual(staged.scripts, { prepare: 'node gen.mjs' });
});

test('the_runtime_placeholder_of_optional_dependencies_resolves_to_the_release_version', () => {
  const staged = stagedManifest({ name: 'm', optionalDependencies: { a: 'workspace-version-placeholder', b: '9.9.9' } }, '2.0.0');
  assert.deepEqual(staged.optionalDependencies, { a: '2.0.0', b: '9.9.9' });
});

test('the_workspace_placeholder_resolves_in_dependencies_as_well_as_optional_dependencies', () => {
  const staged = stagedManifest({
    name: 'm',
    dependencies: { a: 'workspace-version-placeholder', b: '1.0.0' },
    optionalDependencies: { c: 'workspace-version-placeholder', d: '9.9.9' },
  }, '2.0.0');
  assert.deepEqual(staged.dependencies, { a: '2.0.0', b: '1.0.0' });
  assert.deepEqual(staged.optionalDependencies, { c: '2.0.0', d: '9.9.9' });
});

test('decidePublish_publishes_an_absent_version_skips_an_equal_one_and_rejects_a_different_integrity', () => {
  assert.equal(decidePublish({ name: 'x', version: '1.0.0', localIntegrity: 'sha512-a', remoteIntegrity: undefined }), 'publish');
  assert.equal(decidePublish({ name: 'x', version: '1.0.0', localIntegrity: 'sha512-a', remoteIntegrity: 'sha512-a' }), 'skip');
  assert.throws(
    () => decidePublish({ name: '@alef-runtime/mcp', version: '1.2.3', localIntegrity: 'sha512-local', remoteIntegrity: 'sha512-remote' }),
    error => error.message.includes('@alef-runtime/mcp@1.2.3')
      && error.message.includes('sha512-local') && error.message.includes('sha512-remote'),
  );
});

test('publishedIntegrity_reads_the_registry_maps_404_to_absent_and_rejects_errors', async () => {
  const url = registryVersionUrl('@alef-runtime/mcp', '1.2.3', 'https://registry.example/');
  assert.equal(url, 'https://registry.example/@alef-runtime%2Fmcp/1.2.3');
  const calls = [];
  const fakeFetch = response => async (requested, options) => {
    calls.push({ requested, options });
    return response;
  };
  const integrity = await publishedIntegrity(
    '@alef-runtime/mcp', '1.2.3',
    fakeFetch({ status: 200, ok: true, json: async () => ({ dist: { integrity: 'sha512-ok' } }) }),
    'https://registry.example',
  );
  assert.equal(integrity, 'sha512-ok');
  assert.equal(calls[0].requested, url);
  assert.equal(calls[0].options.headers.accept, 'application/json');
  const missing = await publishedIntegrity(
    '@alef-runtime/mcp', '1.2.3',
    fakeFetch({ status: 404, ok: false, json: async () => ({}) }),
    'https://registry.example',
  );
  assert.equal(missing, undefined);
  await assert.rejects(
    publishedIntegrity(
      '@alef-runtime/mcp', '1.2.3',
      fakeFetch({ status: 500, ok: false, json: async () => ({}) }),
      'https://registry.example',
    ),
    /500/,
  );
});

// The directories of one staging: the package, the root of the sources (the license texts) and the staging.
function withStagingDirs(check) {
  const base = mkdtempSync(path.join(tmpdir(), 'alef-publish-'));
  try {
    const dirs = ['package', 'sources', 'staging'].map(name => path.join(base, name));
    for (const dir of dirs) mkdirSync(dir);
    check(...dirs);
  } finally {
    rmSync(base, { recursive: true, force: true });
  }
}

test('copyInto_stages_the_license_texts_from_the_root_when_the_package_has_no_copy_of_its_own', () => {
  withStagingDirs((dir, sources, staging) => {
    writeFileSync(path.join(dir, 'README.md'), '# x\n');
    writeFileSync(path.join(sources, 'LICENSE-MIT'), 'root mit\n');
    writeFileSync(path.join(sources, 'LICENSE-APACHE'), 'root apache\n');
    copyInto(dir, staging, { name: 'x', files: ['README.md', 'LICENSE-MIT', 'LICENSE-APACHE'] }, sources);
    assert.equal(readFileSync(path.join(staging, 'LICENSE-MIT'), 'utf8'), 'root mit\n');
    assert.equal(readFileSync(path.join(staging, 'LICENSE-APACHE'), 'utf8'), 'root apache\n');
  });
});

test('copyInto_keeps_the_license_text_a_package_carries_over_the_root_one', () => {
  withStagingDirs((dir, sources, staging) => {
    writeFileSync(path.join(dir, 'LICENSE-MIT'), 'own mit\n');
    writeFileSync(path.join(sources, 'LICENSE-MIT'), 'root mit\n');
    copyInto(dir, staging, { name: 'x', files: ['LICENSE-MIT'] }, sources);
    assert.equal(readFileSync(path.join(staging, 'LICENSE-MIT'), 'utf8'), 'own mit\n');
  });
});

test('only_the_license_texts_fall_back_to_the_root_any_other_missing_entry_stays_an_error', () => {
  withStagingDirs((dir, sources, staging) => {
    writeFileSync(path.join(sources, 'README.md'), '# not the package\n');
    assert.throws(() => copyInto(dir, staging, { name: 'x', files: ['README.md'] }, sources), /"files" entry "README.md" is missing/);
  });
});

test('a_license_text_missing_in_the_root_too_is_an_error', () => {
  withStagingDirs((dir, sources, staging) => {
    assert.throws(() => copyInto(dir, staging, { name: 'x', files: ['LICENSE-MIT'] }, sources), /"files" entry "LICENSE-MIT" is missing/);
  });
});

test('the_runtime_meta_package_stages_from_the_repository_as_it_is', () => {
  // The release dry-run failed here: the package lists the license texts, the repository keeps them in its root.
  const dir = fileURLToPath(new URL('../../../packages/runtime/', import.meta.url));
  const runtime = JSON.parse(readFileSync(path.join(dir, 'package.json'), 'utf8'));
  const staging = mkdtempSync(path.join(tmpdir(), 'alef-publish-'));
  try {
    copyInto(dir, staging, runtime);
    for (const name of ['LICENSE-MIT', 'LICENSE-APACHE', 'README.md', 'bin', 'src']) {
      assert.ok(existsSync(path.join(staging, name)), `${name} is staged`);
    }
  } finally {
    rmSync(staging, { recursive: true, force: true });
  }
});

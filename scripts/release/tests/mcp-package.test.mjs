// SPDX-License-Identifier: MIT OR Apache-2.0
// node --test scripts/release/tests/mcp-package.test.mjs: @alef-runtime/mcp build, exports and installed-style load.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { rewriteApiSpecifiers, rewriteRelativeTsSpecifiers } from '../../../packages/mcp/build.mjs';

const root = fileURLToPath(new URL('../../../', import.meta.url));
const mcpDir = join(root, 'packages', 'mcp');
const apiDir = join(root, 'packages', 'api');

test('mcp_manifest_exports_dist_and_declares_api_dependency', () => {
  const manifest = JSON.parse(readFileSync(join(mcpDir, 'package.json'), 'utf8'));
  assert.deepEqual(manifest.exports['.'], {
    types: './dist/src/index.d.ts',
    import: './dist/src/index.js',
    default: './dist/src/index.js',
  });
  assert.ok(manifest.files.includes('dist'));
  assert.ok(!manifest.files.includes('src'));
  assert.equal(manifest.dependencies['@alef-runtime/api'], 'workspace-version-placeholder');
  assert.equal(manifest.scripts.build, 'node build.mjs');
  assert.equal(manifest.scripts.prepack, 'node build.mjs');
});

test('rewriteApiSpecifiers_maps_known_api_sources_and_rejects_unknown', () => {
  assert.equal(
    rewriteApiSpecifiers("import { http } from '../../../api/src/net/http.ts';"),
    "import { http } from '@alef-runtime/api/http';",
  );
  assert.equal(
    rewriteApiSpecifiers("import type { ServeOptions } from '../../../api/src/net/http-server.ts';"),
    "import type { ServeOptions } from '@alef-runtime/api/http-server';",
  );
  assert.equal(
    rewriteApiSpecifiers("import { crypto } from '../../../api/src/data/crypto.ts';"),
    "import { crypto } from '@alef-runtime/api/crypto';",
  );
  assert.equal(
    rewriteApiSpecifiers("import { app } from '../../../api/src/desktop/app.ts';"),
    "import { app } from '@alef-runtime/api/app';",
  );
  assert.equal(
    rewriteApiSpecifiers("import { cli } from '../../../api/src/system/cli.ts';"),
    "import { cli } from '@alef-runtime/api/cli';",
  );
  assert.equal(
    rewriteApiSpecifiers("type C = import('../../../api/src/core/events.ts').Cancelable;"),
    "type C = import('@alef-runtime/api/core').Cancelable;",
  );
  assert.equal(
    rewriteRelativeTsSpecifiers("export { mcp } from './index.ts';"),
    "export { mcp } from './index.js';",
  );
  assert.throws(
    () => rewriteApiSpecifiers("import { x } from '../../../api/src/unknown.ts';"),
    /no subpath/,
  );
});

test('built_mcp_loads_from_node_modules_without_typescript_sources', { timeout: 240000 }, () => {
  const apiBuild = spawnSync(process.execPath, [join(apiDir, 'build.mjs')], {
    cwd: root,
    timeout: 120000,
    encoding: 'utf8',
  });
  assert.equal(apiBuild.status, 0, `${apiBuild.stdout ?? ''}${apiBuild.stderr ?? ''}`);

  const mcpBuild = spawnSync(process.execPath, [join(mcpDir, 'build.mjs')], {
    cwd: root,
    timeout: 120000,
    encoding: 'utf8',
  });
  assert.equal(mcpBuild.status, 0, `${mcpBuild.stdout ?? ''}${mcpBuild.stderr ?? ''}`);

  const tmp = mkdtempSync(join(tmpdir(), 'alef-mcp-install-'));
  try {
    writeFileSync(join(tmp, 'package.json'), '{"type":"module"}\n');

    const apiTarget = join(tmp, 'node_modules', '@alef-runtime', 'api');
    mkdirSync(apiTarget, { recursive: true });
    cpSync(join(apiDir, 'package.json'), join(apiTarget, 'package.json'));
    cpSync(join(apiDir, 'dist'), join(apiTarget, 'dist'), { recursive: true });
    assert.ok(existsSync(join(apiTarget, 'dist')));

    const mcpTarget = join(tmp, 'node_modules', '@alef-runtime', 'mcp');
    mkdirSync(mcpTarget, { recursive: true });
    cpSync(join(mcpDir, 'package.json'), join(mcpTarget, 'package.json'));
    cpSync(join(mcpDir, 'dist'), join(mcpTarget, 'dist'), { recursive: true });

    writeFileSync(
      join(tmp, 'consumer.mjs'),
      "import { mcp, McpServer, connect } from '@alef-runtime/mcp';\nconsole.log(JSON.stringify({ server: typeof mcp.server, connect: typeof connect, serverClass: typeof McpServer }));\n",
    );

    const run = spawnSync(process.execPath, ['consumer.mjs'], {
      cwd: tmp,
      timeout: 30000,
      encoding: 'utf8',
    });
    assert.equal(run.status, 0, `${run.stdout ?? ''}${run.stderr ?? ''}`);
    assert.deepEqual(JSON.parse(run.stdout), {
      server: 'function',
      connect: 'function',
      serverClass: 'function',
    });

    const runtime = readFileSync(join(mcpDir, 'dist', 'src', 'transports', 'runtime.js'), 'utf8');
    assert.ok(runtime.includes('@alef-runtime/api/http'));
    assert.ok(!runtime.includes('api/src/'));

    const walk = (dir) => {
      for (const entry of readdirSync(dir, { withFileTypes: true })) {
        const fullPath = join(dir, entry.name);
        if (entry.isDirectory()) {
          walk(fullPath);
        } else if (entry.name.endsWith('.js') || entry.name.endsWith('.d.ts')) {
          const text = readFileSync(fullPath, 'utf8');
          assert.ok(!text.includes('api/src/'), `${fullPath} still references api/src/`);
          assert.ok(!/\.ts['"]/.test(text), `${fullPath} still references a .ts specifier`);
        }
      }
    };
    walk(join(mcpDir, 'dist', 'src'));
  } finally {
    rmSync(tmp, { recursive: true, force: true });
    rmSync(join(mcpDir, 'dist'), { recursive: true, force: true });
  }
});

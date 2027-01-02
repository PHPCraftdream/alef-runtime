// SPDX-License-Identifier: MIT OR Apache-2.0
// Build script for @alef-runtime/mcp.
import { createRequire } from 'node:module';
import { cpSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const pkgDir = dirname(fileURLToPath(import.meta.url));
const packagesDir = dirname(pkgDir);

// Rewrite relative .ts import specifiers to .js.
export function rewriteRelativeTsSpecifiers(text) {
  return text.replace(/(['"])(\.\.?\/[^'"]+)\.ts\1/g, '$1$2.js$1');
}

// Build a map from api src-relative paths to package export subpaths.
function apiSubpaths() {
  const manifest = JSON.parse(readFileSync(join(packagesDir, 'api', 'package.json'), 'utf8'));
  const map = new Map();
  for (const [subpath, source] of Object.entries(manifest['alef-sources'] ?? {})) {
    if (subpath.endsWith('/types')) continue;
    map.set(source.replace(/^\.\/src\//, '').replace(/\.ts$/, ''), subpath.replace(/^\.\//, ''));
  }
  // Emitted declarations name the files behind the core barrel, which hands out their public names.
  for (const file of ['errors', 'transport', 'stream', 'events']) map.set(`core/${file}`, 'core');
  return map;
}

// Rewrite imports of ../api/src/* to @alef-runtime/api subpath exports.
export function rewriteApiSpecifiers(text, subpaths = apiSubpaths()) {
  return text.replace(/(['"])(?:\.\.\/)+api\/src\/([^'"]+)\.(?:ts|js)\1/g, (match, quote, source) => {
    if (subpaths.has(source)) {
      return `${quote}@alef-runtime/api/${subpaths.get(source)}${quote}`;
    }
    throw new Error(`mcp build: @alef-runtime/api has no subpath for src/${source}`);
  });
}

export function buildMcp() {
  const outDir = join(pkgDir, 'dist');
  rmSync(outDir, { recursive: true, force: true });
  const tsc = join(dirname(createRequire(import.meta.url).resolve('typescript/package.json')), 'bin', 'tsc');
  const tempDir = mkdtempSync(join(tmpdir(), 'alef-mcp-build-'));
  try {
    const base = [
      '--ignoreConfig',
      '--strict',
      '--skipLibCheck',
      '--target',
      'ES2022',
      '--module',
      'ESNext',
      '--moduleResolution',
      'bundler',
      '--rewriteRelativeImportExtensions',
      '--rootDir',
      packagesDir,
      '--outDir',
      tempDir,
    ];
    const entry = join(pkgDir, 'src', 'index.ts');

    // Emit JS.
    const js = spawnSync(process.execPath, [tsc, ...base, entry], { timeout: 120000, encoding: 'utf8' });
    if (js.status !== 0) {
      throw new Error(`mcp build: tsc JS emit failed\n${js.stdout ?? ''}${js.stderr ?? ''}`);
    }

    // Emit declaration files.
    const dts = spawnSync(process.execPath, [tsc, ...base, '--declaration', '--emitDeclarationOnly', entry], {
      timeout: 120000,
      encoding: 'utf8',
    });
    if (dts.status !== 0) {
      throw new Error(`mcp build: tsc declarations emit failed\n${dts.stdout ?? ''}${dts.stderr ?? ''}`);
    }

    mkdirSync(outDir, { recursive: true });
    cpSync(join(tempDir, 'mcp', 'src'), join(outDir, 'src'), { recursive: true });

    // Rewrite api and relative specifiers in emitted files.
    const walk = (dir) => {
      for (const entryName of readdirSync(dir, { withFileTypes: true })) {
        const fullPath = join(dir, entryName.name);
        if (entryName.isDirectory()) {
          walk(fullPath);
        } else if (entryName.name.endsWith('.js') || entryName.name.endsWith('.d.ts')) {
          const original = readFileSync(fullPath, 'utf8');
          const updated = rewriteRelativeTsSpecifiers(rewriteApiSpecifiers(original));
          if (updated !== original) writeFileSync(fullPath, updated);
        }
      }
    };
    walk(join(outDir, 'src'));
  } finally {
    rmSync(tempDir, { recursive: true, force: true });
  }
}

if (process.argv[1] && process.argv[1] === fileURLToPath(import.meta.url)) {
  try {
    buildMcp();
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}

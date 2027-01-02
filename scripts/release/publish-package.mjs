// SPDX-License-Identifier: MIT OR Apache-2.0
// Stages one package outside its private workspace copy and runs npm publish (real or --dry-run).
//   node scripts/release/publish-package.mjs <package dir> <version> [--dry-run]

import { createHash } from 'node:crypto';
import { cpSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

const repoRoot = fileURLToPath(new URL('../../', import.meta.url));

// The license texts exist once, in the root of the source tree, which is their authority (the platform
// packages are generated the same way); a package that lists them in `files` and has no copy of its own
// is staged with the root ones.
const LICENSE_FILES = ['LICENSE-MIT', 'LICENSE-APACHE'];

// A manifest without `files` packs everything npm's defaults allow; mirror that by staging the
// whole directory (node_modules and .git excluded), so create-alef-runtime ships bin, src and templates.
export function filesToCopy(manifest) {
  return Array.isArray(manifest.files) && manifest.files.length > 0 ? manifest.files : null;
}

// Copies the package contents into a fresh staging directory, mirroring npm's `files` semantics.
export function copyInto(dir, staging, manifest, root = repoRoot) {
  const files = filesToCopy(manifest);
  if (files) {
    for (const entry of files) {
      const own = path.join(dir, entry);
      const source = !existsSync(own) && LICENSE_FILES.includes(entry) ? path.join(root, entry) : own;
      const target = path.join(staging, entry);
      // dist/ of packages/api is a build artifact: staging a manifest without its implementation
      // would publish a package that resolves to nothing, so a missing entry is an error, not a skip.
      if (!existsSync(source)) throw new Error(`${manifest.name}: "files" entry "${entry}" is missing (build the package first)`);
      // a `files` entry is either a single file or a directory copied wholesale
      if (statSync(source).isDirectory()) {
        cpSync(source, target, { recursive: true });
      } else {
        copyFileSync(source, target);
      }
    }
    return;
  }
  // staging is fresh (rmSync above); skip the workspace noise npm would skip anyway
  const sourceRoot = path.resolve(dir);
  cpSync(sourceRoot, staging, { recursive: true, filter: src => !/(^|[\\/])(node_modules|\.git)([\\/]|$)/.test(src) });
}

// npm runs these from the staging directory; when only the built `files` were staged, the sources
// they build from are not there, so a staged package carries none of them.
const BUILD_LIFECYCLE = ['prepare', 'prepack', 'prepublish', 'prepublishOnly', 'postpack'];

// The manifest written into staging: the release version, never `private`, the runtime placeholder
// resolved, and no build lifecycle when the staged tree is the built `files` only.
export function stagedManifest(manifest, version) {
  const staged = structuredClone(manifest);
  staged.version = version;
  delete staged.private;
  // The generator emits platform packages at this version; the placeholder in the meta
  // package resolves to it at release time.
  for (const field of ['dependencies', 'optionalDependencies']) {
    for (const [name, value] of Object.entries(staged[field] ?? {})) {
      if (value === 'workspace-version-placeholder') staged[field][name] = version;
    }
  }
  if (filesToCopy(manifest) && staged.scripts) {
    for (const hook of BUILD_LIFECYCLE) delete staged.scripts[hook];
    if (Object.keys(staged.scripts).length === 0) delete staged.scripts;
  }
  return staged;
}

export function registryVersionUrl(name, version, registry = process.env.NPM_CONFIG_REGISTRY ?? process.env.npm_config_registry ?? 'https://registry.npmjs.org') {
  const base = registry.replace(/\/+$/, '');
  // scoped names keep the leading @ so the registry sees @scope%2Fname.
  const encoded = encodeURIComponent(name).replace(/^%40/, '@');
  return `${base}/${encoded}/${version}`;
}

export async function publishedIntegrity(name, version, fetchImpl = fetch, registry) {
  const url = registryVersionUrl(name, version, registry);
  const response = await fetchImpl(url, { headers: { accept: 'application/json' } });
  if (response.status === 404) return undefined;
  if (!response.ok) throw new Error(`${name}@${version}: registry answered ${response.status} for ${url}`);
  const body = await response.json();
  const integrity = body?.dist?.integrity;
  if (typeof integrity !== 'string' || integrity.length === 0) {
    throw new Error(`${name}@${version}: registry metadata has no dist.integrity`);
  }
  return integrity;
}

export function decidePublish({ name, version, localIntegrity, remoteIntegrity }) {
  if (remoteIntegrity === undefined) return 'publish';
  if (remoteIntegrity === localIntegrity) return 'skip';
  throw new Error(`${name}@${version} is already published with integrity ${remoteIntegrity}; local build has ${localIntegrity}`);
}

// The integrity of the tarball npm would publish: computed from `npm pack` in a temp dir.
function packedIntegrity(staging, manifest) {
  const packDir = mkdtempSync(path.join(tmpdir(), 'alef-pack-'));
  try {
    const result = spawnSync('npm', ['pack', '--pack-destination', packDir], {
      cwd: staging, encoding: 'utf8', shell: process.platform === 'win32', timeout: 120000,
    });
    if (result.status !== 0) {
      throw new Error(`${manifest.name}: npm pack failed: ${(result.stderr || result.error?.message || '').trim() || 'unknown error'}`);
    }
    const tarballs = readdirSync(packDir).filter(file => file.endsWith('.tgz'));
    if (tarballs.length !== 1) throw new Error(`${manifest.name}: npm pack produced ${tarballs.length} tarballs`);
    const digest = createHash('sha512').update(readFileSync(path.join(packDir, tarballs[0]))).digest('base64');
    return `sha512-${digest}`;
  } finally {
    rmSync(packDir, { recursive: true, force: true });
  }
}

async function run(args) {
  const dry = args.includes('--dry-run');
  const positional = args.filter(a => a !== '--dry-run');
  if (positional.length !== 2) {
    console.error('Usage: publish-package.mjs <package dir> <version> [--dry-run]');
    process.exitCode = 1;
    return;
  }
  const [dir, version] = positional;
  const manifest = JSON.parse(readFileSync(path.join(dir, 'package.json'), 'utf8'));
  const staging = path.join(repoRoot, 'backend', 'target', 'release-npm', manifest.name.replaceAll('/', '-'));
  rmSync(staging, { recursive: true, force: true });
  mkdirSync(staging, { recursive: true });
  copyInto(dir, staging, manifest);
  // npm refuses private packages: the private workspace copy is published through the staged manifest.
  writeFileSync(path.join(staging, 'package.json'), `${JSON.stringify(stagedManifest(manifest, version), null, 2)}\n`);
  if (!dry) {
    const localIntegrity = packedIntegrity(staging, manifest);
    const remoteIntegrity = await publishedIntegrity(manifest.name, version);
    const decision = decidePublish({ name: manifest.name, version, localIntegrity, remoteIntegrity });
    if (decision === 'skip') {
      console.log(`publish-package: skipped ${manifest.name}@${version} (already published with the same integrity)`);
      return;
    }
  }
  const npmArgs = dry
    ? ['publish', '--dry-run', '--access', 'public']
    : ['publish', '--access', 'public', '--provenance'];
  const result = spawnSync('npm', npmArgs, {
    cwd: staging, stdio: 'inherit', shell: process.platform === 'win32',
    env: { ...process.env, NODE_AUTH_TOKEN: process.env.NODE_AUTH_TOKEN ?? '' },
  });
  if (result.status !== 0) {
    console.error(`publish-package: npm publish failed for ${manifest.name}`);
    process.exitCode = result.status ?? 1;
    return;
  }
  console.log(`publish-package: ${dry ? 'dry-run' : 'published'} ${manifest.name}@${version}`);
}

const isMain = process.argv[1] && process.argv[1] === fileURLToPath(import.meta.url);
if (isMain) {
  run(process.argv.slice(2)).catch(error => {
    console.error(`publish-package: ${error.message}`);
    process.exitCode = 1;
  });
}

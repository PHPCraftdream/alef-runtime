import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));
const manifest = 'backend/Cargo.toml';

// --jobs is explicit, so it wins over CARGO_BUILD_JOBS; local runs stay at 1 unless asked.
export function cargoArgs(command, arguments_, env = process.env) {
  const requested = String(env.ALEF_CARGO_JOBS ?? '').trim();
  const jobs = /^[1-9][0-9]*$/.test(requested) ? requested : '1';
  const extra = command === 'fmt' ? ['--all'] : ['--jobs', jobs];
  return [command, '--manifest-path', manifest, ...extra, ...arguments_];
}

function main() {
  const [command, ...arguments_] = process.argv.slice(2);
  if (!command) throw new Error('A Cargo command is required.');
  const result = spawnSync('cargo', cargoArgs(command, arguments_), { cwd: root, stdio: 'inherit' });
  if (result.error) throw result.error;
  process.exit(result.status ?? 1);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) main();

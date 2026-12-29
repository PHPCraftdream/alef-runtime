// SPDX-License-Identifier: MIT OR Apache-2.0
// The `control` scenario: an application started with `--control <NAME>` is driven by the separate
// `alef control <NAME> …` processes - input, scripts, pictures, the log - and nothing else answers.
import { execFile } from 'node:child_process';
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import { join } from 'node:path';
import { inflateSync } from 'node:zlib';

import { prepareSite, startApp } from '../../../lib.mjs';

const PAGE = `<!doctype html><html lang="en"><head><meta charset="utf-8"><title>control</title>
<link rel="stylesheet" href="page.css"><script type="module" src="page.js"></script></head>
<body><input id="field" aria-label="Field"><button id="add">Add one</button><p id="count">0</p>
<p id="keys"></p><div id="box"><div id="tall"></div></div></body></html>`;
const CSS = `body { margin: 0; background: #ff0000 } #box { width: 200px; height: 100px; overflow: auto }
#tall { height: 1000px } #add { display: block; margin: 20px }`;
const SCRIPT = `import { api } from './harness.js';
const at = id => document.getElementById(id);
at('add').addEventListener('click', () => { at('count').textContent = String(Number(at('count').textContent) + 1); });
addEventListener('keydown', event => { if (event.ctrlKey) at('keys').textContent = event.code + (event.shiftKey ? ' shift' : ''); });
console.info('said on the console');
await api.call('log.info', { message: 'said by the application', fields: { step: 1 } });
document.body.dataset.ready = 'yes';
setTimeout(() => { throw new Error('nobody caught this'); }, 0);
`;

/** The pixels of an 8-bit PNG without interlacing, the only kind the runtime writes. */
function pixelsOf(png) {
  const [width, height, channels] = [png.readUInt32BE(16), png.readUInt32BE(20), { 2: 3, 6: 4 }[png[25]]];
  const parts = [];
  for (let at = 8; at < png.length; at += 12 + png.readUInt32BE(at)) {
    if (png.toString('latin1', at + 4, at + 8) === 'IDAT') parts.push(png.subarray(at + 8, at + 8 + png.readUInt32BE(at)));
  }
  const [raw, row] = [inflateSync(Buffer.concat(parts)), width * channels];
  const out = Buffer.alloc(row * height);
  for (let y = 0; y < height; y++) {
    const filter = raw[y * (row + 1)];
    for (let x = 0; x < row; x++) {
      const [left, up, corner] = [x < channels ? 0 : out[y * row + x - channels], y ? out[(y - 1) * row + x] : 0, y && x >= channels ? out[(y - 1) * row + x - channels] : 0];
      const [a, b, c] = [Math.abs(up - corner), Math.abs(left - corner), Math.abs(left + up - 2 * corner)];
      out[y * row + x] = raw[y * (row + 1) + 1 + x] + [0, left, up, (left + up) >> 1, a <= b && a <= c ? left : b <= c ? up : corner][filter];
    }
  }
  return { width, height, channels, out };
}

/** How far two pictures are from each other: how many pixels, where, and by how much at most. */
export function pictureDifference(one, two) {
  const [a, b] = [pixelsOf(one), pixelsOf(two)];
  if (a.width !== b.width || a.height !== b.height || a.channels !== b.channels) return `sizes ${a.width}x${a.height}x${a.channels} and ${b.width}x${b.height}x${b.channels}`;
  const found = new Map();
  let most = 0;
  a.out.forEach((value, at) => {
    const by = Math.abs(value - b.out[at]);
    if (by) found.set(Math.floor(at / a.channels), at);
    most = Math.max(most, by);
  });
  const [xs, ys] = [[...found.keys()].map(at => at % a.width), [...found.keys()].map(at => Math.floor(at / a.width))];
  const range = list => list.reduce(([low, high], value) => [Math.min(low, value), Math.max(high, value)], [Infinity, 0]).join('..');
  return found.size ? `${found.size} pixels by up to ${most}, x ${range(xs)}, y ${range(ys)}` : 'none';
}

export function controlScenarios({ exe, verbose, timeoutMs }) {
  return {
    control: async () => {
      const problems = [];
      const expect = (what, condition, detail = '') => {
        console.log(`    ${condition ? 'ok  ' : 'FAIL'} ${what}${condition ? '' : `: ${detail}`}`);
        if (!condition) problems.push(`${what}: ${detail}`);
      };
      const dir = mkdtempSync(join(os.tmpdir(), 'alef-e2e-control-'));
      const env = {
        ALEF_APP_HOME: join(dir, 'app-home'), ALEF_HOME: join(dir, 'home'),
        ...(process.platform === 'win32' ? { APPDATA: join(dir, 'appdata'), LOCALAPPDATA: join(dir, 'appdata') } : {}),
      };
      const name = `e2e-${process.pid}`;
      // Never `spawnSync`: while it waits nobody reads the log of the application, whose small writes
      // fill a Unix socket after 5 KB, and the application stops in the middle of a line.
      const run = (args, extra = {}) => new Promise(done => {
        execFile(exe, args, { env: { ...process.env, ...extra, ...env }, encoding: 'utf8', timeout: 60000, windowsHide: true },
          (error, stdout, stderr) => done({ ok: !error, out: stdout.trim(), err: stderr.trim() || (error?.killed ? 'no answer in 60 s' : '') }));
      });
      const control = (...args) => run(['control', name, ...args]);
      const site = prepareSite('control', 'dev', { replacements: { ID: 'org.alef.e2e.control' } });
      for (const [file, text] of [['index.html', PAGE], ['page.css', CSS], ['page.js', SCRIPT]]) writeFileSync(join(site, 'dist', file), text);
      let running = startApp({ exe, args: ['run', site, '--control', name], verbose, env });
      try {
        const ready = await control('wait', 'body[data-ready]', '--timeout', String(Math.min(timeoutMs, 50000)));
        expect('the page is waited for', ready.ok, ready.err);

        const pictured = async file => {
          const shot = await control('screenshot', join(dir, file));
          return shot.ok ? readFileSync(join(dir, file)) : shot.err;
        };
        const fresh = await pictured('built.png');

        const second = await run(['run', site, '--control', name], { ALEF_E2E: '1' });
        expect('a second application cannot take the name', !second.ok && second.err.includes('CONTROL_UNAVAILABLE'), JSON.stringify(second));

        for (const target of ['#add', 'text=Add one']) {
          const clicked = await control('click', target);
          expect(`a click finds ${target}`, clicked.ok, clicked.err);
        }
        await control('wait', 'text=2');
        const count = await control('eval', 'Number(document.getElementById("count").textContent)');
        expect('both clicks reached the button', count.out === '2', JSON.stringify(count));

        await control('click', '#field');
        // Letters of any script, whatever the keyboard layout of the machine is.
        await control('type', 'File 1 файл אב');
        const typed = await control('eval', 'document.getElementById("field").value');
        expect('the text is typed as given', typed.out === 'File 1 файл אב', JSON.stringify(typed));
        await control('key', 'Ctrl+Shift+F');
        const keys = await control('eval', 'document.getElementById("keys").textContent');
        expect('a chord carries its modifiers and its place', keys.out === 'KeyF shift', JSON.stringify(keys));

        await control('scroll', '#box', '120');
        let scrolled = { ok: true, out: '0' };
        for (let i = 0; i < 50 && scrolled.ok && !(Number(scrolled.out) > 0); i++) scrolled = await control('eval', 'document.getElementById("box").scrollTop');
        expect('the wheel scrolls down', Number(scrolled.out) > 0, JSON.stringify(scrolled));

        const tree = await control('tree');
        expect('the tree names the controls', /button "Add one"/.test(tree.out) && /input "Field" = "File 1/.test(tree.out), tree.out);

        const picture = join(dir, 'window.png');
        const shot = await control('screenshot', picture);
        expect('a picture is taken', shot.ok, shot.err);
        if (shot.ok) {
          const png = readFileSync(picture);
          const size = [png.readUInt32BE(16), png.readUInt32BE(20)];
          const told = JSON.parse(shot.out);
          expect('the picture is a PNG of the told size', png.toString('latin1', 1, 4) === 'PNG' && size[0] === told.width && size[1] === told.height && size[0] >= 700, `${size} ${shot.out}`);
        }

        let log = { ok: true, out: '' };
        for (let i = 0; i < 50 && log.ok && !log.out.includes('nobody caught this'); i++) log = await control('log');
        expect('the log has the application, the console and the uncaught error',
          /INFO +said by the application \{"step":1\}/.test(log.out) && /INFO +said on the console/.test(log.out) && /ERROR .*nobody caught this/.test(log.out), log.out);
        const errors = await control('log', '--level', 'error');
        expect('the log is filtered by level', errors.ok && errors.out.includes('nobody caught this') && !errors.out.includes('said by'), errors.out);

        const missing = await control('click', '#absent');
        expect('a missing target is an error', !missing.ok && missing.err.includes('CONTROL_FAILED'), JSON.stringify(missing));

        const closed = await control('close');
        expect('the window is closed and the answer arrives', closed.ok, closed.err);
        const exit = await running.waitForExit(timeoutMs);
        expect('the application ends', exit?.code === 0, JSON.stringify(exit));
        const after = await control('tree');
        expect('nobody answers afterwards', !after.ok && after.err.includes('no application answers'), JSON.stringify(after));

        // The shaders of the first run are kept: the next one builds none and draws the same.
        const shaders = join(env.ALEF_HOME, 'cache', 'shaders');
        const kept = () => (existsSync(shaders) ? readdirSync(shaders).map(file => [file, statSync(join(shaders, file)).size, statSync(join(shaders, file)).mtimeMs].join()) : []);
        const before = kept();
        // Mesa and macOS may offer no program binaries; ANGLE and the drivers of Windows do.
        if (process.platform === 'win32') expect('the linked shaders are saved', before.length === 1 && /^[0-9a-f]{16}\.bin,/.test(before[0]), before.join('; '));
        const runAgain = async file => {
          running = startApp({ exe, args: ['run', site, '--control', name], verbose, env });
          const again = await control('wait', 'body[data-ready]', '--timeout', String(Math.min(timeoutMs, 50000)));
          const picture = again.ok ? await pictured(file) : again.err;
          await control('close');
          await running.waitForExit(timeoutMs);
          return picture;
        };
        const saved = await runAgain('saved.png');
        const kept2 = kept();
        const same = Buffer.isBuffer(fresh) && Buffer.isBuffer(saved) && fresh.equals(saved);
        let detail = '';
        if (!same && Buffer.isBuffer(fresh) && Buffer.isBuffer(saved)) {
          // Is it the shaders, or do two runs never look the same here?
          rmSync(shaders, { recursive: true, force: true });
          const rebuilt = await runAgain('rebuilt.png');
          detail = `built and saved: ${pictureDifference(fresh, saved)}; built and built again: ${Buffer.isBuffer(rebuilt) ? pictureDifference(fresh, rebuilt) : rebuilt}`;
        } else if (!same) detail = `${String(fresh).slice(0, 200)} ${String(saved).slice(0, 200)}`;
        expect('saved shaders draw the same picture', same, detail);
        expect('saved shaders are not built again', kept2.join('; ') === before.join('; '), `${before.join('; ')} -> ${kept2.join('; ')}`);
      } finally {
        running.stop();
        await running.waitForExit(15000);
        rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
      }
      return { problems, lines: running.lines };
    },
  };
}

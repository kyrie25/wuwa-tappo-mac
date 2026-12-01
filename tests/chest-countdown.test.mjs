import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { parse } from 'acorn';
import { findSource, profile, root } from './frontend-context.mjs';
import { patchMacChestClock } from '../scripts/patch-frontend.mjs';

const original = findSource(source => source.includes('[main] window layout during open failed'));
const prepared = await readFile(path.join(root, profile.preparedDir, 'assets', original.name), 'utf8');

function countdown(source = prepared) {
  const names = new Set(['Sy', 'Us', 'ur', 'Fo', 'va', 'lo', 'wh']);
  const functions = [];
  function visit(node) {
    if (!node || typeof node !== 'object') return;
    if (node.type === 'FunctionDeclaration' && names.has(node.id.name)) functions.push(source.slice(node.start, node.end));
    for (const value of Object.values(node)) {
      if (Array.isArray(value)) value.forEach(visit);
      else if (value && typeof value === 'object') visit(value);
    }
  }
  visit(parse(source, { sourceType: 'module', ecmaVersion: 'latest' }));
  assert.equal(functions.length, names.size);
  let wall = 1_700_000_000_000, awake = 1000;
  const server = wall + 30_000;
  const env = vm.createContext({
    Date: { now: () => wall }, performance: { now: () => awake },
    S: { isLoggedIn: true, userInfo: { left_treasure_chest: server + 120_000, right_treasure_chest: server + 180_000 } },
    Bn: { value: true }, Qt: { value: 0 }, Zt: { value: 0 }, or: { value: 0 }, rr: { value: 0 },
    Or: 30 * 60_000,
  });
  vm.runInContext(`let Rl=null,sp=0,Wr=null,Yr=null;${functions.join('\n')}`, env);
  return {
    env, server,
    advance(milliseconds, sleeping = false) { wall += milliseconds; if (!sleeping) awake += milliseconds; },
    tick() { env.lo(); return [env.Qt.value, env.Zt.value]; },
  };
}

test('original chest clock reproduces the lost sleep interval', () => {
  const clock = countdown(original.source);
  assert.equal(clock.env.Sy(clock.server), true);
  clock.advance(10_000);
  clock.advance(50_000, true);
  assert.deepEqual(clock.tick(), [110_000, 170_000]);
});

test('server chest deadlines advance a full minute with only ten seconds awake', () => {
  const clock = countdown();
  assert.equal(clock.env.Sy(clock.server), true);
  assert.deepEqual(clock.tick(), [120_000, 180_000]);
  clock.advance(10_000);
  clock.advance(50_000, true);
  assert.deepEqual(clock.tick(), [60_000, 120_000]);
  assert.equal(clock.env.Us(), clock.server + 60_000);
  clock.advance(20_000);
  clock.advance(40_000, true);
  assert.deepEqual(clock.tick(), [0, 60_000]);
});

test('newly started left and right chests include sleep and expire at zero', () => {
  const clock = countdown();
  clock.env.Sy(clock.server);
  clock.env.wh('left');
  clock.advance(60_000, true);
  assert.deepEqual(clock.tick(), [1_740_000, 120_000]);
  clock.env.wh('right');
  clock.advance(10_000);
  clock.advance(50_000, true);
  assert.deepEqual(clock.tick(), [1_680_000, 1_740_000]);
  clock.advance(60 * 60_000, true);
  assert.deepEqual(clock.tick(), [0, 0]);
  assert.equal(clock.env.or.value, 0);
  assert.equal(clock.env.rr.value, 0);
});

test('server resynchronization preserves local chest deadlines and login gates', () => {
  const clock = countdown();
  assert.equal(clock.env.Sy(NaN), false);
  assert.equal(clock.env.Sy(0), false);
  clock.env.Sy(clock.server);
  clock.env.wh('left');
  clock.advance(60_000, true);
  clock.env.Sy(clock.server + 65_000);
  assert.deepEqual(clock.tick(), [1_740_000, 115_000]);
  clock.env.Bn.value = false;
  clock.advance(60_000, true);
  assert.deepEqual(clock.tick(), [1_740_000, 115_000]);
  clock.env.Bn.value = true;
  assert.deepEqual(clock.tick(), [1_680_000, 55_000]);
  clock.env.S.isLoggedIn = false;
  assert.deepEqual(clock.tick(), [0, 0]);
  assert.equal(clock.env.or.value, 0);
  assert.equal(clock.env.rr.value, 0);
});

test('unknown or duplicate upstream chest clocks stop preparation', () => {
  assert.throws(() => patchMacChestClock(''), /Original chest clock changed/);
  assert.throws(() => patchMacChestClock(original.source.replace('Rl=o,sp=', 'Rl=o,other=')), /Original chest clock changed/);
  assert.throws(() => patchMacChestClock(original.source + original.source));
});

test('rebuilt chest variable and function names preserve sleep-aware behavior', () => {
  const aliases = { Sy: 'syncClock', Us: 'currentClock', lo: 'tickChests', wh: 'startChest', Rl: 'serverStamp', sp: 'clockBaseline' };
  function rename(source, names) {
    const edits = new Map();
    function visit(node) {
      if (!node || typeof node !== 'object') return;
      if (node.type === 'Identifier' && Object.hasOwn(names, node.name)) edits.set(node.start, { start: node.start, end: node.end, name: names[node.name] });
      for (const value of Object.values(node)) {
        if (Array.isArray(value)) value.forEach(visit);
        else if (value && typeof value === 'object') visit(value);
      }
    }
    visit(parse(source, { sourceType: 'module', ecmaVersion: 'latest' }));
    for (const edit of [...edits.values()].sort((a, b) => b.start - a.start)) source = source.slice(0, edit.start) + edit.name + source.slice(edit.end);
    return source;
  }
  const patched = patchMacChestClock(rename(original.source, aliases));
  const clock = countdown(rename(patched, Object.fromEntries(Object.entries(aliases).map(([a, b]) => [b, a]))));
  clock.env.Sy(clock.server);
  clock.env.wh('left');
  clock.advance(60_000, true);
  assert.deepEqual(clock.tick(), [1_740_000, 120_000]);
});

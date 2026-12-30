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
  const names = new Set(['yw', 'ii', 'Mn', 'Kr', 'xa', 'Su', 'Jn', 'em']);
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
    Date: { now: () => wall }, performance: { now: () => awake }, console,
    A: { isLoggedIn: true, userInfo: { id: 1, left_treasure_chest: server + 120_000, right_treasure_chest: server + 180_000 } },
    In: 1, St: () => false, We: () => 'tok', tt: value => value,
    zl: async () => ({ id: 1, left_treasure_chest: server + 400_000, right_treasure_chest: server + 180_000 }),
    Kn: { value: true }, Kt: { value: 0 }, Xt: { value: 0 }, Dr: { value: 0 }, Fr: { value: 0 },
    Qo: 30 * 60_000,
  });
  vm.runInContext(`let Zl=null,Bp=0,cr=null,ur=null;${functions.join('\n')}`, env);
  return {
    env, server,
    advance(milliseconds, sleeping = false) { wall += milliseconds; if (!sleeping) awake += milliseconds; },
    tick() { env.Jn(); return [env.Kt.value, env.Xt.value]; },
  };
}

test('original chest clock reproduces the lost sleep interval', () => {
  const clock = countdown(original.source);
  assert.equal(clock.env.yw(clock.server), true);
  clock.advance(10_000);
  clock.advance(50_000, true);
  assert.deepEqual(clock.tick(), [110_000, 170_000]);
});

test('server chest deadlines advance a full minute with only ten seconds awake', () => {
  const clock = countdown();
  assert.equal(clock.env.yw(clock.server), true);
  assert.deepEqual(clock.tick(), [120_000, 180_000]);
  clock.advance(10_000);
  clock.advance(50_000, true);
  assert.deepEqual(clock.tick(), [60_000, 120_000]);
  assert.equal(clock.env.ii(), clock.server + 60_000);
  clock.advance(20_000);
  clock.advance(40_000, true);
  assert.deepEqual(clock.tick(), [0, 60_000]);
});

test('newly started left and right chests include sleep and expire at zero', () => {
  const clock = countdown();
  clock.env.yw(clock.server);
  clock.env.em('left');
  clock.advance(60_000, true);
  assert.deepEqual(clock.tick(), [1_740_000, 120_000]);
  clock.env.em('right');
  clock.advance(10_000);
  clock.advance(50_000, true);
  assert.deepEqual(clock.tick(), [1_680_000, 1_740_000]);
  clock.advance(60 * 60_000, true);
  assert.deepEqual(clock.tick(), [0, 0]);
  assert.equal(clock.env.Dr.value, 0);
  assert.equal(clock.env.Fr.value, 0);
});

test('post-activation cooldown refresh compares expired local deadlines against the wall clock', async () => {
  const clock = countdown();
  clock.env.yw(clock.server);
  clock.env.em('left');
  clock.advance(31 * 60_000, true);
  clock.env.zl = async () => ({ id: 1, left_treasure_chest: clock.server + 40 * 60_000, right_treasure_chest: clock.server + 180_000 });
  await clock.env.Su('tok', 1);
  assert.deepEqual(clock.tick(), [9 * 60_000, 0]);
});

test('server resynchronization preserves local chest deadlines and login gates', () => {
  const clock = countdown();
  assert.equal(clock.env.yw(NaN), false);
  assert.equal(clock.env.yw(0), false);
  clock.env.yw(clock.server);
  clock.env.em('left');
  clock.advance(60_000, true);
  clock.env.yw(clock.server + 65_000);
  assert.deepEqual(clock.tick(), [1_740_000, 115_000]);
  clock.env.Kn.value = false;
  clock.advance(60_000, true);
  assert.deepEqual(clock.tick(), [1_740_000, 115_000]);
  clock.env.Kn.value = true;
  assert.deepEqual(clock.tick(), [1_680_000, 55_000]);
  clock.env.A.isLoggedIn = false;
  assert.deepEqual(clock.tick(), [0, 0]);
  assert.equal(clock.env.Dr.value, 0);
  assert.equal(clock.env.Fr.value, 0);
});

test('unknown or duplicate upstream chest clocks stop preparation', () => {
  assert.throws(() => patchMacChestClock(''), /Original chest clock changed/);
  assert.throws(() => patchMacChestClock(original.source.replace('Zl=r,Bp=', 'Zl=r,other=')), /Original chest clock changed/);
  assert.throws(() => patchMacChestClock(original.source + original.source));
});

test('rebuilt chest variable and function names preserve sleep-aware behavior', () => {
  const aliases = { yw: 'syncClock', ii: 'currentClock', Su: 'refreshChests', Jn: 'tickChests', em: 'startChest', Zl: 'serverStamp', Bp: 'clockBaseline' };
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
  clock.env.yw(clock.server);
  clock.env.em('left');
  clock.advance(60_000, true);
  assert.deepEqual(clock.tick(), [1_740_000, 120_000]);
});

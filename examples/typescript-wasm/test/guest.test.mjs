import { registerHooks } from 'node:module';
import assert from 'node:assert/strict';
import { test } from 'node:test';

const textModule = 'sculith:plugin/text@0.1.0';
const hooks = registerHooks({
  resolve(specifier, context, next) {
    if (specifier === textModule) {
      return {
        shortCircuit: true,
        url: 'data:text/javascript,export const TextComponent = { text: (plain) => ({plain}) };',
      };
    }
    return next(specifier, context);
  },
});
const guest = await import('../src/guest.ts');
hooks.deregister();

test('load registers one explicit WIT join handler', () => {
  const calls = [];
  guest.initPlugin();
  guest.onLoad({ registerEvent: (...args) => calls.push(args) });
  assert.deepEqual(calls, [[1, 'player-join-event', 'lowest', true]]);
  assert.equal(guest.metadata.getMetadata().name, 'welcome-ts');
  guest.onUnload({});
});

test('join delivers through the typed text and player host calls', () => {
  const messages = [];
  const event = {
    tag: 'player-join-event',
    val: {
      cancelled: false,
      player: {
        getName: () => 'Explorer',
        sendSystemMessage: (...args) => messages.push(args),
      },
      joinMessage: { plain: 'Original announcement' },
    },
  };
  assert.strictEqual(guest.handleEvent(1, {}, event), event);
  assert.deepEqual(messages, [[{ plain: 'Welcome to Sculith, Explorer!' }, false]]);
  assert.equal(event.val.joinMessage.plain, 'Original announcement');
});

test('cancelled joins, other subscriptions, and other events never touch a player', () => {
  const cancelled = { tag: 'player-join-event', val: { cancelled: true } };
  const mismatched = { tag: 'player-join-event', val: { cancelled: false } };
  const other = { tag: 'server-tick-start-event', val: {} };
  assert.strictEqual(guest.handleEvent(1, {}, cancelled), cancelled);
  assert.strictEqual(guest.handleEvent(2, {}, mismatched), mismatched);
  assert.strictEqual(guest.handleEvent(1, {}, other), other);
});

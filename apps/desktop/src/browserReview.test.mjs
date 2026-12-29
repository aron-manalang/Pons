import assert from 'node:assert/strict';
import { test } from 'node:test';
import { matchesBrowserReview } from './browserReview.ts';

const card = { conversation: 'chat A', actor: 'agent', run: '42', origin: 'https://example.test:8443',
  revision: 'f'.repeat(32), approved: false };
const matches = (changes = {}, repo = 'book', chat = 'chat A') =>
  matchesBrowserReview({ repo: 'book', card: { ...card, ...changes } }, repo, chat);

test('site controls belong to the current host and thread', () => {
  assert.ok(matches());
  assert.ok(matches({ approved: true }));
  assert.equal(matches({}, 'mini'), false);
  assert.equal(matches({}, 'book', 'chat B'), false);
  for (const bad of [{ actor: 'a\u202eb' }, { run: '' }, { revision: 'old' }, { approved: 'false' }]) {
    assert.equal(matches(bad), false);
  }
});

test('review only shows an exact canonical HTTPS origin', () => {
  for (const origin of ['http://example.test', 'https://example.test/path', 'https://example.test?token=hidden',
    'https://example.test#secret', 'https://user@example.test', 'javascript:void(0)', 'invalid']) {
    assert.equal(matches({ origin }), false);
  }
});

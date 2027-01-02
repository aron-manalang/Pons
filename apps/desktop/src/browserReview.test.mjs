import assert from 'node:assert/strict';
import { test } from 'node:test';
import { localBrowserPreview, matchesBrowserFrame, matchesBrowserReview } from './browserReview.ts';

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

test('viewport pixels require the active approved host, chat, revision and exact bounded size', () => {
  const control = { repo: 'book', card: { ...card, approved: true } };
  const frame = { repo: 'book', conversation: card.conversation, revision: card.revision,
    width: 2, height: 1, rgba: new Uint8ClampedArray(8) };
  assert.ok(matchesBrowserFrame(control, frame));
  assert.equal(matchesBrowserFrame({ ...control, card }, frame), false);
  for (const wrong of [{repo:'mini'}, {conversation:'chat B'}, {revision:'a'.repeat(32)}, {width:0},
    {height:0.5,width:4}, {width:2561,rgba:new Uint8ClampedArray(2561*4)}, {height:1601,rgba:new Uint8ClampedArray(1601*8)},
    {rgba:new Uint8ClampedArray(7)}, {rgba:new Uint8Array(8)}]) {
    assert.equal(matchesBrowserFrame(control, { ...frame, ...wrong }), false);
  }
});

test('compact previews validate scope and byte count before presentation', async () => {
  const frame = { repo: 'book', conversation: card.conversation, revision: card.revision,
    width: 1, height: 1, rgba: '/wAA/w==' };
  const decode = changes => localBrowserPreview(frame.repo, frame.conversation,
    async () => ({ ...frame, ...changes }))(card.revision, new AbortController().signal);
  assert.deepEqual((await decode({})).rgba, new Uint8ClampedArray([255, 0, 0, 255]));
  for (const bad of [{ repo: 'mini' }, { conversation: 'other' }, { revision: '0'.repeat(32) },
    { width: 2561 }, { height: -1 }, { rgba: '/wAA' }, { rgba: 'AAAAAAAA' }, { rgba: '!!!!!!!!' }]) {
    await assert.rejects(decode(bad));
  }
});

test('cancelled previews skip the request or discard its result before decoding', async () => {
  const controller = new AbortController();
  let calls = 0;
  const preview = localBrowserPreview('book', card.conversation, async () => {
    calls++;
    controller.abort();
    return null;
  });
  for (let i = 0; i < 2; i++) await assert.rejects(preview(card.revision, controller.signal), { name: 'AbortError' });
  assert.equal(calls, 1);
});

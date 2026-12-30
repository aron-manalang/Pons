import assert from 'node:assert/strict';
import { test } from 'node:test';
import { readingPosition, readingOffset } from './readingPosition.ts';

function view(scrollTop, rows) {
  const replies = rows.map(([seq, start, height]) => ({
    dataset: { reply: String(seq) },
    getBoundingClientRect: () => ({ top: start - scrollTop + 50, bottom: start - scrollTop + height + 50 }),
  }));
  return {
    scrollTop,
    getBoundingClientRect: () => ({ top: 50, bottom: 350 }),
    querySelectorAll: () => replies,
    querySelector: selector => replies.find(r => selector.endsWith(`[data-reply="${r.dataset.reply}"]`)),
  };
}

test('return to the most visible reply after activity details close', () => {
  const saved = readingPosition(view(640, [[1, 10, 40], [3, 629, 13], [9, 648, 500], [12, 1200, 400]]));
  assert.deepEqual(saved, { seq: 9, inset: 8 });
  assert.equal(readingOffset(view(0, [[9, 158, 500]]), saved), 150);
  assert.equal(readingOffset(view(42, [[9, 158, 500]]), saved), 150);
  assert.equal(readingOffset(view(0, [[12, 158, 500]]), saved), undefined);
});

test('partial replies keep their inset and non-prose views keep the raw offset', () => {
  const saved = readingPosition(view(500, [[3, 200, 800]]));
  assert.equal(readingOffset(view(0, [[3, 80, 800]]), saved), 380);
  const tools = readingPosition(view(275, [[1, 20, 20], [3, 610, 100]]));
  assert.equal(readingOffset(view(0, []), tools), 275);
});

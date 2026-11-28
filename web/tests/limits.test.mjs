// The upload limits as the account page reads and writes them.
import { test } from 'node:test';
import assert from 'node:assert/strict';

import { exactUnits, parseUnits } from '../ui.js';

test('an amount typed as units becomes atto, and reads back the same', () => {
  assert.equal(parseUnits('10'), '10000000000000000000');
  assert.equal(parseUnits('0.01'), '10000000000000000');
  assert.equal(parseUnits(' 2,5 '), '2500000000000000000', 'a decimal comma');
  assert.equal(parseUnits('.5'), '500000000000000000');
  assert.equal(parseUnits('0.000000000000000001'), '1', 'eighteen decimals');
  for (const v of ['10', '0.01', '2.5', '0.000000000000000001', '1234.5678']) {
    assert.equal(exactUnits(parseUnits(v)), v, `${v} reads back`);
  }
});

test('what is not an amount above 0 is refused', () => {
  for (const bad of ['', ' ', '0', '0.0', '-1', '1e3', 'abc', '1.2.3', '0.0000000000000000001', '.']) {
    assert.equal(parseUnits(bad), null, JSON.stringify(bad));
  }
  assert.equal(exactUnits('not a number'), '');
  assert.equal(exactUnits('0'), '0');
});

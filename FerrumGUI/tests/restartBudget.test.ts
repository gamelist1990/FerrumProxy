import { expect, test } from 'bun:test';
import { RestartBudget } from '../src/restartBudget.js';

test('rapid exits consume five attempts per instance; reset only after the window or explicit stop', () => {
  const budget = new RestartBudget();
  let now = 0;
  for (let n = 1; n <= 5; n++) {
    expect(budget.next('conflict', now)).toBe(n);
    now += n * 1000 + 1500;
  }
  expect(budget.next('conflict', now)).toBeNull();
  expect(budget.next('other', now)).toBe(1);
  expect(budget.next('conflict', 59_999)).toBeNull();
  expect(budget.next('conflict', 60_000)).toBe(1);
  budget.delete('other');
  expect(budget.next('other', 60_000)).toBe(1);
});

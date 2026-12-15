// Preserve the original five attempts per minute, including children which
// spawn successfully but fail while binding their listeners.
export class RestartBudget {
  readonly limit = 5;
  private readonly attempts = new Map<string, { count: number; firstAttemptAt: number }>();

  next(instanceId: string, now = Date.now()): number | null {
    let state = this.attempts.get(instanceId);
    if (!state || now - state.firstAttemptAt >= 60_000) {
      state = { count: 0, firstAttemptAt: now };
      this.attempts.set(instanceId, state);
    }
    if (state.count >= this.limit) return null;
    return ++state.count;
  }

  delete(instanceId: string): void {
    this.attempts.delete(instanceId);
  }
}

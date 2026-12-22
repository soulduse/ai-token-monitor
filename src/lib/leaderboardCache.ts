// Instance-scoped. An upload invalidates even a pending read of the same range.
export class LeaderboardCache<T> {
  private reads = new Map<string, {
    provider: string;
    from: string;
    to: string;
    expires: number;
    result: Promise<T>;
  }>();

  invalidate(matches: (provider: string) => boolean, day?: string) {
    for (const [key, entry] of this.reads) {
      if (matches(entry.provider) && (!day || (entry.from <= day && day <= entry.to))) {
        this.reads.delete(key);
      }
    }
  }

  read(provider: string, from: string, to: string, fetch: () => Promise<T>, force = false) {
    const key = JSON.stringify([provider, from, to]);
    const cached = this.reads.get(key);
    if (cached && (cached.expires === Infinity || (!force && cached.expires > Date.now()))) {
      return cached.result;
    }
    this.reads.delete(key);
    if (this.reads.size >= 24) this.reads.delete(this.reads.keys().next().value!);
    const entry = { provider, from, to, expires: Infinity, result: fetch() };
    this.reads.set(key, entry);
    entry.result.then(
      () => { entry.expires = Date.now() + 30 * 60_000; },
      () => { if (this.reads.get(key) === entry) this.reads.delete(key); },
    );
    return entry.result;
  }
}

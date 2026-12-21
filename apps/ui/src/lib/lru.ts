/** A size-weighted LRU on top of Map's insertion order. */
export class Lru<K, V> {
  readonly #map = new Map<K, { value: V; weight: number }>();
  #total = 0;

  constructor(
    readonly capacity: number,
    readonly weigh: (value: V) => number = () => 1,
  ) {}

  get size(): number {
    return this.#map.size;
  }

  get total(): number {
    return this.#total;
  }

  get(key: K): V | undefined {
    const hit = this.#map.get(key);
    if (!hit) return undefined;
    this.#map.delete(key);
    this.#map.set(key, hit);
    return hit.value;
  }

  set(key: K, value: V): void {
    const old = this.#map.get(key);
    if (old) {
      this.#total -= old.weight;
      this.#map.delete(key);
    }
    const weight = this.weigh(value);
    this.#map.set(key, { value, weight });
    this.#total += weight;
    for (const [k, v] of this.#map) {
      if (this.#total <= this.capacity || this.#map.size === 1) break;
      this.#map.delete(k);
      this.#total -= v.weight;
    }
  }
}

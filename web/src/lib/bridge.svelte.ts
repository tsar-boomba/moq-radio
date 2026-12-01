// Bridge from @moq/signals to Svelte

import type { Signals } from '@moq/net';
import { createSubscriber } from 'svelte/reactivity';

/** Only subscribes while something reads it */
export class Reactive<T> {
    readonly #getter: Signals.Getter<T>;
    readonly #track: () => void;

    constructor(getter: Signals.Getter<T>) {
        this.#getter = getter;
        this.#track = createSubscriber((update) => getter.subscribe(() => update()));
    }

    get current(): T {
        this.#track();
        return this.#getter.peek();
    }
}

export function reactive<T>(getter: Signals.Getter<T>): Reactive<T> {
    return new Reactive(getter);
}

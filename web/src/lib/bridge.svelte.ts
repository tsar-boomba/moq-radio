// Bridge from @moq/signals to Svelte reactivity. The radio core knows nothing about Svelte;
// components read `.current` and re-render when the underlying signal changes.

import type { Signals } from '@moq/net';
import { createSubscriber } from 'svelte/reactivity';

/** Svelte-reactive view of a signal. Subscribes only while something in Svelte reads it. */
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

/** Shorthand for `new Reactive(getter)`. */
export function reactive<T>(getter: Signals.Getter<T>): Reactive<T> {
    return new Reactive(getter);
}

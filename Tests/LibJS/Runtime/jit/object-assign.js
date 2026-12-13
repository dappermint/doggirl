test("Object.assign rechecks the prototype after copying several sources", () => {
    const assign = new Function("a", "b", "c", "return Object.assign({}, a, b, c);");
    const first = { first: 1 };
    const second = { second: 2, first: 3 };
    const third = Object.freeze({ last: 4 });
    jit.prepare(assign);
    for (let i = 0; i < 10; ++i) assign(first, second, third);
    expect(jit.compile(assign)).toBe(jit.enabled);
    expect(assign(first, second, third)).toEqual({ first: 3, second: 2, last: 4 });

    let received;
    Object.defineProperty(Object.prototype, "second", {
        configurable: true,
        set(value) {
            received = value;
            this.first += value;
        },
    });
    try {
        const result = assign(first, second, third);
        expect(received).toBe(2);
        expect(Object.hasOwn(result, "second")).toBeFalse();
        expect(result.first).toBe(3);
        expect(result.last).toBe(4);
    } finally {
        delete Object.prototype.second;
    }
});

test("Object.assign observes a getter installed on a previously copied source", () => {
    const assign = new Function("target", "a", "b", "return Object.assign(target, a, b);");
    const first = { a: 1 };
    const second = { b: 2, c: 3 };
    jit.prepare(assign);
    for (let i = 0; i < 10; ++i) assign({}, first, second);
    expect(jit.compile(assign)).toBe(jit.enabled);
    expect(assign({}, first, second)).toEqual({ a: 1, b: 2, c: 3 });

    const target = {};
    let calls = 0;
    Object.defineProperty(second, "b", {
        get() {
            ++calls;
            delete second.c;
            return target.a + 1;
        },
    });
    expect(assign(target, first, second)).toBe(target);
    expect(calls).toBe(1);
    expect(target).toEqual({ a: 1, b: 2 });
});

test("Object.assign respects lazy read-only properties on a function with a null prototype", () => {
    const assign = new Function("target", "source", "return Object.assign(target, source);");
    const source = { before: 1, name: "replacement", after: 2 };
    jit.prepare(assign);
    for (let i = 0; i < 10; ++i) assign(Object.create(null), source);
    expect(jit.compile(assign)).toBe(jit.enabled);

    const target = Object.setPrototypeOf(function original() {}, null);
    expect(() => assign(target, source)).toThrow(TypeError);
    expect(target.before).toBe(1);
    expect(target.name).toBe("original");
    expect(Object.hasOwn(target, "after")).toBeFalse();
});

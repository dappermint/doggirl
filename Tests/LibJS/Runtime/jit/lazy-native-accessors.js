test("the first ordinary read materializes a native getter on its holder", () => {
    const map = new Map([["key", 1]]);
    expect(map.size).toBe(1);
    expect(new Set().size).toBe(0);
    expect(new Uint8Array(3).length).toBe(3);
    expect(/abc/.source).toBe("abc");

    const getter = Object.getOwnPropertyDescriptor(Map.prototype, "size").get;
    expect(getter.call(map)).toBe(1);
    expect(Reflect.get(Map.prototype, "size", map)).toBe(1);
    expect(() => Reflect.get(map, "size", {})).toThrow(TypeError);
    expect(Object.getOwnPropertyDescriptor(Map.prototype, "size").get).toBe(getter);
});

test("compiled Reflect.get honours accessors and the supplied receiver", () => {
    const read = new Function("o", "key", "receiver", "return Reflect.get(o, key, receiver);");
    const data = { size: 42 };
    jit.prepare(read);
    for (let i = 0; i < 10; ++i) read(data, "size", data);
    expect(jit.compile(read)).toBe(jit.enabled);

    const receiver = new Set([1, 2]);
    expect(read(Set.prototype, "size", receiver)).toBe(2);
    expect(() => read(Set.prototype, "size", data)).toThrow(TypeError);
    const holder = {
        get size() {
            return this.value;
        },
    };
    expect(read(holder, "size", { value: 12 })).toBe(12);
    Object.defineProperty(holder, "size", { get: undefined });
    expect(read(holder, "size", receiver)).toBeUndefined();
});

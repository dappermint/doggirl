// JIT code calls hot builtin helpers without a native frame and falls back cleanly on spec edge cases.
//
// NB: Functions are built via new Function so LIBJS_TEST_REPEAT compiles fresh executables on every run.

function compiled(parameters, body, warm_up) {
    const f = new Function(...parameters, body);
    jit.prepare(f);
    for (let i = 0; i < 10; ++i) warm_up(f);
    expect(jit.compile(f)).toBe(jit.enabled);
    return f;
}

describe("HelperCall and ProbeHasProperty intrinsics in compiled code", () => {
    test("Array.isArray", () => {
        const check = compiled(["x"], "return Array.isArray(x);", f => f([1]));
        const checkEmpty = compiled([], "return Array.isArray();", f => f());
        expect(check([1, 2])).toBeTrue();
        expect(check([])).toBeTrue();
        expect(check({})).toBeFalse();
        expect(check(null)).toBeFalse();
        expect(check(undefined)).toBeFalse();
        expect(check(42)).toBeFalse();
        expect(check("str")).toBeFalse();
        expect(check(Symbol())).toBeFalse();
        expect(checkEmpty()).toBeFalse();

        const proxyArray = new Proxy([], {});
        const proxyObj = new Proxy({}, {});
        expect(check(proxyArray)).toBeTrue();
        expect(check(proxyObj)).toBeFalse();
        const revocable = Proxy.revocable([], {});
        revocable.revoke();
        expect(() => check(revocable.proxy)).toThrow(TypeError);
    });

    test("Array.prototype.pop and shift", () => {
        const pop = compiled(["a"], "return a.pop();", f => {
            const arr = [1, 2];
            f(arr);
        });
        const shift = compiled(["a"], "return a.shift();", f => {
            const arr = [1, 2];
            f(arr);
        });

        const packed = [10, 20, 30];
        expect(pop(packed)).toBe(30);
        expect(packed).toEqual([10, 20]);
        expect(shift(packed)).toBe(10);
        expect(packed).toEqual([20]);
        expect(pop(packed)).toBe(20);
        expect(pop(packed)).toBeUndefined();
        expect(shift(packed)).toBeUndefined();
        expect(jit.exitCount(pop)).toBe(0);
        expect(jit.exitCount(shift)).toBe(0);

        const holey = [1, , 3];
        expect(pop(holey)).toBe(3);
        expect(holey.length).toBe(2);
        const holeyShift = [, 2, , 4];
        expect(shift(holeyShift)).toBeUndefined();
        expect(holeyShift.length).toBe(3);
        expect(0 in holeyShift).toBeTrue();
        expect(1 in holeyShift).toBeFalse();

        const frozen = Object.freeze([]);
        expect(() => pop(frozen)).toThrow(TypeError);
        expect(() => shift(frozen)).toThrow(TypeError);

        const nonWritableLen = [1, 2];
        Object.defineProperty(nonWritableLen, "length", { writable: false });
        expect(() => pop(nonWritableLen)).toThrow(TypeError);
        expect(() => shift(nonWritableLen)).toThrow(TypeError);

        const popCall = compiled(["a"], "return Array.prototype.pop.call(a);", f => {
            const arr = [1, 2];
            f(arr);
        });
        const shiftCall = compiled(["a"], "return Array.prototype.shift.call(a);", f => {
            const arr = [1, 2];
            f(arr);
        });
        const arrayLike = { 0: "a", 1: "b", length: 2 };
        expect(popCall(arrayLike)).toBe("b");
        expect(arrayLike.length).toBe(1);
        expect(shiftCall(arrayLike)).toBe("a");
        expect(arrayLike.length).toBe(0);
    });

    test("Array.prototype.slice direct, forwarded, and arguments", () => {
        const slice0 = compiled(["a"], "return a.slice();", f => f([1, 2, 3]));
        const slice1 = compiled(["a", "s"], "return a.slice(s);", f => f([1, 2, 3], 1));
        const slice2 = compiled(["a", "s", "e"], "return a.slice(s, e);", f => f([1, 2, 3], 1, 2));
        const sliceCall = compiled(["a", "s"], "return Array.prototype.slice.call(a, s);", f => f([1, 2, 3], 1));
        const sliceArgs = compiled(
            [],
            "return Array.prototype.slice.call(arguments, 1);",
            f => f(10, 20, 30)
        );

        expect(slice0([1, 2, 3])).toEqual([1, 2, 3]);
        expect(slice0([])).toEqual([]);
        expect(slice1([1, 2, 3, 4], -2)).toEqual([3, 4]);
        expect(slice1([1, 2, 3], undefined)).toEqual([1, 2, 3]);
        expect(slice2([1, 2, 3, 4], 1, 3)).toEqual([2, 3]);
        expect(slice2([1, 2, 3], 2, 1)).toEqual([]);
        expect(slice2([1, 2, 3], -3, undefined)).toEqual([1, 2, 3]);
        expect(sliceCall(["a", "b", "c"], 1)).toEqual(["b", "c"]);
        expect(sliceArgs(1, 2, 3, 4)).toEqual([2, 3, 4]);
        expect(jit.exitCount(slice0)).toBe(0);
        expect(jit.exitCount(slice1)).toBe(0);
        expect(jit.exitCount(slice2)).toBe(0);
        expect(jit.exitCount(sliceCall)).toBe(0);

        const holey = [1, , 3];
        const slicedHoley = slice0(holey);
        expect(1 in slicedHoley).toBeFalse();
        expect(slicedHoley).toEqual([1, , 3]);

        class CustomArray extends Array {}
        const custom = new CustomArray(1, 2, 3);
        expect(slice0(custom) instanceof CustomArray).toBeTrue();

        let sideEffects = 0;
        const idxObj = {
            valueOf() {
                ++sideEffects;
                return 1;
            },
        };
        expect(slice1([10, 20, 30], idxObj)).toEqual([20, 30]);
        expect(sideEffects).toBe(1);
    });

    test("Array.prototype.indexOf and includes", () => {
        const indexOf1 = compiled(["a", "v"], "return a.indexOf(v);", f => f([1, 2, 3], 2));
        const indexOf2 = compiled(["a", "v", "i"], "return a.indexOf(v, i);", f => f([1, 2, 3], 2, 0));
        const includes1 = compiled(["a", "v"], "return a.includes(v);", f => f([1, 2, 3], 2));
        const includes2 = compiled(["a", "v", "i"], "return a.includes(v, i);", f => f([1, 2, 3], 2, 0));

        expect(indexOf1([10, 20, 30], 20)).toBe(1);
        expect(indexOf1([10, NaN, 30], NaN)).toBe(-1);
        expect(indexOf1([-0], +0)).toBe(0);
        expect(indexOf2([1, 2, 1, 2], 1, -2)).toBe(2);
        expect(indexOf2([1, 2, 3], 1, undefined)).toBe(0);
        expect(indexOf2([1, 2, 3], 1, Infinity)).toBe(-1);
        expect(includes1([10, NaN, 30], NaN)).toBeTrue();
        expect(includes1([-0], +0)).toBeTrue();
        expect(includes2([1, 2, 3], 2, -2)).toBeTrue();
        expect(includes2([1, 2, 3], 1, -2)).toBeFalse();
        expect(includes2([1, 2, 3], 1, undefined)).toBeTrue();
        expect(jit.exitCount(indexOf1)).toBe(0);
        expect(jit.exitCount(indexOf2)).toBe(0);
        expect(jit.exitCount(includes1)).toBe(0);
        expect(jit.exitCount(includes2)).toBe(0);

        const throwingFromIndex = {
            valueOf() {
                throw new Error("should not evaluate");
            },
        };
        expect(indexOf2([], 1, throwingFromIndex)).toBe(-1);
        expect(includes2([], 1, throwingFromIndex)).toBeFalse();

        const sparse = [, ,];
        Object.defineProperty(Array.prototype, 1, {
            configurable: true,
            get() {
                return "from-proto";
            },
        });
        try {
            expect(indexOf1(sparse, "from-proto")).toBe(1);
            expect(includes1(sparse, "from-proto")).toBeTrue();
        } finally {
            delete Array.prototype[1];
        }
    });

    test("Array.prototype.join", () => {
        const join0 = compiled(["a"], "return a.join();", f => f(["a", "b"]));
        const join1 = compiled(["a", "s"], "return a.join(s);", f => f(["a", "b"], "-"));

        expect(join0(["x", "y", "z"])).toBe("x,y,z");
        expect(join0([1, true, false, null, undefined, "end"])).toBe("1,true,false,,,end");
        expect(join0(["solo"])).toBe("solo");
        expect(join0([null])).toBe("");
        expect(join0([])).toBe("");
        expect(join1(["a", "b"], "")).toBe("ab");
        expect(join1(["a", "b"], undefined)).toBe("a,b");
        expect(join1(["a", "b"], "|")).toBe("a|b");
        expect(jit.exitCount(join0)).toBe(0);
        expect(jit.exitCount(join1)).toBe(0);

        expect(join0([{ toString: () => "obj" }, 2])).toBe("obj,2");
        expect(() => join0([Symbol("s")])).toThrow(TypeError);
        expect(() =>
            join1([], {
                toString() {
                    throw new RangeError("sep");
                },
            })
        ).toThrow(RangeError);

        const cyclic = [null];
        cyclic[0] = {
            toString() {
                cyclic[0] = "packed";
                return join0(cyclic);
            },
        };
        expect(join0(cyclic)).toBe("");
    });

    test("String.prototype.split and replace", () => {
        const split1 = compiled(["s", "sep"], "return s.split(sep);", f => f("a,b", ","));
        const split2 = compiled(["s", "sep", "lim"], "return s.split(sep, lim);", f => f("a,b,c", ",", 2));
        const replace2 = compiled(["s", "a", "b"], "return s.replace(a, b);", f => f("hello", "l", "L"));

        expect(split1("a,b,c", ",")).toEqual(["a", "b", "c"]);
        expect(split1("abc", "")).toEqual(["a", "b", "c"]);
        expect(split1("", "")).toEqual([]);
        expect(split1("", ",")).toEqual([""]);
        expect(split2("a,b,c", ",", 2)).toEqual(["a", "b"]);
        expect(split2("a,b,c", ",", 0)).toEqual([]);
        expect(split2("a,b,c", ",", -1)).toEqual(["a", "b", "c"]);
        expect(split2("a,b,c", ",", undefined)).toEqual(["a", "b", "c"]);
        expect(replace2("foobar", "bar", "baz")).toBe("foobaz");
        expect(replace2("foobar", "qux", "baz")).toBe("foobar");
        expect(replace2("foobar", "bar", "[$&|$$|$`|$']")).toBe("foo[bar|$|foo|]");
        expect(jit.exitCount(split1)).toBe(0);
        expect(jit.exitCount(split2)).toBe(0);
        expect(jit.exitCount(replace2)).toBe(0);

        expect(split1("a1b2c", /\d/)).toEqual(["a", "b", "c"]);
        expect(split2("a,b,c", ",", { valueOf: () => 2 })).toEqual(["a", "b"]);
        expect(replace2("a1b2", /\d/, "X")).toBe("aXb2");
        expect(replace2("hello", "l", m => m.toUpperCase())).toBe("heLlo");
    });

    test("Object helpers and Object.prototype.toString.call", () => {
        const values = compiled(["o"], "return Object.values(o);", f => f({ a: 1, b: 2 }));
        const entries = compiled(["o"], "return Object.entries(o);", f => f({ a: 1, b: 2 }));
        const create1 = compiled(["p"], "return Object.create(p);", f => f({ a: 1 }));
        const create2 = compiled(["p", "d"], "return Object.create(p, d);", f => f(null, undefined));
        const getProto = compiled(["o"], "return Object.getPrototypeOf(o);", f => f({}));
        const hasOwn = compiled(["o", "k"], "return Object.hasOwn(o, k);", f => f({ a: 1 }, "a"));
        const toStr = compiled(["v"], "return Object.prototype.toString.call(v);", f => f({}));

        expect(values({ x: 10, y: 20 })).toEqual([10, 20]);
        expect(values({})).toEqual([]);
        expect(entries({ x: 10, y: 20 })).toEqual([["x", 10], ["y", 20]]);
        expect(entries({})).toEqual([]);

        const proto = { inherited: 9 };
        const child = create1(proto);
        expect(child.inherited).toBe(9);
        expect(getProto(child)).toBe(proto);
        const nullProto = create2(null, undefined);
        expect(getProto(nullProto)).toBeNull();
        expect(hasOwn(child, "inherited")).toBeFalse();
        expect(hasOwn(proto, "inherited")).toBeTrue();
        const sym = Symbol("k");
        const withSym = { [sym]: 123 };
        expect(hasOwn(withSym, sym)).toBeTrue();
        expect(hasOwn(withSym, { toString: () => "missing" })).toBeFalse();

        const arrObj = [1, 2];
        toStr(arrObj);
        const toStrExitsAfterWarm = jit.exitCount(toStr);
        expect(toStrExitsAfterWarm).toBeLessThanOrEqual(1);
        expect(toStr({})).toBe("[object Object]");
        expect(toStr(arrObj)).toBe("[object Array]");
        expect(toStr(undefined)).toBe("[object Undefined]");
        expect(toStr(null)).toBe("[object Null]");
        expect(jit.exitCount(values)).toBe(0);
        expect(jit.exitCount(entries)).toBe(0);
        expect(jit.exitCount(create1)).toBe(0);
        expect(jit.exitCount(create2)).toBe(0);
        expect(jit.exitCount(getProto)).toBe(0);
        expect(jit.exitCount(toStr)).toBe(toStrExitsAfterWarm);

        const withGetter = {
            get a() {
                return 77;
            },
        };
        expect(values(withGetter)).toEqual([77]);
        expect(entries(withGetter)).toEqual([["a", 77]]);

        const dict = { a: 1, b: 2, c: 3 };
        delete dict.b;
        expect(values(dict)).toEqual([1, 3]);
        expect(entries(dict)).toEqual([["a", 1], ["c", 3]]);

        const defined = create2(proto, { own: { value: 5, enumerable: true } });
        expect(defined.own).toBe(5);
        expect(() => create1(123)).toThrow(TypeError);
        expect(getProto(123)).toBe(Number.prototype);
        const proxied = new Proxy({}, { getPrototypeOf: () => Array.prototype });
        expect(getProto(proxied)).toBe(Array.prototype);
        expect(() => hasOwn(null, "a")).toThrow(TypeError);

        const tagged = {};
        expect(toStr(tagged)).toBe("[object Object]");
        tagged[Symbol.toStringTag] = "Custom";
        expect(toStr(tagged)).toBe("[object Custom]");
        expect(toStr(42)).toBe("[object Number]");
    });

    test("Map.delete, Set.delete, WeakMap and WeakSet helpers", () => {
        const mapDel = compiled(["m", "k"], "return m.delete(k);", f => f(new Map([[1, 2]]), 1));
        const setDel = compiled(["s", "k"], "return s.delete(k);", f => f(new Set([1]), 1));
        const wmGet = compiled(["w", "k"], "return w.get(k);", f => f(new WeakMap(), {}));
        const wmHas = compiled(["w", "k"], "return w.has(k);", f => f(new WeakMap(), {}));
        const wmSet = compiled(["w", "k", "v"], "return w.set(k, v);", f => f(new WeakMap(), {}, 1));
        const wmDel = compiled(["w", "k"], "return w.delete(k);", f => f(new WeakMap(), {}));
        const wsHas = compiled(["w", "k"], "return w.has(k);", f => f(new WeakSet(), {}));
        const wsAdd = compiled(["w", "k"], "return w.add(k);", f => f(new WeakSet(), {}));
        const wsDel = compiled(["w", "k"], "return w.delete(k);", f => f(new WeakSet(), {}));

        const m = new Map([[0, "zero"], [NaN, "nan"]]);
        expect(mapDel(m, -0)).toBeTrue();
        expect(mapDel(m, -0)).toBeFalse();
        expect(mapDel(m, NaN)).toBeTrue();

        const s = new Set([0, NaN]);
        expect(setDel(s, -0)).toBeTrue();
        expect(setDel(s, -0)).toBeFalse();
        expect(setDel(s, NaN)).toBeTrue();

        const k1 = {};
        const k2 = Symbol("unregistered");
        const wm = new WeakMap();
        expect(wmSet(wm, k1, "v1")).toBe(wm);
        expect(wmSet(wm, k2, "v2")).toBe(wm);
        expect(wmHas(wm, k1)).toBeTrue();
        expect(wmGet(wm, k1)).toBe("v1");
        expect(wmGet(wm, k2)).toBe("v2");
        expect(wmGet(wm, 123)).toBeUndefined();
        expect(wmHas(wm, 123)).toBeFalse();
        expect(wmDel(wm, 123)).toBeFalse();
        expect(wmDel(wm, k1)).toBeTrue();
        expect(wmHas(wm, k1)).toBeFalse();

        const ws = new WeakSet();
        expect(wsAdd(ws, k1)).toBe(ws);
        expect(wsAdd(ws, k2)).toBe(ws);
        expect(wsHas(ws, k1)).toBeTrue();
        expect(wsHas(ws, k2)).toBeTrue();
        expect(wsHas(ws, "nope")).toBeFalse();
        expect(wsDel(ws, "nope")).toBeFalse();
        expect(wsDel(ws, k1)).toBeTrue();
        expect(wsHas(ws, k1)).toBeFalse();

        expect(jit.exitCount(mapDel)).toBe(0);
        expect(jit.exitCount(setDel)).toBe(0);
        expect(jit.exitCount(wmGet)).toBe(0);
        expect(jit.exitCount(wmHas)).toBe(0);
        expect(jit.exitCount(wmSet)).toBe(0);
        expect(jit.exitCount(wmDel)).toBe(0);
        expect(jit.exitCount(wsHas)).toBe(0);
        expect(jit.exitCount(wsAdd)).toBe(0);
        expect(jit.exitCount(wsDel)).toBe(0);

        const regSym = Symbol.for("registered");
        expect(() => wmSet(wm, 123, 1)).toThrow(TypeError);
        expect(() => wmSet(wm, regSym, 1)).toThrow(TypeError);
        expect(() => wsAdd(ws, 123)).toThrow(TypeError);
        expect(() => wsAdd(ws, regSym)).toThrow(TypeError);

        expect(() => mapDel({}, 1)).toThrow(TypeError);
        expect(() => setDel({}, 1)).toThrow(TypeError);
        expect(() => wmGet({}, k1)).toThrow(TypeError);
        expect(() => wmHas({}, k1)).toThrow(TypeError);
        expect(() => wmSet({}, k1, 1)).toThrow(TypeError);
        expect(() => wmDel({}, k1)).toThrow(TypeError);
        expect(() => wsHas({}, k1)).toThrow(TypeError);
        expect(() => wsAdd({}, k1)).toThrow(TypeError);
        expect(() => wsDel({}, k1)).toThrow(TypeError);
    });
});

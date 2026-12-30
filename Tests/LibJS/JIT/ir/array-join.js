// Array.prototype.join calls the runtime's join of simple packed arrays
// without a native frame, also for calls that pass no separator, whose
// empty value the helper reads as undefined. Length errors still go through the builtin.

function joins(array, separator) {
    return array.join() + array.join(separator);
}
jit.prepare(joins);
for (let i = 0; i < 10; ++i) joins([1, "a", i], "-");
jit.compile(joins);

// CHECK-FUNCTION: joins
// CHECK-PASS: graph building
// CHECK: CallIntrinsic ArrayPrototypeJoin ({{v[0-9]+}}, #empty)
// CHECK: CallIntrinsic ArrayPrototypeJoin ({{v[0-9]+}}, {{v[0-9]+}})
// CHECK-NOT: CallNative

if (joins([1, 2], "/") !== "1,21/2") throw new Error("wrong joins");
if ([1, true, null, "end"].join("|") !== "1|true||end") throw new Error("wrong primitive conversion");
if ([1].join("unused") !== "1") throw new Error("unexpected separator");

// Use the same unflattened string as the runtime string-concatenation test.
let text = "abcd";
for (let i = 0; i < 27; ++i) text = text + text + "abcd";
try {
    joins(["ab", text], ",");
    throw new Error("expected an invalid string length");
} catch (error) {
    if (!(error instanceof RangeError)) throw error;
}

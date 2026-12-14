// A packed join can use the primitive fast path. Length errors still go through the builtin.
function join(values, separator) {
    return values.join(separator);
}
jit.prepare(join);
for (let i = 0; i < 10; ++i) join(["abc", "def"], ",");
jit.compile(join);

// CHECK-FUNCTION: join
// CHECK-PASS: graph building
// CHECK: CallIntrinsic ArrayPrototypeJoin
// CHECK: CallSlowPath Call

if (join([1, true, null, "end"], "|") !== "1|true||end") throw new Error("wrong primitive conversion");
if (join([1], "unused") !== "1") throw new Error("unexpected separator");

// Use the same unflattened string as the runtime string-concatenation test.
let text = "abcd";
for (let i = 0; i < 27; ++i) text = text + text + "abcd";
try {
    join(["ab", text], ",");
    throw new Error("expected an invalid string length");
} catch (error) {
    if (!(error instanceof RangeError)) throw error;
}

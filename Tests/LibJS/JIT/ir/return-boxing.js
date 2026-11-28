const values = new Float64Array([0.5, 1.5, 2.5, 3.5]);

function total(count) {
    let sum = 0;
    for (let index = 0; index < count; ++index)
        sum += values[index & 3];
    return sum;
}

jit.prepare(total);
for (let attempt = 0; attempt < 20; ++attempt)
    total(10);
jit.compile(total);

// CHECK-FUNCTION: total
// CHECK-PASS: frame initialization
// CHECK: loop:
// CHECK: [[SUM:v[0-9]+]]:float64 = Phi
// CHECK-NOT: BoxFloat64
// CHECK: BranchInt32LessThan
// CHECK: [[BOX:v[0-9]+]] = BoxFloat64 ([[SUM]])
// CHECK-NEXT: Return ([[BOX]])

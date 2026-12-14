test("ASCII character classes distinguish both nibbles of each byte", () => {
    const pattern = /^[\x00\x0f\x10-\x12A-F\x7f]$/;
    const negated = /^[^\x00\x0f\x10-\x12A-F\x7f]$/;
    const folded = /^[\x00\x0f\x10-\x12A-F\x7f]$/i;
    for (let i = 0; i < 256; ++i) {
        const ch = String.fromCharCode(i);
        const member = i === 0 || (i >= 15 && i <= 18) || (i >= 65 && i <= 70) || i === 127;
        expect(pattern.test(ch)).toBe(member);
        expect(negated.test(ch)).toBe(!member);
        expect(folded.test(ch)).toBe(member || (i >= 97 && i <= 102));
    }
});

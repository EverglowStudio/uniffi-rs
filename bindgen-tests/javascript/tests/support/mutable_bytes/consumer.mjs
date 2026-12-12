import assert from "node:assert/strict";

const [, , entry, bumpId] = process.argv;
const platform = await import(`./${entry}/platform.js`);
if (entry === "browser") await platform.initialize();
const { mutable_bytes: api } = await import(`./${entry}/index.js`);
const buffer = Uint8Array.of(7, 1, 255, 9);
const view = buffer.subarray(1, 3);
assert.equal(api.bump(view), 2);
assert.deepEqual([...buffer], [7, 2, 0, 9]);
assert.equal(api.bump(view.subarray(2)), 0);
assert.equal(api.bump(new Uint8Array()), 0);
assert.deepEqual([...buffer], [7, 2, 0, 9]);

const writer = api.ByteWriter.new();
writer.write(view, false);
assert.deepEqual([...buffer], [7, 253, 0, 9]);
assert.throws(() => writer.write(view, true),
  error => error instanceof api.WriteError && error.variant === "Rejected");
assert.deepEqual([...buffer], [7, 2, 0, 9]);
platform.releaseReference(writer);

// Arguments see independent snapshots. Later writes win for overlapping bytes.
assert.deepEqual([...api.overlap(buffer.subarray(0, 2), view, buffer)], [2, 0, 7, 2, 0, 9]);
assert.deepEqual([...buffer], [10, 20, 20, 9]);

// A nested invocation reads JS storage before the outer call commits.
const nested = Uint8Array.of(3, 4);
assert.equal(api.reenter({ observe() {
  api.bump(nested);
  return nested[0];
} }, nested), 4);
assert.deepEqual([...nested], [42, 43]);

// The host must reacquire the view at commit, after a reentrant transfer.
nested.set([9, 8]);
let moved;
assert.throws(() => api.reenter({ observe() {
  moved = structuredClone(nested, { transfer: [nested.buffer] });
  return 0;
} }, nested));
assert.deepEqual([...moved], [9, 8]);

const shared = new Uint8Array(new SharedArrayBuffer(3));
const disguised = new Uint8Array(new SharedArrayBuffer(2));
Object.setPrototypeOf(disguised.buffer, ArrayBuffer.prototype);
const raw = input => platform.session.invokeSync(Number(bumpId), [input]);
for (const invalid of [shared, disguised, nested, new Uint8ClampedArray(2), new Uint16Array(2)]) {
  assert.throws(() => api.bump(invalid), { errorName: "UniffiBytesType" });
  assert.throws(() => raw(invalid));
}
assert.deepEqual([...shared], [0, 0, 0]);

// Neither the public API nor the host invokes mutable instance overrides.
for (const key of ["buffer", "length", "set"]) {
  Object.defineProperty(view, key, { get() { throw Error(`shadow ${key}`); } });
}
assert.equal(api.bump(view), 2);
assert.equal(raw(view), 2);
assert.deepEqual([...buffer], [10, 22, 22, 9]);
await platform.close();
console.log("writable byte views passed");

import test from 'node:test';
import assert from 'node:assert/strict';

import {
  PcmChunker,
  estimateDurationMs,
  floatToPcm16,
  pcm16ToFloat32,
  resampleLinear,
  toArrayBuffer,
} from '../dist/index.js';

test('floatToPcm16 clamps to the signed 16-bit range', () => {
  const pcm = floatToPcm16(new Float32Array([-2, -1, 0, 1, 2]));
  assert.deepEqual([...pcm], [-32768, -32768, 0, 32767, 32767]);
});

test('pcm16ToFloat32 round-trips within one LSB', () => {
  const pcm = new Int16Array([-32768, -1, 0, 1, 32767]);
  const floats = pcm16ToFloat32(pcm);
  assert.equal(floats.length, pcm.length);
  for (let i = 0; i < pcm.length; i++) {
    assert.ok(Math.abs(floats[i] - pcm[i] / 32768) < 1e-7);
  }
});

test('PcmChunker only emits even-length blocks and keeps the odd tail', () => {
  const chunker = new PcmChunker();

  const first = chunker.push(new Uint8Array([1, 2, 3]));
  assert.equal(first.length, 1);
  assert.equal(first[0].byteLength, 2);
  assert.deepEqual([...new Uint8Array(first[0])], [1, 2]);
  assert.equal(chunker.pendingBytes, 1);

  const second = chunker.push(new Uint8Array([4]));
  assert.equal(second.length, 1);
  assert.equal(second[0].byteLength, 2);
  assert.deepEqual([...new Uint8Array(second[0])], [3, 4]);
  assert.equal(chunker.pendingBytes, 0);
});

test('PcmChunker respects byteOffset on typed-array views', () => {
  const backing = new Uint8Array([0, 0, 10, 20, 30, 40, 0]);
  const view = backing.subarray(2, 6); // 10, 20, 30, 40

  const blocks = new PcmChunker().push(view);
  assert.equal(blocks.length, 1);
  assert.deepEqual([...new Uint8Array(blocks[0])], [10, 20, 30, 40]);
});

test('PcmChunker concatenates in order across many odd fragments', () => {
  const chunker = new PcmChunker();
  const source = Array.from({ length: 101 }, (_, index) => index % 256);

  const out = [];
  for (let index = 0; index < source.length; index += 7) {
    for (const block of chunker.push(new Uint8Array(source.slice(index, index + 7)))) {
      out.push(...new Uint8Array(block));
    }
  }
  // 100 个字节成对交付，最后 1 个字节留在 pending。
  assert.deepEqual(out, source.slice(0, 100));
  assert.equal(chunker.pendingBytes, 1);
});

test('toArrayBuffer copies views into an independent buffer', () => {
  const backing = new Uint8Array([1, 2, 3, 4]);
  const view = backing.subarray(1, 3);
  const buffer = toArrayBuffer(view);

  backing[1] = 99;
  assert.deepEqual([...new Uint8Array(buffer)], [2, 3]);
});

test('estimateDurationMs matches 16-bit mono math', () => {
  assert.equal(estimateDurationMs(32_000, 16_000), 1000);
  assert.equal(estimateDurationMs(48_000, 24_000), 1000);
  assert.equal(estimateDurationMs(100, 0), 0);
});

test('resampleLinear scales length and keeps a constant signal constant', () => {
  const input = new Float32Array(160);
  input.fill(0.5);
  const output = resampleLinear(input, 16_000, 8_000);

  assert.equal(output.length, 80);
  assert.ok(output.every((value) => Math.abs(value - 0.5) < 1e-6));
});

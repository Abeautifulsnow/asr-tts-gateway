/** 可接受的二进制输入：ArrayBuffer 或任何 TypedArray / DataView。 */
export type PcmSource = ArrayBuffer | ArrayBufferView;

/** 取字节视图；TypedArray 会尊重 byteOffset / byteLength，不做拷贝。 */
export function toUint8(chunk: PcmSource): Uint8Array {
  if (chunk instanceof ArrayBuffer) {
    return new Uint8Array(chunk);
  }
  return new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength);
}

/** 统一转成独立 ArrayBuffer（必要时拷贝），便于 emit / postMessage。 */
export function toArrayBuffer(chunk: PcmSource): ArrayBuffer {
  if (chunk instanceof ArrayBuffer) {
    return chunk;
  }
  const copy = new Uint8Array(chunk.byteLength);
  copy.set(toUint8(chunk));
  return copy.buffer as ArrayBuffer;
}

/** Float32 [-1, 1] → 16-bit 小端 PCM。 */
export function floatToPcm16(input: Float32Array): Int16Array {
  const out = new Int16Array(input.length);
  for (let i = 0; i < input.length; i++) {
    const sample = Math.max(-1, Math.min(1, input[i] ?? 0));
    out[i] = sample < 0 ? sample * 0x8000 : sample * 0x7fff;
  }
  return out;
}

/** 16-bit PCM → Float32 [-1, 1]，用于 Web Audio 播放。 */
export function pcm16ToFloat32(input: Int16Array): Float32Array {
  const out = new Float32Array(input.length);
  for (let i = 0; i < input.length; i++) {
    out[i] = (input[i] ?? 0) / 32768;
  }
  return out;
}

/** 按 16-bit 单声道估算音频时长（毫秒）。 */
export function estimateDurationMs(byteLength: number, sampleRate: number): number {
  if (sampleRate <= 0) return 0;
  return (byteLength / (sampleRate * 2)) * 1000;
}

/** 线性重采样。仅在采集端无法用 AudioContext 指定采样率时使用。 */
export function resampleLinear(input: Float32Array, fromRate: number, toRate: number): Float32Array {
  if (fromRate === toRate || input.length === 0) return input;
  const ratio = toRate / fromRate;
  const length = Math.max(1, Math.round(input.length * ratio));
  const out = new Float32Array(length);
  for (let i = 0; i < length; i++) {
    const position = i / ratio;
    const left = Math.floor(position);
    const right = Math.min(left + 1, input.length - 1);
    const weight = position - left;
    const leftSample = input[left] ?? 0;
    const rightSample = input[right] ?? 0;
    out[i] = leftSample + (rightSample - leftSample) * weight;
  }
  return out;
}

/**
 * 把任意长度的字节流切成「偶数长度」的块。
 *
 * aliyun 的 TTS 直接把上游 `audio.delta` 转发下来，不保证偶数字节；
 * 对单块 `new Int16Array(buffer)` 会在奇数长度时抛 RangeError。
 * 这里保留 1 字节余量，等待下一块到达后再一起交付。
 */
export class PcmChunker {
  private pending = new Uint8Array(0);

  push(chunk: PcmSource): ArrayBuffer[] {
    const bytes = toUint8(chunk);
    if (bytes.length === 0) return [];

    let merged: Uint8Array;
    if (this.pending.length === 0) {
      merged = bytes;
    } else {
      merged = new Uint8Array(this.pending.length + bytes.length);
      merged.set(this.pending, 0);
      merged.set(bytes, this.pending.length);
    }

    const even = merged.length & ~1;
    const output: ArrayBuffer[] = [];
    if (even > 0) {
      output.push(merged.slice(0, even).buffer as ArrayBuffer);
    }
    this.pending = merged.slice(even);
    return output;
  }

  reset(): void {
    this.pending = new Uint8Array(0);
  }

  get pendingBytes(): number {
    return this.pending.length;
  }
}

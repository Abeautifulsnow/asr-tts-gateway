import { PcmChunker, pcm16ToFloat32, type PcmSource } from './pcm.js';

export function isPlaybackSupported(): boolean {
  return typeof (globalThis as { AudioContext?: unknown }).AudioContext === 'function';
}

type AudioContextCtor = new (options?: { sampleRate?: number }) => AudioContext;

export interface PcmPlayerOptions {
  /** 默认 24000，必须与网关 `audio.tts_sample_rate` 一致。 */
  sampleRate?: number;
}

/**
 * 按到达顺序串行播放 PCM 分片。
 *
 * 关键点：
 * - 所有分片共用一个 AudioContext（每个 chunk 新建会让声音断续）；
 * - 内部用 PcmChunker 处理奇数字节，避免 Int16Array 抛 RangeError；
 * - clear() 会立刻停掉当前音源并清空队列，用于 barge-in。
 */
export class PcmPlayer {
  readonly sampleRate: number;

  private readonly chunker = new PcmChunker();
  private queue: Int16Array[] = [];
  private context: AudioContext | null = null;
  private current: AudioBufferSourceNode | null = null;
  private draining = false;

  constructor(options: PcmPlayerOptions = {}) {
    this.sampleRate = options.sampleRate ?? 24000;
  }

  get supported(): boolean {
    return isPlaybackSupported();
  }

  get playing(): boolean {
    return this.draining;
  }

  push(chunk: PcmSource): void {
    if (!this.supported) return;
    for (const aligned of this.chunker.push(chunk)) {
      this.queue.push(new Int16Array(aligned));
    }
    void this.drain();
  }

  clear(): void {
    this.queue = [];
    this.chunker.reset();
    const current = this.current;
    this.current = null;
    if (current) {
      try {
        current.stop();
      } catch {
        // 已经自然播完时 stop() 会抛，忽略即可。
      }
    }
  }

  async close(): Promise<void> {
    this.clear();
    const context = this.context;
    this.context = null;
    if (context) {
      await context.close().catch(() => undefined);
    }
  }

  private ensureContext(): AudioContext {
    if (!this.context) {
      const ctor = (globalThis as unknown as { AudioContext: AudioContextCtor }).AudioContext;
      this.context = new ctor({ sampleRate: this.sampleRate });
    }
    if (this.context.state === 'suspended') {
      void this.context.resume();
    }
    return this.context;
  }

  private async drain(): Promise<void> {
    if (this.draining || !this.supported) return;
    if (this.queue.length === 0) return;

    this.draining = true;
    try {
      const context = this.ensureContext();
      while (this.queue.length > 0) {
        const pcm = this.queue.shift();
        if (!pcm || pcm.length === 0) continue;

        const floats = pcm16ToFloat32(pcm);
        const buffer = context.createBuffer(1, floats.length, this.sampleRate);
        // 用 getChannelData().set() 而不是 copyToChannel()：
        // 后者在 TS 5.7 的 TypedArray 泛型下要求 Float32Array<ArrayBuffer>，
        // 而 pcm16ToFloat32 返回的是 Float32Array<ArrayBufferLike>。
        buffer.getChannelData(0).set(floats);

        const source = context.createBufferSource();
        source.buffer = buffer;
        source.connect(context.destination);
        this.current = source;

        await new Promise<void>((resolve) => {
          source.onended = () => resolve();
          source.start();
        });
        this.current = null;
      }
    } finally {
      this.draining = false;
    }
  }
}

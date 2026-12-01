import { io } from 'socket.io-client';

import { Emitter } from './emitter.js';
import { PcmChunker, toArrayBuffer, toUint8, type PcmSource } from './pcm.js';
import { PcmPlayer, isPlaybackSupported } from './player.js';
import type {
  AudioChunkEvent,
  AudioMarkerEvent,
  BargeInEvent,
  SpeechResult,
  SessionClosedEvent,
  TranscriptionEvent,
  TurnStateEvent,
  VoiceClientEvents,
  VoiceMetrics,
  VoiceServerError,
  VoiceState,
} from './types.js';

export class VoiceClientError extends Error {
  readonly code: string;

  constructor(code: string, message: string) {
    super(message);
    this.name = 'VoiceClientError';
    this.code = code;
  }
}

/**
 * socket.io-client 的事件表是泛型默认 `Record<string, any>`，
 * 直接用会让每个 handler 都要重复断言。这里收窄成我们实际用到的方法集。
 *
 * `any` 只在这里放开（动态事件参数无法静态建模）；对外的 VoiceClient API
 * 与所有 payload 都是具体类型，调用方拿不到 `any`。
 */
interface SocketLike {
  connected: boolean;
  on(event: string, listener: (...args: any[]) => void): this;
  once(event: string, listener: (...args: any[]) => void): this;
  off(event: string, listener: (...args: any[]) => void): this;
  emit(event: string, ...args: any[]): this;
  connect(): this;
  disconnect(): this;
  removeAllListeners?(): this;
}

export type LogLevel = 'debug' | 'info' | 'warn' | 'error';
export type Logger = (level: LogLevel, message: string, meta?: unknown) => void;

export interface VoiceClientOptions {
  /** 网关地址，例如 `http://192.168.1.20:9999`。命名空间会拼在后面。 */
  url: string;
  /** 默认 `/audio`。 */
  namespace?: string;
  /** 不传则生成一个；空闲回收后复用同一个 id 可自动复活会话。 */
  sessionId?: string;
  userId?: string;
  voice?: string;
  instructions?: string;
  language?: string;
  taskType?: 'CustomVoice' | 'VoiceDesign' | 'Base';
  refAudio?: string;
  refText?: string;
  /** 默认 16000。请以 `/voice/diagnose` 的 `config.audio.asrSampleRate` 为准。 */
  asrSampleRate?: number;
  /** 默认 24000。请以 `/voice/diagnose` 的 `config.audio.ttsSampleRate` 为准。 */
  ttsSampleRate?: number;
  /** 是否自动播放收到的 audio_chunk（浏览器环境），默认 true。 */
  autoPlay?: boolean;
  /** socket 重连后是否用同一 sessionId 自动重建会话，默认 true。 */
  autoReconnectSession?: boolean;
  /** 单次请求类事件的超时，默认 15s。 */
  requestTimeoutMs?: number;
  /** 一轮 ASR 等待最终结果的超时，默认 25s。 */
  turnTimeoutMs?: number;
  /** TTS 等待 session.done 的超时，默认 180s。 */
  ttsTimeoutMs?: number;
  /** 透传给 socket.io 的选项（transports 等）。 */
  socketOptions?: Parameters<typeof io>[1];
  logger?: Logger;
}

interface ResolvedOptions {
  url: string;
  namespace: string;
  userId: string;
  voice?: string;
  instructions?: string;
  language: string;
  taskType?: 'CustomVoice' | 'VoiceDesign' | 'Base';
  refAudio?: string;
  refText?: string;
  autoPlay: boolean;
  autoReconnectSession: boolean;
  requestTimeoutMs: number;
  turnTimeoutMs: number;
  ttsTimeoutMs: number;
  socketOptions?: Parameters<typeof io>[1];
  logger?: Logger;
}

interface Turn {
  recording: boolean;
  serverEnded: boolean;
  closed: boolean;
  lastText: string;
  final: TranscriptionEvent | null;
  waiters: Array<() => void>;
}

interface AudioChunkPayload {
  sessionId?: string;
  sentenceId?: number;
  audio?: unknown;
}

const DEFAULTS = {
  namespace: '/audio',
  language: 'Auto',
  asrSampleRate: 16000,
  ttsSampleRate: 24000,
  requestTimeoutMs: 15_000,
  turnTimeoutMs: 25_000,
  ttsTimeoutMs: 180_000,
  autoPlay: true,
  autoReconnectSession: true,
} as const;

function randomId(): string {
  const cryptoObj = globalThis.crypto as Crypto | undefined;
  if (cryptoObj?.randomUUID) return cryptoObj.randomUUID();
  return `voice-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

function namespaceUrl(base: string, namespace: string): string {
  const trimmed = base.replace(/\/+$/, '');
  if (namespace === '' || namespace === '/') return trimmed;
  const suffix = namespace.startsWith('/') ? namespace : `/${namespace}`;
  return trimmed.endsWith(suffix) ? trimmed : `${trimmed}${suffix}`;
}

function createTurn(): Turn {
  return {
    recording: true,
    serverEnded: false,
    closed: false,
    lastText: '',
    final: null,
    waiters: [],
  };
}

/**
 * sime-asr-tts 网关客户端。
 *
 * 覆盖 `/audio` 命名空间下全部 12 个客户端事件：
 * session.start / session.end / asr-start / asr-audio / asr-end /
 * synthesize / stop-synthesis / tts-text-chunk / tts-text-end / tts-speak-text /
 * full-duplex.enable / session.metrics。
 *
 * 服务端 19 个事件里，除 `llm_stream`（纯 UI 回显）外都会转成类型化事件或内部状态。
 */
export class VoiceClient extends Emitter<VoiceClientEvents> {
  readonly sessionId: string;
  readonly asrSampleRate: number;
  readonly ttsSampleRate: number;

  private readonly options: ResolvedOptions;
  private readonly socket: SocketLike;
  private readonly player: PcmPlayer | null;
  private readonly asrChunker = new PcmChunker();

  private stateValue: VoiceState = 'idle';
  private ready = false;
  private everConnected = false;
  private closed = false;

  private turn: Turn | null = null;
  private speechBytes = 0;
  private readonly speechSentences = new Set<number>();
  private speechActive = false;
  private nextSentenceId = 0;
  /** close() 时用来立刻结算在途的 waitForSocket / awaitTurnFinal。 */
  private readonly pendingRejecters = new Set<(error: VoiceClientError) => void>();

  constructor(options: VoiceClientOptions) {
    super();
    if (!options.url) {
      throw new VoiceClientError('INVALID_OPTIONS', 'url is required');
    }

    const namespace = options.namespace ?? DEFAULTS.namespace;
    this.sessionId = options.sessionId?.trim() || randomId();
    this.asrSampleRate = options.asrSampleRate ?? DEFAULTS.asrSampleRate;
    this.ttsSampleRate = options.ttsSampleRate ?? DEFAULTS.ttsSampleRate;

    this.options = {
      url: options.url,
      namespace,
      userId: options.userId ?? 'anonymous',
      voice: options.voice,
      instructions: options.instructions,
      language: options.language ?? DEFAULTS.language,
      taskType: options.taskType,
      refAudio: options.refAudio,
      refText: options.refText,
      autoPlay: options.autoPlay ?? DEFAULTS.autoPlay,
      autoReconnectSession: options.autoReconnectSession ?? DEFAULTS.autoReconnectSession,
      requestTimeoutMs: options.requestTimeoutMs ?? DEFAULTS.requestTimeoutMs,
      turnTimeoutMs: options.turnTimeoutMs ?? DEFAULTS.turnTimeoutMs,
      ttsTimeoutMs: options.ttsTimeoutMs ?? DEFAULTS.ttsTimeoutMs,
      socketOptions: options.socketOptions,
      logger: options.logger,
    };

    this.player =
      this.options.autoPlay && isPlaybackSupported()
        ? new PcmPlayer({ sampleRate: this.ttsSampleRate })
        : null;

    this.socket = io(namespaceUrl(options.url, namespace), {
      transports: ['websocket'],
      autoConnect: false,
      ...(options.socketOptions ?? {}),
    }) as unknown as SocketLike;

    this.bindSocketEvents();
  }

  get state(): VoiceState {
    return this.stateValue;
  }

  get sessionReady(): boolean {
    return this.ready;
  }

  // ── 会话 ────────────────────────────────────────────────────────

  /** 连接 socket 并创建会话；已就绪时直接返回。 */
  async connect(): Promise<void> {
    this.assertOpen();
    if (this.socket.connected && this.ready) return;

    if (!this.socket.connected) {
      this.setState('connecting');
      await this.openSocket();
    }
    if (!this.ready) {
      await this.startSession(false);
    }
  }

  /** 主动结束会话（不会断开 socket）。 */
  async endSession(): Promise<void> {
    this.assertOpen();
    if (!this.ready) {
      this.setState('closed');
      return;
    }
    const ended = this.waitForSocket('session.ended', {
      timeoutMs: this.options.requestTimeoutMs,
      label: 'session.end',
    });
    this.socket.emit('session.end', { sessionId: this.sessionId });
    await ended;
    this.ready = false;
    this.setState('closed');
  }

  /** 结束会话并断开连接；之后不可复用。 */
  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    this.player?.clear();

    if (this.ready && this.socket.connected) {
      try {
        this.socket.emit('session.end', { sessionId: this.sessionId });
      } catch {
        // 关闭路径尽最大努力，忽略发送失败。
      }
    }
    this.ready = false;
    this.failAllPending(new VoiceClientError('CLOSED', 'client closed before the operation completed'));
    this.socket.disconnect();
    this.socket.removeAllListeners?.();
    await this.player?.close();
    this.setState('closed');
    this.removeAllListeners();
  }

  // ── ASR（按住说话） ─────────────────────────────────────────────

  /** 开始一轮识别：asr-start → 等 asr-ready。 */
  async startTurn(): Promise<void> {
    await this.connect();
    if (this.turn?.recording) return;

    this.turn = createTurn();
    const ready = this.waitForSocket('asr-ready', {
      timeoutMs: this.options.requestTimeoutMs,
      label: 'asr-start',
    });
    this.socket.emit('asr-start', { sessionId: this.sessionId });

    try {
      await ready;
    } catch (error) {
      this.turn = null;
      throw error;
    }
    this.setState('listening');
  }

  /**
   * 送一帧采集到的 PCM（16 kHz / 16-bit / mono）。
   * 内部按偶数字节对齐，返回实际发出的字节数。
   */
  pushAudio(chunk: PcmSource): number {
    const turn = this.turn;
    if (!turn || !turn.recording) {
      throw new VoiceClientError('NOT_LISTENING', 'call startTurn() before pushAudio()');
    }
    // 服务端已经自动断句：继续推流只会被丢弃，直接忽略。
    if (turn.serverEnded || turn.closed) return 0;

    let sent = 0;
    for (const aligned of this.asrChunker.push(chunk)) {
      this.socket.emit('asr-audio', { sessionId: this.sessionId }, aligned);
      sent += aligned.byteLength;
    }
    return sent;
  }

  /**
   * 结束本轮并等待最终结果。
   *
   * 服务端可能已经先自动断句（asr-auto-ended / asr-silence-timeout），
   * 这时不会再发 asr-end，直接等结果即可。
   */
  async endTurn(): Promise<TranscriptionEvent> {
    const turn = this.turn;
    if (!turn) {
      throw new VoiceClientError('NO_TURN', 'no active turn; call startTurn() first');
    }

    // final 已到但 asr-closed 尚未到达的窗口里，再发 asr-end 会让服务端走
    // 批量兜底再识别一次，因此把 final 也作为“服务端已结束”的信号。
    if (turn.recording && !turn.serverEnded && !turn.closed && !turn.final) {
      this.socket.emit('asr-end', { sessionId: this.sessionId });
    }
    turn.recording = false;
    this.setState('processing');

    try {
      return await this.awaitTurnFinal(turn);
    } finally {
      this.turn = null;
      this.asrChunker.reset();
      this.setState('idle');
    }
  }

  // ── TTS ─────────────────────────────────────────────────────────

  /** 整段朗读，等待 session.done；返回实际收到的音频量。 */
  async speak(text: string): Promise<SpeechResult> {
    if (!text.trim()) {
      throw new VoiceClientError('EMPTY_TEXT', 'text is empty after trimming');
    }
    await this.connect();
    this.beginSpeech();
    this.setState('speaking');

    const done = this.waitForSocket('session.done', {
      timeoutMs: this.options.ttsTimeoutMs,
      label: 'tts session.done',
    });
    this.socket.emit('tts-speak-text', { sessionId: this.sessionId, text });

    try {
      await done;
    } finally {
      this.speechActive = false;
      this.setState('idle');
    }
    return this.speechResult();
  }

  /**
   * 流式喂文本。注意 vllm 模式下要等 finishText() 才会出声；
   * 需要低延迟请改用 synthesize() 逐句。
   */
  feedText(text: string): void {
    if (!this.speechActive) this.beginSpeech();
    this.socket.emit('tts-text-chunk', { sessionId: this.sessionId, text });
  }

  /** 结束文本流并等待本批合成完成。 */
  async finishText(): Promise<SpeechResult> {
    const done = this.waitForSocket('session.done', {
      timeoutMs: this.options.ttsTimeoutMs,
      label: 'tts session.done',
    });
    this.socket.emit('tts-text-end', { sessionId: this.sessionId });
    try {
      await done;
    } finally {
      this.speechActive = false;
      this.setState('idle');
    }
    return this.speechResult();
  }

  /** 单句合成，不等待播放完成；sentenceId 不传时自动递增。 */
  synthesize(text: string, sentenceId?: number): number {
    if (!this.speechActive) this.beginSpeech();
    const id = sentenceId ?? this.nextSentenceId++;
    if (id >= this.nextSentenceId) this.nextSentenceId = id + 1;
    this.socket.emit('synthesize', { sessionId: this.sessionId, text, sentenceId: id });
    return id;
  }

  /** 停止合成并清空本地播放队列。 */
  stopSpeaking(): void {
    this.player?.clear();
    this.speechActive = false;
    this.socket.emit('stop-synthesis', { sessionId: this.sessionId });
    this.setState('idle');
  }

  // ── 全双工 / 指标 ───────────────────────────────────────────────

  async enableFullDuplex(): Promise<void> {
    await this.connect();
    const enabled = this.waitForSocket('full-duplex.enabled', {
      timeoutMs: this.options.requestTimeoutMs,
      label: 'full-duplex.enable',
    });
    this.socket.emit('full-duplex.enable', { sessionId: this.sessionId });
    await enabled;
  }

  async metrics(): Promise<VoiceMetrics> {
    await this.connect();
    const response = this.waitForSocket<VoiceMetrics>('session.metrics', {
      timeoutMs: this.options.requestTimeoutMs,
      label: 'session.metrics',
    });
    this.socket.emit('session.metrics', { sessionId: this.sessionId });
    return response;
  }

  // ── 内部 ────────────────────────────────────────────────────────

  private assertOpen(): void {
    if (this.closed) {
      throw new VoiceClientError('CLOSED', 'client already closed');
    }
  }

  private setState(next: VoiceState): void {
    if (this.stateValue === next) return;
    const previous = this.stateValue;
    this.stateValue = next;
    this.emit('state', { state: next, previous });
  }

  private log(level: LogLevel, message: string, meta?: unknown): void {
    this.options.logger?.(level, message, meta);
  }

  private report(error: VoiceClientError): void {
    this.log('error', `${error.code}: ${error.message}`);
    this.emit('error', { code: error.code, message: error.message });
  }

  private sessionPayload(): Record<string, unknown> {
    const payload: Record<string, unknown> = {
      sessionId: this.sessionId,
      userId: this.options.userId,
      language: this.options.language,
    };
    if (this.options.voice) payload.voice = this.options.voice;
    if (this.options.instructions) payload.instructions = this.options.instructions;
    if (this.options.taskType) payload.taskType = this.options.taskType;
    if (this.options.refAudio) payload.refAudio = this.options.refAudio;
    if (this.options.refText) payload.refText = this.options.refText;
    return payload;
  }

  private openSocket(): Promise<void> {
    const timeoutMs = this.options.requestTimeoutMs;
    return new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => {
        cleanup();
        reject(new VoiceClientError('CONNECT_TIMEOUT', `socket connect timed out after ${timeoutMs}ms`));
      }, timeoutMs);
      const onConnect = () => {
        cleanup();
        resolve();
      };
      const onError = (error: Error) => {
        cleanup();
        reject(new VoiceClientError('CONNECT_ERROR', error?.message ?? String(error)));
      };
      const cleanup = () => {
        clearTimeout(timer);
        this.socket.off('connect', onConnect);
        this.socket.off('connect_error', onError);
      };
      this.socket.on('connect', onConnect);
      this.socket.on('connect_error', onError);
      this.socket.connect();
    });
  }

  private async startSession(resumed: boolean): Promise<void> {
    const started = this.waitForSocket('session.started', {
      timeoutMs: this.options.requestTimeoutMs,
      label: 'session.start',
    });
    this.socket.emit('session.start', this.sessionPayload());
    await started;

    this.ready = true;
    this.setState('idle');
    this.emit('connected', { sessionId: this.sessionId, resumed });
  }

  private async handleReconnect(): Promise<void> {
    this.ready = false;
    this.turn = null;
    this.asrChunker.reset();
    this.log('info', 'socket reconnected, rebuilding session');
    try {
      await this.startSession(true);
      this.emit('reconnected', { sessionId: this.sessionId });
    } catch (error) {
      this.report(error instanceof VoiceClientError ? error : new VoiceClientError('RECONNECT_ERROR', String(error)));
      this.setState('disconnected');
    }
  }

  private waitForSocket<T>(
    event: string,
    options: { timeoutMs: number; label?: string; filter?: (payload: T) => boolean },
  ): Promise<T> {
    return new Promise<T>((resolve, reject) => {
      const label = options.label ?? event;
      const timer = setTimeout(() => {
        fail(new VoiceClientError('TIMEOUT', `${label} timed out after ${options.timeoutMs}ms`));
      }, options.timeoutMs);

      const onData = (payload: T) => {
        if (options.filter && !options.filter(payload)) return;
        cleanup();
        resolve(payload);
      };
      const onError = (error: VoiceServerError) => {
        fail(new VoiceClientError(error?.code || 'SERVER_ERROR', error?.message ?? 'server error'));
      };
      const fail = (error: VoiceClientError) => {
        cleanup();
        reject(error);
      };
      const cleanup = () => {
        clearTimeout(timer);
        this.socket.off(event, onData);
        this.socket.off('error', onError);
        this.pendingRejecters.delete(fail);
      };

      this.pendingRejecters.add(fail);
      this.socket.on(event, onData);
      this.socket.on('error', onError);
    });
  }

  private awaitTurnFinal(turn: Turn): Promise<TranscriptionEvent> {
    if (turn.final) return Promise.resolve(turn.final);

    return new Promise<TranscriptionEvent>((resolve, reject) => {
      const timer = setTimeout(() => {
        fail(
          new VoiceClientError('TURN_TIMEOUT', `no final transcription within ${this.options.turnTimeoutMs}ms`),
        );
      }, this.options.turnTimeoutMs);

      const onFinal = () => {
        if (!turn.final) return;
        cleanup();
        resolve(turn.final);
      };
      const onError = (error: VoiceServerError) => {
        fail(new VoiceClientError(error?.code || 'SERVER_ERROR', error?.message ?? 'server error'));
      };
      const fail = (error: VoiceClientError) => {
        cleanup();
        reject(error);
      };
      const cleanup = () => {
        clearTimeout(timer);
        turn.waiters = turn.waiters.filter((waiter) => waiter !== onFinal);
        this.socket.off('error', onError);
        this.pendingRejecters.delete(fail);
      };

      this.pendingRejecters.add(fail);
      turn.waiters.push(onFinal);
      this.socket.on('error', onError);
    });
  }

  private notifyTurn(turn: Turn): void {
    for (const waiter of [...turn.waiters]) waiter();
  }

  /** 把在途 Promise 全部以确定错误结束，避免 close 后还要等到各自超时。 */
  private failAllPending(error: VoiceClientError): void {
    for (const reject of [...this.pendingRejecters]) reject(error);
    this.pendingRejecters.clear();
  }

  private beginSpeech(): void {
    this.speechBytes = 0;
    this.speechSentences.clear();
    this.speechActive = true;
  }

  private speechResult(): SpeechResult {
    return {
      sessionId: this.sessionId,
      sentences: this.speechSentences.size,
      bytes: this.speechBytes,
    };
  }

  private bindSocketEvents(): void {
    this.bindConnectionEvents();
    this.bindAsrEvents();
    this.bindTtsEvents();
    this.bindStateEvents();
  }

  private bindConnectionEvents(): void {
    this.socket.on('connect', () => {
      if (!this.everConnected) {
        this.everConnected = true;
        return;
      }
      if (this.options.autoReconnectSession && !this.closed) {
        void this.handleReconnect();
      }
    });

    this.socket.on('disconnect', (reason: string) => {
      this.ready = false;
      if (this.closed) return;
      this.log('warn', `socket disconnected: ${reason}`);
      this.setState('disconnected');
    });

    this.socket.on('connect_error', (error: Error) => {
      this.report(new VoiceClientError('CONNECT_ERROR', error?.message ?? String(error)));
    });

    this.socket.on('error', (error: VoiceServerError) => {
      this.report(new VoiceClientError(error?.code || 'SERVER_ERROR', error?.message ?? 'server error'));
    });

  }

  private bindAsrEvents(): void {
    this.socket.on('transcription', (event: TranscriptionEvent) => {
      this.emit('transcription', event);
      const turn = this.turn;
      if (!turn) return;
      if (event.text) turn.lastText = event.text;
      if (!event.isFinal) return;

      turn.final = event;
      if (!turn.recording) this.setState('idle');
      this.notifyTurn(turn);
    });

    this.socket.on('asr-auto-ended', () => {
      if (!this.turn) return;
      this.turn.serverEnded = true;
      this.setState('processing');
      this.log('info', 'server auto-ended the ASR turn');
    });

    this.socket.on('asr-silence-timeout', () => {
      const turn = this.turn;
      if (turn) {
        turn.serverEnded = true;
        turn.final = {
          sessionId: this.sessionId,
          text: '',
          language: null,
          isFinal: true,
          empty: true,
        };
        this.notifyTurn(turn);
      }
      this.setState('idle');
      this.log('warn', 'server reported asr-silence-timeout (no speech detected)');
    });

    this.socket.on('asr-closed', () => {
      const turn = this.turn;
      if (!turn) return;
      turn.closed = true;
      if (!turn.final) {
        turn.final = {
          sessionId: this.sessionId,
          text: turn.lastText,
          language: null,
          isFinal: true,
          empty: !turn.lastText,
        };
        this.notifyTurn(turn);
      }
    });

  }

  private bindTtsEvents(): void {
    this.socket.on('audio_start', (event: AudioMarkerEvent) => {
      this.emit('audioStart', event);
      this.setState('speaking');
    });

    this.socket.on('audio_chunk', (payload: AudioChunkPayload, binary?: unknown) => {
      const raw = binary ?? payload?.audio;
      if (!raw) return;

      let audio: ArrayBuffer;
      try {
        audio = toArrayBuffer(raw as PcmSource);
      } catch (error) {
        // 非二进制 payload（占位符未还原等）不应把异常抛进 socket 回调，
        // 否则会变成未捕获异常；记一条错误并丢掉这一块。
        this.report(new VoiceClientError('INVALID_AUDIO', `dropped audio_chunk: ${String(error)}`));
        return;
      }
      const sentenceId = payload?.sentenceId ?? 0;

      this.speechBytes += audio.byteLength;
      this.speechSentences.add(sentenceId);
      this.player?.push(audio);

      const event: AudioChunkEvent = { sessionId: this.sessionId, sentenceId, audio };
      this.emit('audio', event);
    });

    this.socket.on('audio_done', (event: AudioMarkerEvent) => {
      this.emit('audioDone', event);
    });

    this.socket.on('session.done', () => {
      this.speechActive = false;
      this.setState('idle');
      this.emit('speechDone', { sessionId: this.sessionId });
    });

    this.socket.on('audio_stopped', () => {
      this.player?.clear();
    });

    this.socket.on('barge_in_detected', (event: BargeInEvent) => {
      this.player?.clear();
      this.setState('listening');
      this.emit('bargeIn', event);
    });

  }

  private bindStateEvents(): void {
    this.socket.on('turn_state', (event: TurnStateEvent) => {
      this.emit('turnState', event);
    });

    this.socket.on('session.metrics', (event: VoiceMetrics) => {
      this.emit('metrics', event);
    });

    this.socket.on('session-closed', (event: SessionClosedEvent) => {
      this.ready = false;
      this.setState('closed');
      this.emit('sessionClosed', event);
    });

    this.socket.on('session.ended', () => {
      this.ready = false;
      this.setState('closed');
    });
  }
}

/** 便捷工厂，等价于 `new VoiceClient(options)`。 */
export function createVoiceClient(options: VoiceClientOptions): VoiceClient {
  return new VoiceClient(options);
}

/** 暴露给调用方做能力探测（Node 环境没有 AudioContext）。 */
export { isPlaybackSupported };

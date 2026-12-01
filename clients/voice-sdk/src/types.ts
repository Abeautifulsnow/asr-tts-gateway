/** 客户端可见的状态。`disconnected` 表示 socket 断了但还没重新建会话。 */
export type VoiceState =
  | 'idle'
  | 'connecting'
  | 'listening'
  | 'processing'
  | 'speaking'
  | 'closed'
  | 'disconnected';

export interface VoiceServerError {
  code: string;
  message: string;
}

export interface TranscriptionEvent {
  sessionId: string;
  text: string;
  language?: string | null;
  isFinal: boolean;
  /** true 表示这一轮没有识别到任何内容（服务端 asr-silence-timeout 或空结果）。 */
  empty?: boolean;
}

export interface AudioChunkEvent {
  sessionId: string;
  sentenceId: number;
  /** 24 kHz / 16-bit / mono 裸 PCM，长度已按偶数对齐。 */
  audio: ArrayBuffer;
}

export interface AudioMarkerEvent {
  sessionId: string;
  sentenceId: number;
}

export interface SessionClosedEvent {
  sessionId: string;
  reason: string;
}

export interface BargeInEvent {
  sessionId: string;
  timestamp: number;
}

export interface TurnStateEvent {
  sessionId: string;
  status: string;
  currentTurn: string | null;
  isInterrupted: boolean;
}

export interface LatencyMetrics {
  asrLatencyMs: number;
  llmFirstTokenLatencyMs: number;
  ttsFirstChunkLatencyMs: number;
  totalResponseLatencyMs: number;
}

export interface TurnMetrics {
  totalTurns: number;
  interruptCount: number;
  avgUserTurnDuration: number;
  avgAiTurnDuration: number;
}

export interface VoiceMetrics {
  sessionId: string;
  latency?: LatencyMetrics;
  turnTaking?: TurnMetrics;
  state?: TurnStateEvent;
}

export interface SpeechResult {
  sessionId: string;
  /** 本次合成覆盖到的句子数（来自 audio_chunk 的 sentenceId 去重）。 */
  sentences: number;
  /** 收到的 PCM 字节数；0 表示没有音频。 */
  bytes: number;
}

export interface VoiceClientEvents {
  connected: { sessionId: string; resumed: boolean };
  reconnected: { sessionId: string };
  state: { state: VoiceState; previous: VoiceState };
  transcription: TranscriptionEvent;
  audio: AudioChunkEvent;
  audioStart: AudioMarkerEvent;
  audioDone: AudioMarkerEvent;
  speechDone: { sessionId: string };
  bargeIn: BargeInEvent;
  sessionClosed: SessionClosedEvent;
  turnState: TurnStateEvent;
  metrics: VoiceMetrics;
  error: VoiceServerError;
}

export {
  VoiceClient,
  VoiceClientError,
  createVoiceClient,
  isPlaybackSupported,
} from './client.js';
export type { LogLevel, Logger, VoiceClientOptions } from './client.js';

export { Emitter } from './emitter.js';
export type { Unsubscribe } from './emitter.js';

export {
  PcmChunker,
  estimateDurationMs,
  floatToPcm16,
  pcm16ToFloat32,
  resampleLinear,
  toArrayBuffer,
  toUint8,
} from './pcm.js';
export type { PcmSource } from './pcm.js';

export { PcmPlayer } from './player.js';
export type { PcmPlayerOptions } from './player.js';

export type * from './types.js';

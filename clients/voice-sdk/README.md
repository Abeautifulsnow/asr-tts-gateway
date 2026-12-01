# sime-voice-client

`sime-asr-tts` 网关的 TypeScript 客户端 SDK。封装 `/audio` 命名空间下的会话、ASR、TTS、全双工与重连逻辑，浏览器 / Node 共用同一套事件契约。

- **协议依据**：仓库根目录的 [`SKILL.md`](../../SKILL.md)（事件清单、音频格式、两种模式差异）
- **零运行时依赖**：只依赖 `socket.io-client`，不引入 Node `events`
- **不替你做采集**：麦克风采集与权限仍需调用方处理（`pushAudio()` 接收 16 kHz PCM）

## 安装

```bash
# 本地路径安装（推荐，尚未发布到 registry）
npm install ../sime-asr-tts/clients/voice-sdk

# 或者在 monorepo 里作为 workspace 包引用
```

Node >= 18；浏览器需支持 `AudioContext`（自动播放）与 `WebSocket`。

## 快速开始

```ts
import { VoiceClient, floatToPcm16 } from 'sime-voice-client';

const client = new VoiceClient({
  url: 'http://192.168.1.20:9999',   // 网关地址，命名空间自动拼 /audio
  // voice: 'vivian',                // 取值必须来自 GET /voice/tts 的 supportedVoices
  language: 'Auto',
  // asrSampleRate: 16000,           // 默认值；以 /voice/diagnose 的 config.audio 为准
  // ttsSampleRate: 24000,
});

client.on('transcription', (event) => {
  if (event.isFinal) console.log('识别结果:', event.text);
});

client.on('error', (event) => {
  console.error(event.code, event.message);
});

await client.connect();

// 一轮按住说话
await client.startTurn();
// onAudioFrame 是你自己的采集回调，Float32 → Int16 后交给 SDK
onAudioFrame((float32) => client.pushAudio(floatToPcm16(float32)));
const result = await client.endTurn();
console.log(result.text, result.empty);

// 朗读
await client.speak('你好，这是一段语音合成测试。');
```

Node 环境没有 `AudioContext`，`autoPlay` 会自动关闭，音频通过 `audio` 事件交给调用方处理：

```ts
client.on('audio', ({ audio, sentenceId }) => {
  // audio 是 24 kHz / 16-bit / mono 的 ArrayBuffer，且已按偶数字节对齐
  writeToSpeaker(audio, sentenceId);
});
```

## API

| 方法 | 说明 |
|---|---|
| `connect()` | 连接 socket 并创建会话（幂等） |
| `startTurn()` | `session.start`（如需）+ `asr-start`，等到 `asr-ready` |
| `pushAudio(pcm)` | 发送 16 kHz PCM；内部做奇偶字节对齐，返回实际发出字节数 |
| `endTurn()` | 结束本轮并解析最终结果；服务端已自动断句时不会重复发 `asr-end` |
| `speak(text)` | 整段朗读，等 `session.done`，返回 `{ sentences, bytes }` |
| `feedText(text)` / `finishText()` | 流式文本；vllm 模式要等 `finishText()` 才出声 |
| `synthesize(text, sentenceId?)` | 单句合成，不等待播放完成；`sentenceId` 自动递增 |
| `stopSpeaking()` | 停合成 + 清空本地播放队列 |
| `enableFullDuplex()` | 开启打断能力 |
| `metrics()` | 取一次延迟/话轮指标 |
| `endSession()` | 结束会话，保留 socket |
| `close()` | 结束会话并断开，之后不可复用 |

事件（`client.on(name, handler)`）：

`connected`、`reconnected`、`state`、`transcription`、`audio`、`audioStart`、`audioDone`、`speechDone`、`bargeIn`、`sessionClosed`、`turnState`、`metrics`、`error`

辅助导出：`PcmChunker`、`floatToPcm16`、`pcm16ToFloat32`、`resampleLinear`、`estimateDurationMs`、`PcmPlayer`、`isPlaybackSupported`。

## 行为约定（与 SKILL.md 一致）

1. **音频格式固定**：上行 16 kHz、下行 24 kHz，16-bit 小端单声道裸 PCM。服务端不重采样。
2. **vllm 模式 `tts-text-chunk` 不流式出声**：句子先入队，`tts-text-end` 才发上游请求。要低延迟请用 `synthesize()` 逐句。
3. **服务端可能先断句**：`asr-auto-ended` / `asr-silence-timeout` 后 `endTurn()` 仍能拿到结果（不会重复请求）；`asr-silence-timeout` 返回 `empty: true`。
4. **音色白名单**：不在 `/voice/tts` 的 `supportedVoices` 里会被服务端静默回退成默认音色，客户端收不到错误。
5. **采样率以服务端为准**：接入前读 `/voice/diagnose` 的 `config.audio.asrSampleRate` / `ttsSampleRate`，改过默认值时不要沿用 16k/24k。
6. **重连**：socket 断开后服务端会销毁会话；SDK 默认用同一 `sessionId` 自动重建（`autoReconnectSession: true`），并触发 `reconnected`。

## 构建与测试

```bash
cd clients/voice-sdk
npm install --include=dev
npm run build          # tsc → dist/
npm test               # 构建 + PCM 工具单测
node --check scripts/smoke.mjs
```

## 冒烟脚本

不依赖麦克风，直接对真实网关跑一遍协议闭环：

```bash
node scripts/smoke.mjs --url http://127.0.0.1:9999
node scripts/smoke.mjs --url http://host:9999 --skip-asr      # 只验 TTS
node scripts/smoke.mjs --url http://host:9999 --dry-run       # 只校验参数
```

脚本会依次检查 `/voice/health`、`/voice/tts`、`/voice/diagnose`（含采样率字段）、
`session.start → asr-start → asr-end`、`tts-speak-text → audio_chunk → session.done`，
最后输出 PASS/FAIL 与各步骤耗时。

## 限制

- 网关当前**没有鉴权**，SDK 也不做；公网/多租户请在网关前加访问控制。
- SDK 不做重采样，采集端必须自己保证 16 kHz（或显式传 `asrSampleRate` 并自行重采样）。
- `refAudio` / `refText` 原样透传给 vLLM，格式由 provider 决定，SDK 不做校验。

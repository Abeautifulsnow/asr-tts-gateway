---
name: sime-voice-client
description: 把 sime-asr-tts 语音服务接入前端 / 桌面端 / 移动端的实施指南。覆盖 Socket.IO v4 `/audio` 命名空间的 ASR、TTS、全双工事件契约，PCM 音频格式，vllm 与 aliyun 两种部署模式的差异，会话生命周期、错误码与排错。当需要实现语音识别、语音合成、流式朗读、打断（barge-in），或排查「连上了但没识别结果 / 没声音 / 声音断续」时使用。
---

# sime-asr-tts 客户端接入 Skill

本 skill 只做一件事：**拿到一个已部署的 sime-asr-tts 地址，产出一套能跑、能验收的客户端接入代码。**

不涉及服务端改造。需要改采样率、断句阈值、音色白名单时，把参数（§7 / §10 里标了配置键）交给服务端同学，不要在客户端硬编码绕过。

---

## 使用方式（给 AI 的执行顺序）

1. 跑 §1 的三条命令，确认 `mode`、`supportedVoices`、健康状态。
2. 按 §5 选一条接入路径（只要识别 / 只要合成 / 全双工）。
3. 复制 §6 的参考实现，替换 `BASE_URL`。
4. 按 §11 的验收清单逐项过。
5. 出问题按 §10 的「症状 → 原因」对照排查。

---

## 1. 先确认服务形态

```bash
BASE=http://<host>:9999        # 默认端口 9999，以运维给的地址为准

curl -s $BASE/voice/health
curl -s $BASE/voice/tts
curl -s $BASE/voice/diagnose
```

| 返回字段 | 用来决定什么 |
|---|---|
| `mode` | `vllm` 或 `aliyun`。**客户端事件协议完全一致**，只有音色列表与断句参数来源不同 |
| `defaultVoice` | 不传 `voice` 时服务端实际使用的音色 |
| `supportedVoices` | 前端音色下拉**只能**从这里取值，不要硬编码 |
| `health.status` | `ok` / `degraded`；`degraded` 表示某个 provider 不通，先找运维，不要在前端猜 |
| `health.providers.*.latency` | 健康探测耗时（毫秒），不是首包延迟 |
| `diagnose.config.audio.asrSampleRate` / `ttsSampleRate` | 客户端音频管线**必须**使用的采样率（见 §3） |

响应示例：

```json
// GET /voice/health
{
  "status": "ok",
  "mode": "vllm",
  "providers": {
    "asr": { "healthy": true, "latency": 23 },
    "tts": { "healthy": true, "latency": 8 }
  }
}

// GET /voice/tts
{
  "message": "TTS is available via WebSocket (/audio namespace) and HTTP (POST /v1/audio/speech).",
  "mode": "vllm",
  "defaultVoice": "dylan",
  "supportedVoices": ["aiden", "dylan", "eric", "ono_anna", "ryan", "serena", "sohee", "uncle_fu", "vivian"],
  "modes": ["CustomVoice", "VoiceDesign", "Base"],
  "voices": {
    "CustomVoice": ["aiden", "dylan", "..."],
    "VoiceDesign": "Natural language voice description",
    "Base": "Voice cloning with reference audio"
  }
}
```

> ⚠️ `/voice/tts` 的 `message` 里提到 `POST /v1/audio/speech`，那是 **vLLM provider 上游**的路径，本网关并没有暴露这个路由。客户端合成语音请统一走 Socket.IO 的 `synthesize` / `tts-text-chunk` / `tts-speak-text`。

其余 HTTP 接口：

| 路由 | 方法 | 用途 | 备注 |
|---|---|---|---|
| `/voice/health` | GET | 健康检查，会真实探测 ASR/TTS | 可能耗时数百 ms |
| `/voice/asr` | POST | 一次性批量识别 | body `{"audio":"<base64>"}`，音频为**裸 PCM**，采用 `audio.asr_sample_rate` |
| `/voice/diagnose` | GET | 当前模式、模型、音色白名单、并发/空闲配置 | 排查环境问题首选 |
| `/voice/tts` | GET | 默认音色 + 音色白名单 | 前端下拉数据源 |

`POST /voice/asr` 返回：

```json
{ "text": "识别文本", "language": "zh", "emotion": null }
```

错误（400 缺 audio / base64 非法，429 provider 忙，500 其它）：

```json
{ "error": "vLLM concurrency limit reached", "code": "PROVIDER_BUSY" }
```

### 现成工具（不想从零写）

仓库里已经有两份可直接用的东西，路径基于本仓库根目录：

| 工具 | 位置 | 用途 |
|---|---|---|
| TypeScript SDK | `clients/voice-sdk` | 封装连接、会话、PTT、流式/逐句 TTS、全双工、重连；覆盖全部 12 个客户端事件 |
| 冒烟脚本 | `clients/voice-sdk/scripts/smoke.mjs` | 无麦克风跑通「探活 → 会话 → ASR → TTS → 结束」，断言协议与音频 |

```bash
cd clients/voice-sdk
npm install --include=dev
npm run build
node scripts/smoke.mjs --url http://<host>:9999        # 全链路
node scripts/smoke.mjs --url http://<host>:9999 --skip-asr   # 只验 TTS
node scripts/smoke.mjs --url http://<host>:9999 --dry-run    # 只校验参数
```

SDK 最小用法：

```ts
import { VoiceClient } from 'sime-voice-client';

const client = new VoiceClient({ url: 'http://<host>:9999' });
await client.startTurn();
// 采集回调里：client.pushAudio(floatToPcm16(frame))
const result = await client.endTurn();
await client.speak('你好，这是一段语音合成测试。');
```

`npm test` 会先构建再跑 PCM 工具单测（不一致的分片/奇数对齐都有覆盖）。

---

## 2. 连接约定

| 项 | 值 |
|---|---|
| 协议 | Socket.IO v4（`socket.io-client` ^4.x） |
| 命名空间 | `/audio` |
| 路径 | 默认 `/socket.io`（不要改，除非网关前面有代理重写） |
| 传输 | polling / websocket 均可；语音场景建议直接 `transports: ['websocket']` |
| 鉴权 | **当前版本没有鉴权**，靠网络层隔离；不要直接暴露公网 |
| CORS | `localhost` / `127.0.0.1` / `[::1]` 的**任意端口**默认放行；其它来源必须精确写进 `server.allowed_origins`（`scheme://host:port`，不能带路径、不能通配符） |
| 并发 | 默认 20 个 session（`session.max_concurrent_sessions`） |

```js
import { io } from 'socket.io-client';

const socket = io('http://host:9999/audio', {
  transports: ['websocket'],
  reconnection: true,
  reconnectionDelayMax: 5000,
});
```

要点：

- URL 里的 `/audio` 是**命名空间**，不是路径。不要写成 `path: '/audio'`。
- 一个 socket 同时只挂一个 session；同一 socket 上用新 `sessionId` 调 `session.start` 会**销毁旧 session**。
- 反向代理必须支持 WebSocket 升级，示例：

```nginx
location /socket.io/ {
  proxy_pass http://127.0.0.1:9999;
  proxy_http_version 1.1;
  proxy_set_header Upgrade $http_upgrade;
  proxy_set_header Connection "upgrade";
  proxy_set_header Host $host;
  proxy_read_timeout 3600s;
}
```

---

## 3. 音频约定（最容易踩坑的地方）

| 方向 | 格式 | 采样率 | 声道 |
|---|---|---|---|
| ASR 上行（`asr-audio`） | PCM，16-bit 有符号，**小端**，裸数据 | 16000 Hz（`audio.asr_sample_rate`） | 单声道 |
| TTS 下行（`audio_chunk`） | PCM，16-bit 有符号，小端，裸数据 | 24000 Hz（`audio.tts_sample_rate`） | 单声道 |

硬性要求：

1. **不能发 WebM / Opus / MP3 / WAV 容器**。`MediaRecorder` 的产物必须解码后重采样成裸 PCM。
2. 服务端**不做重采样**。采样率以 `/voice/diagnose` 的 `config.audio.asrSampleRate` / `ttsSampleRate` 为准（默认 16000 / 24000）；不对 → 识别乱码、播放变声、时长翻倍/减半。
3. 帧长建议 20–40 ms：16 kHz 单声道 16-bit 下约 **640–1280 字节/帧**，即 20–40 ms 发一次。
4. `audio_chunk` 的分片长度是任意的，**且不保证偶数字节**（aliyun 直接转发上游 `audio.delta`，vllm 按 16-bit 对齐）。播放端必须先把字节流拼接、按偶数字节切分，再 `new Int16Array(...)`；直接对单块创建 `Int16Array` 会在奇数长度时抛 `RangeError`。也不要假设每块是一整句。

Float32 → Int16（浏览器采集后的必要转换）：

```js
function floatToPcm16(float32) {
  const out = new Int16Array(float32.length);
  for (let i = 0; i < float32.length; i++) {
    const s = Math.max(-1, Math.min(1, float32[i]));
    out[i] = s < 0 ? s * 0x8000 : s * 0x7fff;
  }
  return out.buffer; // ArrayBuffer，可直接作为 socket.emit 的二进制参数
}
```

> 采集端优先用 `AudioContext({ sampleRate: 16000 })` 让浏览器重采样；若不支持（老 Safari），需要自己写线性重采样，别直接发 48 kHz 数据。

---

## 4. 事件契约总表

> ⚠️ 命名风格**不统一**，照抄即可，不要"顺手规范化"：
> `session.start`（点）/ `session-closed`（连字符）/ `audio_stopped`（下划线）/ `barge_in_detected`（下划线）/ `asr-silence-timeout`（连字符）。

### 4.1 客户端 → 服务端

| 事件 | payload | 说明 |
|---|---|---|
| `session.start` | `{ sessionId?, userId?, voice?, instructions?, language?, taskType?, refAudio?, refText? }` | 创建会话。不传 `sessionId` 则用 socket.id |
| `session.end` | `{ sessionId }` | 销毁会话并释放 provider 连接 |
| `asr-start` | `{ sessionId }` | 开始一轮识别；**必须收到 `asr-ready` 再发音频** |
| `asr-audio` | `({ sessionId }, arrayBuffer)` 或 `{ sessionId, audio }` | 二进制事件；`audio` 可为 ArrayBuffer/Buffer/base64 字符串/字节数组 |
| `asr-end` | `{ sessionId }` | 手动结束本轮，等服务端返回最终文本 |
| `synthesize` | `{ sessionId, text, sentenceId }` | 单句合成；`sentenceId` 必填（number） |
| `tts-text-chunk` | `{ sessionId, text }` | 流式喂文本，服务端自行切句 |
| `tts-text-end` | `{ sessionId }` | 文本流结束，冲刷剩余句子 |
| `tts-speak-text` | `{ sessionId, text }` | 整段朗读（内部先 `stop` 再从头合成） |
| `stop-synthesis` | `{ sessionId }` | 停止合成与播放 |
| `full-duplex.enable` | `{ sessionId }` | 开启全双工（打断能力） |
| `session.metrics` | `{ sessionId }` | 请求一次指标，服务端以同名事件回 |

`session.start` 的可选字段说明：

- `taskType`：`CustomVoice`（默认，用 `voice` 选音色）/ `VoiceDesign`（用 `instructions` 描述音色）/ `Base`（用 `refAudio` + `refText` 克隆音色）。**仅 vllm 模式生效**。
- `refAudio` / `refText`：参考音频引用与对应文本，网关**原样透传、不校验格式**，具体期望（URL / 可访问路径）以 vLLM 部署为准，上线前先与服务端确认。
- `language`：默认 `Auto`。ASR 侧 aliyun 把 `Auto`/空映射为 `zh`，其它值透传；TTS 侧 aliyun 只认固定 `language_type` 枚举，认不出就省略该字段。

### 4.2 服务端 → 客户端

| 事件 | payload | 触发时机 |
|---|---|---|
| `session.started` | `{ sessionId, fullDuplexAvailable, fullDuplexEnabled, capabilities }` | `session.start` 成功 |
| `session.ended` | `{ sessionId }` | `session.end` 成功 |
| `session-closed` | `{ sessionId, reason }` | 空闲回收（`reason:"idle-timeout"`） |
| `asr-ready` | `{ sessionId, mode:"batch" }` | ASR 会话就绪。`mode` 恒为 `"batch"`，**不能用来判断 vllm/aliyun** |
| `transcription` | `{ sessionId, text, language, isFinal }` | 识别结果；aliyun 模式会有 `isFinal:false` 的中间结果，vllm 只有最终结果 |
| `asr-auto-ended` | `{ sessionId }` | 服务端自动断句（能量/VAD/interim 稳定），随后会再发 `transcription` |
| `asr-silence-timeout` | `{ sessionId }` | 开了麦但一直没说话；**不发** transcription |
| `asr-closed` | `{ sessionId }` | ASR 会话关闭（手动或自动均会发） |
| `audio_start` | `{ sessionId, sentenceId }` | 某句开始出音频 |
| `audio_chunk` | `{ sessionId, sentenceId, audio }` | PCM 二进制分片（Socket.IO 二进制附件） |
| `audio_done` | `{ sessionId, sentenceId }` | 某句音频结束 |
| `session.done` | `{ sessionId }` | 本批文本全部合成完成 |
| `audio_stopped` | `{ sessionId, remainingSentences }` | 停止播放（手动停止或被打断） |
| `full-duplex.enabled` | `{ sessionId }` | `full-duplex.enable` 成功 |
| `barge_in_detected` | `{ sessionId, timestamp }` | 全双工下检测到用户插话 |
| `turn_state` | `{ sessionId, status, currentTurn, isInterrupted }` | 话轮状态变化（仅全双工） |
| `llm_stream` | `{ sessionId, text, isComplete }` | 文本流转发回显（仅全双工） |
| `session.metrics` | `{ sessionId, latency, turnTaking, state }` | 对 `session.metrics` 的应答 |
| `error` | `{ code, message }` | 见 §9 |

接收二进制的一条稳妥写法（不同版本 socket.io-client 可能给 ArrayBuffer / Buffer / Blob）：

```js
async function toArrayBuffer(data) {
  if (data instanceof ArrayBuffer) return data;
  if (ArrayBuffer.isView(data)) {
    return data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength);
  }
  if (typeof Blob !== 'undefined' && data instanceof Blob) return await data.arrayBuffer();
  throw new Error('unsupported binary payload');
}

socket.on('audio_chunk', async (payload, binary) => {
  const raw = binary ?? payload.audio; // 两种接收形态都兼容
  player.push(await toArrayBuffer(raw));
});
```

---

## 5. 三条接入路径

### 5.1 只要识别：按住说话（PTT）

```
client  session.start {sessionId, language}
server  session.started
client  asr-start {sessionId}
server  asr-ready
loop    asr-audio  ({sessionId}, pcm16k)
client  asr-end {sessionId}
server  transcription {isFinal:true}
server  asr-closed
```

规则：

1. **先 `asr-start`，收到 `asr-ready` 才发音频。** 未调用 `asr-start` 时 `is_asr_active=false`，音频会被直接丢弃（只有"会话正在复活"的约 0.5 秒窗口会暂存最多 64 KB）。
2. 一轮结束后等 `transcription` / `asr-closed` 再开下一轮；同一个 session 可以反复 `asr-start`。
3. 服务端可能**先于你的 `asr-end`** 自动结束这一轮，客户端要把下面三种"结束"当作同一件事处理，并立刻停止录音：
   - `asr-auto-ended`：正常自动断句，随后仍会收到 `transcription`
   - `asr-silence-timeout`：全程没说话，不会收到 `transcription`
   - `asr-closed`：收尾事件
4. 收到 `asr-auto-ended` 后不要再补发 `asr-end`，避免对同一轮重复取结果（服务端会因 `asr_session_started=false` 走批量兜底）。

### 5.2 只要合成：TTS 的三种用法

| 用法 | 事件序列 | 适用 |
|---|---|---|
| 单句 | `synthesize {text, sentenceId}` | 已自行切句、逐句播放 |
| 流式文本 | `tts-text-chunk` × N → `tts-text-end` | LLM token 流，服务端负责切句 |
| 整段 | `tts-speak-text {text}` | 一次性朗读，会先停掉当前合成 |

无论哪种，服务端事件顺序都是：

```
audio_start {sentenceId}
audio_chunk × N        // 24 kHz / 16-bit / mono，分片
audio_done  {sentenceId}
... 所有句子完成后
session.done
```

**流式行为差异（很重要）**：服务端是「按批」合成，不是逐 token 出声。

| 用法 | vllm 模式 | aliyun 模式 |
|---|---|---|
| `synthesize` | 调用即触发 flush，立刻出音频 | 调用后约 50–150 ms 出音频 |
| `tts-text-chunk` | **要等到 `tts-text-end` 才开始出音频**（内部先攒待合成句子，flush 时才发上游请求） | 每句文本到齐后 50–150 ms 出音频 |
| `tts-speak-text` | 文本全部入队后开始 | 文本全部入队后开始 |

由此得出：

- 想要「边生成边播」的低延迟，**vllm 模式下用 `synthesize` 逐句发**，不要用 `tts-text-chunk` 等到 `tts-text-end`。
- vllm 的句子是**串行**合成的（不会交错），同一句拆出的多个 fragment 共享同一个 `sentenceId`。
- 逐句 `synthesize` 时，建议等上一句 `audio_done` 再发下一句，避免请求互相覆盖与并发额度竞争。

要点：

- `synthesize` 的 `sentenceId` 必填且为数字；缺失或类型不对 → `error INVALID_PAYLOAD`。自己维护自增序号即可。
- 服务端会清洗文本：去 Markdown、emoji、括号动作（如「（笑）」）、省略号，数字小数点转「点」。**不要在前端重复清洗**。
- 服务端按 `。 ！ ？ ! ? \n` 切句：首句 ≥ 15 字、后续 ≥ 30 字才切，否则等更多文本；超长会强制切（首句 80 / 后续 200 字符）。流式喂 token 即可，**不用自己切句**。
- `audio_done` 只代表该句音频已发完，不代表播放队列已播完；判断"播完"要么等 `session.done` + 本地队列清空，要么按累计字节数估算时长。
- 清洗后为空的文本（纯 emoji / 纯 Markdown 标记）不会产生音频，**也不会发 `session.done`**；凡是等它收尾的地方都要加超时（建议 10s）。
- 停止：`stop-synthesis` → `audio_stopped`。对未知 session 也幂等返回 `audio_stopped`，前端不会卡在"正在播放"。

### 5.3 全双工 / 打断

```
client  full-duplex.enable {sessionId}
server  full-duplex.enabled
client  asr-start {sessionId} + 持续推流
server  audio_start / audio_chunk ...   （AI 播报）
用户插话
server  barge_in_detected + audio_stopped
client  立即清空播放队列，继续推流
```

- 打断检测是**能量阈值**（默认 RMS 0.01），只在 ASR 进行中且持续有音频帧时才生效。
- 开启后额外获得 `turn_state`、`llm_stream`、`session.metrics` 三类事件，可用于 UI 状态与延迟统计。
- 不要再自己写 VAD 去抢停播，服务端已经做了；客户端只负责收到 `audio_stopped` 后清队列。

---

## 6. 参考实现（浏览器，可复制）

> 下面是 Web 端的**主流程**示例：能跑通「建会话 → 识别 → 合成 → 播放」，可作为起点。Node / iOS / Android / 小程序只需替换采集与播放（事件契约见 §4 不变），生产环境还需要补「附」里列的重连、重试与并发处理。

```js
import { io } from 'socket.io-client';

const BASE_URL = 'http://host:9999';
const ASR_RATE = 16000;
const TTS_RATE = 24000;

const socket = io(`${BASE_URL}/audio`, {
  transports: ['websocket'],
  reconnection: true,
});

// ---------- 工具：二进制归一化 ----------
async function toArrayBuffer(data) {
  if (data instanceof ArrayBuffer) return data;
  if (ArrayBuffer.isView(data)) {
    return data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength);
  }
  if (typeof Blob !== 'undefined' && data instanceof Blob) return await data.arrayBuffer();
  throw new Error('unsupported binary payload');
}

// ---------- 播放器：按到达顺序排队播放 24k PCM ----------
class PcmPlayer {
  constructor(sampleRate = TTS_RATE) {
    this.sampleRate = sampleRate;
    this.queue = [];
    this.pending = new Uint8Array(0); // 未凑成整样本的尾巴字节
    this.playing = false;
    this.ctx = null;
    this.current = null;
  }
  ctxOrCreate() {
    if (!this.ctx) this.ctx = new AudioContext({ sampleRate: this.sampleRate });
    if (this.ctx.state === 'suspended') this.ctx.resume();
    return this.ctx;
  }
  push(arrayBuffer) {
    const chunk = new Uint8Array(arrayBuffer);
    const merged = new Uint8Array(this.pending.length + chunk.length);
    merged.set(this.pending, 0);
    merged.set(chunk, this.pending.length);
    const even = merged.length & ~1;      // 只取完整的 16-bit 样本
    this.pending = merged.slice(even);    // 奇数尾巴留到下一块
    if (even > 0) {
      this.queue.push(merged.buffer.slice(0, even));
      this.drain();
    }
  }
  clear() {
    this.queue.length = 0;
    this.pending = new Uint8Array(0);
    if (this.current) {
      try { this.current.stop(); } catch {}
      this.current = null;
    }
  }
  async drain() {
    if (this.playing) return;
    this.playing = true;
    const ctx = this.ctxOrCreate();
    while (this.queue.length) {
      const pcm = new Int16Array(this.queue.shift());
      if (!pcm.length) continue;
      const f32 = new Float32Array(pcm.length);
      for (let i = 0; i < pcm.length; i++) f32[i] = pcm[i] / 32768;
      const buffer = ctx.createBuffer(1, f32.length, this.sampleRate);
      buffer.copyToChannel(f32, 0);
      const src = ctx.createBufferSource();
      src.buffer = buffer;
      src.connect(ctx.destination);
      this.current = src;
      await new Promise((resolve) => { src.onended = resolve; src.start(); });
      this.current = null;
    }
    this.playing = false;
  }
}

const player = new PcmPlayer(24000);

// ---------- 采集：16k 单声道 Int16 PCM ----------
async function startMic(onFrame) {
  const stream = await navigator.mediaDevices.getUserMedia({
    audio: { channelCount: 1, echoCancellation: true, noiseSuppression: true, autoGainControl: true },
  });
  const ctx = new AudioContext({ sampleRate: ASR_RATE }); // 让浏览器重采样到 16k
  await ctx.resume();
  const source = ctx.createMediaStreamSource(stream);
  const node = ctx.createScriptProcessor(1024, 1, 1); // ≈64ms；生产建议换 AudioWorklet
  node.onaudioprocess = (e) => {
    const input = e.inputBuffer.getChannelData(0);
    const pcm = new Int16Array(input.length);
    for (let i = 0; i < input.length; i++) {
      const s = Math.max(-1, Math.min(1, input[i]));
      pcm[i] = s < 0 ? s * 0x8000 : s * 0x7fff;
    }
    onFrame(pcm.buffer);
  };
  source.connect(node);
  node.connect(ctx.destination); // 必须连到 destination，节点才会被驱动
  return {
    async stop() {
      node.disconnect();
      source.disconnect();
      stream.getTracks().forEach((t) => t.stop());
      await ctx.close();
    },
  };
}

// ---------- 事件绑定 ----------
// 注意：crypto.randomUUID 只在安全上下文（https / localhost）可用；内网 http 访问要兜底。
let sessionId =
  (globalThis.crypto?.randomUUID?.() ??
    `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`);

socket.on('session.started', (p) => console.log('session started', p.sessionId));
socket.on('asr-ready', () => console.log('asr ready'));
socket.on('transcription', (p) => {
  if (p.isFinal) console.log('识别结果:', p.text);
  else console.log('中间结果:', p.text);
});
socket.on('asr-auto-ended', () => stopRecording());
socket.on('asr-silence-timeout', () => { stopRecording(); console.warn('没有检测到说话'); });
socket.on('asr-closed', () => console.log('asr closed'));
socket.on('audio_start', (p) => console.log('sentence start', p.sentenceId));
socket.on('audio_chunk', async (payload, binary) => {
  player.push(await toArrayBuffer(binary ?? payload.audio));
});
socket.on('audio_done', (p) => console.log('sentence done', p.sentenceId));
socket.on('session.done', () => console.log('all audio synthesized'));
socket.on('audio_stopped', () => player.clear());
socket.on('barge_in_detected', () => {
  player.clear();          // 立刻静音
  // 继续推流，不要停麦克风
});
socket.on('session-closed', (p) => {
  console.warn('session closed:', p.reason); // idle-timeout 时重新 session.start 即可
});
socket.on('error', (e) => console.error('[voice error]', e.code, e.message));

// ---------- 一轮 PTT ----------
let recorder = null;

async function startTurn() {
  const opts = {
    sessionId,
    language: 'Auto',
    // voice: 'vivian', // 不传则用服务端默认音色；取值必须来自 /voice/tts 的 supportedVoices
  };
  socket.emit('session.start', opts);
  await once('session.started', 5000);

  socket.emit('asr-start', { sessionId });
  await once('asr-ready', 5000);

  recorder = await startMic((pcm) => socket.emit('asr-audio', { sessionId }, pcm));
}

async function endTurn() {
  await stopRecording();
  socket.emit('asr-end', { sessionId });
}

async function stopRecording() {
  if (!recorder) return;
  const r = recorder;
  recorder = null;
  await r.stop();
}

// 简易一次性等待
function once(event, timeoutMs = 10000) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => { socket.off(event, handler); reject(new Error(`${event} timeout`)); }, timeoutMs);
    const handler = (data) => { clearTimeout(timer); socket.off(event, handler); resolve(data); };
    socket.on(event, handler);
  });
}

// ---------- 朗读一段文本 ----------
function speak(text) {
  player.clear();
  socket.emit('tts-speak-text', { sessionId, text });
}

function stopSpeaking() {
  player.clear();
  socket.emit('stop-synthesis', { sessionId });
}

// ---------- 其余客户端能力（按 UI 需要接） ----------
let sentenceSeq = 0;

// 逐句合成（vllm 下低延迟首选），sentenceId 自增且必须是数字
function synthesize(text) {
  socket.emit('synthesize', { sessionId, text, sentenceId: sentenceSeq++ });
}

// 流式文本（服务端负责切句；vllm 下要等 tts-text-end 才出声）
function streamText(text) {
  socket.emit('tts-text-chunk', { sessionId, text });
}
function endStreamText() {
  socket.emit('tts-text-end', { sessionId });
}

// 全双工 / 打断
function enableFullDuplex() {
  socket.emit('full-duplex.enable', { sessionId });
}
socket.on('full-duplex.enabled', () => console.log('full duplex on'));
socket.on('turn_state', (p) => console.log('turn', p.status, p.isInterrupted));
socket.on('llm_stream', (p) => { /* 可选：打字机效果，仅全双工 */ });

// 指标
function requestMetrics() {
  socket.emit('session.metrics', { sessionId });
}
socket.on('session.metrics', (m) => console.log('metrics', m.latency, m.turnTaking));

// 主动结束
function endSession() {
  socket.emit('session.end', { sessionId });
}
socket.on('session.ended', () => console.log('session ended'));
```

注意 `startTurn()` 里每次都会重发 `session.start`：这是幂等且安全的最简写法（同 socket、同 sessionId 会复用已有会话）。如果你希望只在首次创建，加一个 `let started = false` 即可。

但要记得：**复用会话时新传入的 `voice` / `instructions` 会被忽略**。用户切换音色必须 `session.end` 后重建，或直接换一个 `sessionId`。

---

## 7. vllm 与 aliyun 的差异（客户端视角）

两套部署（vllm 实例 / aliyun 实例）**用同一份客户端代码**，只换 `BASE_URL`。模式、音色、能力都在运行时从 `/voice/tts` 与 `/voice/diagnose` 读，不要打包两个版本。切换实例时要重新建 socket 并重新 `session.start`：session 存在各自进程内，跨实例复用同一个 `sessionId` 可能撞到别人的会话。

| 项 | vllm 模式 | aliyun 模式 |
|---|---|---|
| 客户端协议 | 完全一致 | 完全一致 |
| ASR 形态 | 批量：整段音频一次请求返回结果，**没有中间结果** | 实时流式：有 `isFinal:false` 的中间结果 |
| "说完"判定 | 本地能量断句；`vllm.asr_endpoint_silence_ms` 默认 `0` 表示"从开录起固定 `asr_silence_timeout_ms`（8s）" | 云端 VAD `aliyun.asr_silence_duration_ms`（默认 1200ms）+ 本地 interim 稳定 `aliyun.asr_stable_duration_ms`（默认 1200ms），先到先算 |
| 音色来源 | `vllm.tts_supported_voices` | `aliyun.tts_supported_voices`（默认同为 9 个） |
| 流式 TTS | `tts-text-chunk` 要等 `tts-text-end` 才出声；低延迟请用 `synthesize` 逐句 | `tts-text-chunk` 每句延迟 50–150 ms 即出声 |
| `instructions` | vLLM-Omni 支持（含 CustomVoice） | 取决于模型；`qwen3-tts-flash-realtime` 不支持 instruct，传了不会改变语气 |
| `taskType` / `refAudio` / `refText` | 支持 CustomVoice / VoiceDesign / Base | 不生效 |
| 首包延迟 | 首次请求可能触发模型加载，`asr_timeout_seconds` 默认 15s | 需要建上游 WS，通常几百 ms |
| 典型故障 | 音色不在白名单 → provider 每句 400（服务端已回退默认音色） | `tts_model` 不是 `*-realtime` 模型 → 连接被拒 / 完全没音频 |

**客户端必须知道的一条**：vllm 模式下如果 `vllm.asr_endpoint_silence_ms` 仍是 `0`，任何超过 8 秒的连续说话都会被服务端判成"没说话超时"（`asr-silence-timeout`），且不会返回文本。客户端无法绕过，只能：

- 让运维把 `vllm.asr_endpoint_silence_ms` 设为 `400`–`800`（`config.example.yaml` 的推荐值），或
- 客户端保证单轮 ≤ 8 秒就发 `asr-end`。

**音色**：服务端对大小写不敏感，返回的是配置里的规范写法。不在白名单的 `voice` 会被**静默回退**成默认音色（服务端只打一条 warn 日志），前端不会收到错误。所以音色下拉一定要读 `/voice/tts`，不要沿用旧值（如 `Cherry` / `Maia`，都不在阿里云实时 TTS 的支持列表里）。

---

## 8. 会话生命周期

| 行为 | 结果 |
|---|---|
| `session.start` 不传 `sessionId` | 用当前 socket.id 作为 sessionId |
| 同一 socket 换 sessionId 再 start | 旧 session 被销毁 |
| 同一 socket、同一 sessionId 重复 start | **复用已有会话**，本次传入的 `voice` / `instructions` 被忽略；要换音色先 `session.end` 或换新 sessionId |
| 同一 sessionId 从新 socket start | 旧 session 被销毁后重建 |
| 空闲 60s（`session.idle_timeout_ms`） | 先发 `session-closed {reason:"idle-timeout"}`，再销毁 |
| 收到 `session-closed` 后继续用旧 sessionId | `asr-start` / `synthesize` 等会用 1 小时内的启动参数**原地复活**，前端无感 |
| 服务重启后再用旧 sessionId | 没有快照 → `error SESSION_NOT_FOUND`，必须重发 `session.start` |
| socket 断开 | 该 socket 的 session 立即销毁；Socket.IO 自动重连后**必须重新 `session.start`**（`sessionId` 可以复用） |
| 并发超过 20 | `error { code:"SESSION_START_ERROR", message:"Max concurrent sessions (20) reached" }` |

实践建议：

- `sessionId` 用 `crypto.randomUUID()` 生成并保存在内存（不要每次点击都换），这样空闲回收后能自动复活。
- 收到 `session-closed` 不需要刷新页面：直接 `session.start` 或 `asr-start` 即可。
- 页面隐藏 / 组件卸载时调 `session.end`，别等服务端 60s 回收。

---

## 9. 错误处理

统一形态：`error` 事件，`{ code, message }`。

| code | 含义 | 客户端动作 |
|---|---|---|
| `INVALID_PAYLOAD` | 字段缺失/类型错（如 `synthesize` 少 `sentenceId`） | 修代码，不要重试 |
| `SESSION_NOT_FOUND` | 会话不存在且无法复活 | 重发 `session.start` 后重试一次 |
| `SESSION_START_ERROR` | 建会话失败（含并发超限、复活失败） | 读 `message`；超限则排队或提示稍后再试 |
| `ASR_ERROR` / `TTS_ERROR` | 业务层错误 | 提示用户，记录日志 |
| `PROVIDER_BUSY` | provider 并发额度用尽 | 指数退避重试（500ms 起） |
| `PROVIDER_TIMEOUT` | 上游超时（ASR 默认 15s，TTS 默认 120s） | 重试一次；仍失败报运维 |
| `PROVIDER_CONNECT_ERROR` / `PROVIDER_SEND_ERROR` / `PROVIDER_RECEIVE_ERROR` | 上游连接/收发失败 | 重试一次，检查 provider 是否存活 |
| `PROVIDER_CONFIG_ERROR` / `PROVIDER_INVALID_STATE` | 配置或状态问题 | 报运维（多半是模型名、密钥、URL） |
| `INTERNAL_ERROR` | 未归类内部错误 | 报运维并附 sessionId + 时间 |

HTTP 侧：

- `400`：`audio` 缺失或 base64 非法
- `429`：provider 忙（`PROVIDER_BUSY`）
- `500`：其它 provider 错误

不要对 `INVALID_PAYLOAD` 做自动重试，它一定是客户端字段问题。

---

## 10. 排错：症状 → 原因

| 症状 | 优先怀疑 |
|---|---|
| 握手 400 / 前端报 CORS | 命名空间写错（写成 `path:'/audio'`）、来源不在 `allowed_origins`、代理没转发 `/socket.io/` |
| 收到 `asr-ready`，但永远没有 `transcription` | 音频是压缩格式（WebM/Opus）；采样率不是 16k；音频在 `asr-start` 之前就发了；既没发 `asr-end` 也没触发自动断句 |
| `transcription` 的 `text` 为空 | 话说得太短/音量太低；整段都是静音帧；ASR 确实没识别出内容（这时不会报错，只是 text 为空串） |
| 说一句被切成好几轮 | vllm 模式 `asr_endpoint_silence_ms` 太小；aliyun 模式 `asr_silence_duration_ms` / `asr_stable_duration_ms` 太小（两边要一起调大） |
| 说话超过 8 秒被截断（vllm） | `vllm.asr_endpoint_silence_ms=0` 的历史行为，见 §7 |
| `tts-text-chunk` 发完一直没有 `audio_chunk` | vllm 模式在等 `tts-text-end`（见 §5.2）；或文本太短还没达到切句长度 |
| `audio_start` 有，但没有 `audio_chunk` | 音色被回退不影响出声，重点查：TTS provider 是否健康（`/voice/health`）、`aliyun.tts_model` 是否为 `*-realtime`、文本是否被清洗成空串（纯 emoji/Markdown） |
| 有 `audio_chunk` 但没声音 | 播放端按错误采样率解码；忘了 Int16 → Float32；`AudioContext` 处于 `suspended`（需用户手势后 `resume()`） |
| 声音断续/爆音 | 每个 chunk 都新建 `AudioContext`；没排队直接并发播放；把 chunk 当成完整句子 |
| 打断没反应 | 没调 `full-duplex.enable`；或播报期间停了麦克风（必须持续推流才能检测） |
| 空闲一会儿后点麦没反应，但没报错 | 已 `session-closed`，但客户端没重建；用固定 `sessionId` + `session.start`/`asr-start` 可自动复活 |
| 说中文却识别成英文/乱码 | `session.start.language` 传了错误值；默认 `Auto` 即可 |

服务端日志关键字（让运维按 sessionId 搜）：`TTS voice: requested=`（音色是否被回退）、`ASR silence timeout (`（哪类超时）、`Session was reclaimed`（是否发生复活）。

---

## 11. 验收清单

接入完成后逐项确认，全部通过才算完：

- [ ] `GET /voice/health` 返回 `status:"ok"`，`mode` 与预期一致
- [ ] 前端音色下拉的选项 == `/voice/tts` 的 `supportedVoices`
- [ ] PTT 一轮：`asr-ready` → 持续 `asr-audio` → `asr-end` → `transcription(isFinal:true)` → `asr-closed`
- [ ] 开麦后持续推静音帧 8 秒：收到 `asr-silence-timeout`，且不会收到伪造的文本
- [ ] 说一句长话（> 10 秒）：没有被提前截断（vllm 调 `asr_endpoint_silence_ms`；aliyun 调 `asr_silence_duration_ms`）
- [ ] TTS：`audio_start` → 多个 `audio_chunk` → `audio_done` → `session.done`，播放完整无断续
- [ ] `stop-synthesis` 后 200 ms 内静音，且收到 `audio_stopped`
- [ ] 全双工：播报中点麦，收到 `barge_in_detected` + `audio_stopped`，播放队列被清空
- [ ] 空闲 60 秒收到 `session-closed`，再点麦无需刷新即可恢复
- [ ] 走反向代理时 WebSocket 升级正常（Network 面板 `101 Switching Protocols`）
- [ ] 断网重连后，旧 `sessionId` 仍可 `asr-start`（或已重新 `session.start`）
- [ ] `node clients/voice-sdk/scripts/smoke.mjs --url <网关>` 全绿（可按环境加 `--skip-asr` / `--skip-tts`）

---

## 12. 一屏速查

```
连接   io('http://host:9999/audio', { transports:['websocket'] })

识别   session.start → session.started
       asr-start → asr-ready
       asr-audio ({sessionId}, pcm16@16k) × N
       asr-end  → transcription(isFinal) → asr-closed

合成   synthesize {text, sentenceId}
       或 tts-text-chunk × N → tts-text-end
       或 tts-speak-text {text}
       → audio_start → audio_chunk × N (pcm16@24k) → audio_done → session.done

停止   stop-synthesis → audio_stopped
打断   full-duplex.enable → 播报中说话 → barge_in_detected + audio_stopped

音频   上行 16 kHz / 下行 24 kHz，16-bit 小端单声道裸 PCM
      采样率以 /voice/diagnose 的 config.audio 为准
错误   error { code, message }

工具   clients/voice-sdk                 TypeScript SDK
      clients/voice-sdk/scripts/smoke.mjs  协议冒烟脚本
```

---

## 附：本文档不覆盖的边界（新用户自查）

1. **部署参数**：地址、端口、是否 HTTPS、CORS 白名单、反向代理规则，由运维提供；本文一律用 `<host>:9999` 占位。
2. **非浏览器端**：§6 的采集/播放是 Web Audio 实现。Node、iOS/Android、小程序需要自备 PCM 采集与播放；事件契约（§4）完全通用，Node 下 `socket.io-client` 的二进制是 `Buffer`，可直接 emit。
3. **生产级状态机**：示例只演示 happy path，没有覆盖连接重连、`session.start` 失败重试、同一用户多轮并发、页面切后台、录音权限拒绝/设备切换。上线前要补。
4. **采样率**：已通过 `/voice/diagnose` 的 `config.audio.asrSampleRate` / `ttsSampleRate` 暴露（本次新增）；旧版本没有该字段时按默认 16k/24k。运维改过 `audio.*` 就必须同步客户端，否则识别乱码、播放变声。
5. **Base / VoiceDesign 的参考音频**：`refAudio` / `refText` 原样透传给 vLLM，网关不校验格式；具体语义以 vLLM 部署为准，先与服务端确认。aliyun 模式忽略 `taskType` / `refAudio` / `refText`。
6. **鉴权与配额**：当前没有鉴权、没有按用户限流；多租户或公网场景需要在网关前自行加。

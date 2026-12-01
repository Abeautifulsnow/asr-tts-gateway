#!/usr/bin/env node
/**
 * sime-asr-tts 协议冒烟测试。
 *
 * 不依赖麦克风：用合成 PCM 跑完「会话 → ASR → TTS → 结束」整条链路，
 * 断言的是协议闭环与字段，而不是识别准确率。
 *
 * 用法：
 *   node scripts/smoke.mjs --url http://127.0.0.1:9999
 *   node scripts/smoke.mjs --url http://host:9999 --skip-asr
 *   node scripts/smoke.mjs --url http://host:9999 --dry-run
 */

import process from 'node:process';
import { io } from 'socket.io-client';

const HELP = `sime-asr-tts smoke test

Usage:
  node scripts/smoke.mjs [options]

Options:
  -u, --url <url>         网关地址（默认 http://127.0.0.1:9999）
      --timeout <ms>      单步超时（默认 15000）
      --tts-timeout <ms>  TTS 等待 session.done 的超时（默认 60000）
      --voice <name>      指定音色（默认用 /voice/tts 的 defaultVoice）
      --skip-asr          跳过 ASR 链路
      --skip-tts          跳过 TTS 链路
      --require-healthy   /voice/health 不是 ok 时直接失败
      --dry-run           只校验参数并打印计划，不发请求
      --json              以 JSON 输出结果
  -h, --help              显示帮助

Exit code: 0 通过，1 失败，2 参数错误
`;

const DEFAULTS = {
  url: 'http://127.0.0.1:9999',
  timeout: 15_000,
  ttsTimeout: 60_000,
  voice: undefined,
  asr: true,
  tts: true,
  dryRun: false,
  json: false,
  requireHealthy: false,
  help: false,
};

function parseArgs(argv) {
  const options = { ...DEFAULTS };

  for (let index = 0; index < argv.length; index++) {
    const arg = argv[index];
    const nextValue = () => {
      const value = argv[++index];
      if (value === undefined) throw new Error(`${arg} requires a value`);
      return value;
    };

    switch (arg) {
      case '--url':
      case '-u':
        options.url = nextValue();
        break;
      case '--timeout':
        options.timeout = Number(nextValue());
        break;
      case '--tts-timeout':
        options.ttsTimeout = Number(nextValue());
        break;
      case '--voice':
        options.voice = nextValue();
        break;
      case '--skip-asr':
        options.asr = false;
        break;
      case '--skip-tts':
        options.tts = false;
        break;
      case '--require-healthy':
        options.requireHealthy = true;
        break;
      case '--dry-run':
        options.dryRun = true;
        break;
      case '--json':
        options.json = true;
        break;
      case '--help':
      case '-h':
        options.help = true;
        break;
      default:
        throw new Error(`unknown argument: ${arg}`);
    }
  }

  if (!Number.isFinite(options.timeout) || options.timeout <= 0) {
    throw new Error('--timeout must be a positive number');
  }
  if (!Number.isFinite(options.ttsTimeout) || options.ttsTimeout <= 0) {
    throw new Error('--tts-timeout must be a positive number');
  }

  const parsed = new URL(options.url);
  if (!['http:', 'https:'].includes(parsed.protocol)) {
    throw new Error(`unsupported protocol: ${parsed.protocol}`);
  }
  options.url = options.url.replace(/\/+$/, '');

  return options;
}

let options;
try {
  options = parseArgs(process.argv.slice(2));
} catch (error) {
  console.error(`Argument error: ${error?.message ?? error}`);
  console.error('Run with --help for usage.');
  process.exit(2);
}

if (options.help) {
  console.log(HELP);
  process.exit(0);
}

const summary = { url: options.url, steps: [], passed: 0, failed: 0, skipped: 0 };

function log(message) {
  if (!options.json) console.log(message);
}

function record(step) {
  summary.steps.push(step);
  if (step.ok) summary.passed += 1;
  else summary.failed += 1;

  if (options.json) return;
  const status = step.ok ? 'PASS' : 'FAIL';
  const detail = step.detail ? ` — ${step.detail}` : '';
  console.log(`${status} ${step.name} (${step.ms}ms)${detail}`);
  if (step.warn) console.log(`WARN ${step.name}: ${step.warn}`);
}

function skip(name, reason) {
  summary.skipped += 1;
  summary.steps.push({ name, ok: true, skipped: true, ms: 0, detail: reason });
  if (!options.json) console.log(`SKIP ${name} — ${reason}`);
}

async function runStep(name, fn) {
  const started = Date.now();
  try {
    const outcome = await fn();
    const detail = typeof outcome === 'string' ? outcome : outcome?.detail;
    const warn = typeof outcome === 'object' && outcome ? outcome.warn : undefined;
    record({ name, ok: true, ms: Date.now() - started, detail, warn });
    return outcome;
  } catch (error) {
    record({ name, ok: false, ms: Date.now() - started, detail: error?.message ?? String(error) });
    throw error;
  }
}

async function getJson(path) {
  let response;
  try {
    response = await fetch(`${options.url}${path}`, {
      signal: AbortSignal.timeout(options.timeout),
    });
  } catch (error) {
    // 把 undici 的 "fetch failed" 还原成可读原因（ECONNREFUSED / timeout 等）。
    const cause = error?.cause?.code ?? error?.cause?.message ?? error?.message ?? String(error);
    throw new Error(`request failed (${cause})`);
  }
  const text = await response.text();
  let body = null;
  if (text) {
    try {
      body = JSON.parse(text);
    } catch {
      body = text;
    }
  }
  if (!response.ok) {
    throw new Error(`HTTP ${response.status}: ${typeof body === 'string' ? body : JSON.stringify(body)}`);
  }
  return body;
}

function connectSocket() {
  const namespaceUrl = `${options.url}/audio`;
  const socket = io(namespaceUrl, {
    transports: ['websocket'],
    reconnection: false,
    forceNew: true,
    timeout: options.timeout,
  });

  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      cleanup();
      socket.close();
      reject(new Error(`socket connect timeout (${options.timeout}ms)`));
    }, options.timeout);

    const onConnect = () => {
      cleanup();
      resolve(socket);
    };
    const onError = (error) => {
      cleanup();
      socket.close();
      reject(new Error(`socket connect_error: ${error?.message ?? error}`));
    };
    const cleanup = () => {
      clearTimeout(timer);
      socket.off('connect', onConnect);
      socket.off('connect_error', onError);
    };

    socket.on('connect', onConnect);
    socket.on('connect_error', onError);
  });
}

function waitEvent(socket, event, { timeoutMs = options.timeout, filter, label = event } = {}) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      cleanup();
      reject(new Error(`${label} timeout (${timeoutMs}ms)`));
    }, timeoutMs);

    const onEvent = (...args) => {
      const payload = args[0];
      if (filter && !filter(payload, args)) return;
      cleanup();
      resolve(args.length > 1 ? args : payload);
    };
    const onError = (error) => {
      cleanup();
      reject(new Error(`server error ${error?.code ?? ''}: ${error?.message ?? error}`));
    };
    const onDisconnect = (reason) => {
      cleanup();
      reject(new Error(`socket disconnected: ${reason}`));
    };
    const cleanup = () => {
      clearTimeout(timer);
      socket.off(event, onEvent);
      socket.off('error', onError);
      socket.off('disconnect', onDisconnect);
    };

    socket.on(event, onEvent);
    socket.on('error', onError);
    socket.on('disconnect', onDisconnect);
  });
}

/**
 * 等这一轮 ASR 真正结束：final transcription / asr-silence-timeout / asr-closed
 * 三者任一都算结束（服务端可能先于客户端自动断句）。
 */
function waitForTurnEnd(socket, timeoutMs) {
  // 返回 { settled, promise }：调用方在推流前挂监听，并在 settled 后不再发 asr-end。
  const state = { settled: false, promise: undefined };
  state.promise = new Promise((resolve, reject) => {
    let lastText = '';

    const finish = (result) => {
      if (state.settled) return;
      state.settled = true;
      cleanup();
      resolve(result);
    };
    const fail = (error) => {
      if (state.settled) return;
      state.settled = true;
      cleanup();
      reject(error);
    };

    const timer = setTimeout(() => fail(new Error(`ASR turn did not end within ${timeoutMs}ms`)), timeoutMs);

    const onTranscription = (payload) => {
      if (!payload?.isFinal) {
        if (payload?.text) lastText = payload.text;
        return;
      }
      finish({ text: payload.text ?? '', final: true, empty: !payload.text, language: payload.language ?? null });
    };
    const onSilence = () => finish({ text: '', final: false, empty: true, reason: 'asr-silence-timeout' });
    const onClosed = () => finish({ text: lastText, final: false, empty: !lastText, reason: 'asr-closed' });
    const onError = (error) => fail(new Error(`server error ${error?.code ?? ''}: ${error?.message ?? error}`));

    const cleanup = () => {
      clearTimeout(timer);
      socket.off('transcription', onTranscription);
      socket.off('asr-silence-timeout', onSilence);
      socket.off('asr-closed', onClosed);
      socket.off('error', onError);
    };

    socket.on('transcription', onTranscription);
    socket.on('asr-silence-timeout', onSilence);
    socket.on('asr-closed', onClosed);
    socket.on('error', onError);
  });
  return state;
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** 生成一段带淡入淡出的 16-bit 单声道 PCM，模拟说话能量。 */
function tonePcm16(seconds, sampleRate, frequency = 220, amplitude = 0.25) {
  const sampleCount = Math.max(1, Math.floor(seconds * sampleRate));
  const buffer = new ArrayBuffer(sampleCount * 2);
  const view = new DataView(buffer);
  const fade = Math.min(Math.floor(sampleRate * 0.01), Math.floor(sampleCount / 2));

  for (let i = 0; i < sampleCount; i++) {
    let gain = amplitude;
    if (i < fade) gain *= i / fade;
    const tail = sampleCount - 1 - i;
    if (tail < fade) gain *= tail / fade;

    const sample = Math.sin((2 * Math.PI * frequency * i) / sampleRate) * gain;
    view.setInt16(i * 2, Math.round(Math.max(-1, Math.min(1, sample)) * 32767), true);
  }
  return buffer;
}

async function streamPcm(socket, sessionId, buffer, sampleRate, frameMs = 40) {
  const bytesPerFrame = Math.max(2, Math.floor((sampleRate * frameMs) / 1000) * 2);
  for (let offset = 0; offset < buffer.byteLength; offset += bytesPerFrame) {
    const slice = buffer.slice(offset, Math.min(offset + bytesPerFrame, buffer.byteLength));
    socket.emit('asr-audio', { sessionId }, slice);
    await sleep(5);
  }
}

async function runAsrRoundTrip(socket, sessionId, asrRate) {
  return runStep('ASR round-trip', async () => {
    const ready = waitEvent(socket, 'asr-ready', { label: 'asr-start' });
    socket.emit('asr-start', { sessionId });
    await ready;

    // 先挂监听：服务端可能在推流期间就自动断句。
    const turn = waitForTurnEnd(socket, options.timeout);
    const pcm = tonePcm16(1.2, asrRate);
    await streamPcm(socket, sessionId, pcm, asrRate);

    // 已经自动断句就不要再发 asr-end，否则服务端会走批量兜底重复识别。
    if (!turn.settled) socket.emit('asr-end', { sessionId });
    return turn.promise;
  });
}

async function runTtsRoundTrip(socket, sessionId, ttsRate) {
  const stats = { chunks: 0, bytes: 0, sentences: new Set() };
  const onChunk = (payload, binary) => {
    const raw = binary ?? payload?.audio;
    if (!raw) return;
    stats.chunks += 1;
    stats.bytes += raw.byteLength ?? raw.length ?? 0;
    stats.sentences.add(payload?.sentenceId ?? 0);
  };

  return runStep('TTS round-trip', async () => {
    const done = waitEvent(socket, 'session.done', {
      timeoutMs: options.ttsTimeout,
      label: 'session.done',
    });
    socket.on('audio_chunk', onChunk);
    try {
      socket.emit('tts-speak-text', {
        sessionId,
        text: '你好，这是一次语音网关的冒烟测试。',
      });
      await done;
    } finally {
      socket.off('audio_chunk', onChunk);
    }

    if (stats.bytes === 0) {
      throw new Error('session.done 到达但没有收到 audio_chunk');
    }
    return `chunks=${stats.chunks} bytes=${stats.bytes} sentences=${stats.sentences.size} rate=${ttsRate}`;
  });
}

async function collectServiceInfo() {
  await runStep('GET /voice/health', async () => {
    const health = await getJson('/voice/health');
    if (!health || typeof health.status !== 'string') {
      throw new Error('response missing status');
    }
    const detail = `status=${health.status} mode=${health.mode ?? '?'} asr=${health.providers?.asr?.healthy} tts=${health.providers?.tts?.healthy}`;
    if (health.status !== 'ok') {
      if (options.requireHealthy) throw new Error(`status=${health.status}`);
      return { detail, warn: 'provider degraded; ASR/TTS 调用可能失败' };
    }
    return detail;
  });

  let voiceInfo = null;
  await runStep('GET /voice/tts', async () => {
    voiceInfo = await getJson('/voice/tts');
    if (!Array.isArray(voiceInfo?.supportedVoices)) {
      throw new Error('response missing supportedVoices');
    }
    return `defaultVoice=${voiceInfo.defaultVoice} supported=${voiceInfo.supportedVoices.length}`;
  });

  let sampleRates = null;
  await runStep('GET /voice/diagnose', async () => {
    const diagnose = await getJson('/voice/diagnose');
    const audio = diagnose?.config?.audio;
    if (!audio) {
      return { detail: 'config.audio 缺失（服务端为旧版本，默认按 16000/24000）', warn: '采样率字段不可用' };
    }
    sampleRates = {
      asr: Number(audio.asrSampleRate),
      tts: Number(audio.ttsSampleRate),
    };
    if (!Number.isFinite(sampleRates.asr) || !Number.isFinite(sampleRates.tts)) {
      throw new Error(`invalid sample rates: ${JSON.stringify(audio)}`);
    }
    return `asrSampleRate=${sampleRates.asr} ttsSampleRate=${sampleRates.tts}`;
  });

  const asrRate = sampleRates?.asr ?? 16_000;
  const ttsRate = sampleRates?.tts ?? 24_000;
  if (asrRate !== 16_000 || ttsRate !== 24_000) {
    log(`WARN 服务端采样率不是默认值（asr=${asrRate}, tts=${ttsRate}），客户端必须同步`);
  }
  return { voiceInfo, asrRate, ttsRate };
}

async function main() {
  log(`smoke target: ${options.url}`);

  if (options.dryRun) {
    log(`plan: health${options.asr ? ' → asr' : ''}${options.tts ? ' → tts' : ''} → session.end`);
    log(`timeout=${options.timeout}ms ttsTimeout=${options.ttsTimeout}ms voice=${options.voice ?? '<server default>'}`);
    return;
  }

  const { voiceInfo, asrRate, ttsRate } = await collectServiceInfo();
  const socket = await connectSocket();
  const sessionId = `smoke-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
  const voice = options.voice ?? voiceInfo?.defaultVoice;

  try {
    await runStep('session.start', async () => {
      const started = waitEvent(socket, 'session.started', { label: 'session.start' });
      socket.emit('session.start', {
        sessionId,
        language: 'Auto',
        ...(voice ? { voice } : {}),
      });
      const payload = await started;
      if (payload?.sessionId !== sessionId) {
        throw new Error(`sessionId mismatch: ${payload?.sessionId}`);
      }
      return `sessionId=${payload.sessionId}`;
    });

    if (options.asr) {
      const turn = await runAsrRoundTrip(socket, sessionId, asrRate);

      if (turn.empty) {
        log(`WARN ASR 返回空文本（合成音不是语音，属正常；只验证链路）`);
      } else {
        log(`INFO ASR text: ${JSON.stringify(turn.text)}`);
      }
    } else {
      skip('ASR round-trip', '--skip-asr');
    }

    if (options.tts) {
      await runTtsRoundTrip(socket, sessionId, ttsRate);
    } else {
      skip('TTS round-trip', '--skip-tts');
    }

    await runStep('session.end', async () => {
      const ended = waitEvent(socket, 'session.ended', { label: 'session.end' });
      socket.emit('session.end', { sessionId });
      await ended;
      return 'ok';
    });
  } finally {
    socket.close();
  }
}

try {
  await main();
} catch (error) {
  if (!options.json) {
    console.error(`\nFAILED: ${error?.message ?? error}`);
  }
} finally {
  if (options.json) {
    console.log(JSON.stringify(summary, null, 2));
  } else {
    console.log(`\n结果: ${summary.passed} passed, ${summary.failed} failed, ${summary.skipped} skipped`);
  }
  process.exitCode = summary.failed > 0 ? 1 : 0;
}

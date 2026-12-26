// Execution Context: MAIN world (requires patching window.fetch to intercept ChatGPT Web SSE).
// Responsibilities: intercept POST /backend-api/(f/)?conversation SSE stream, track multi-segment
// assistant messages with global append deduplication, detect user stop requests, and relay
// thinking/text/done/stopped/rate_limited/human_check/error envelopes to the isolated bridge.
(function () {
  const CHANNEL_EVENT = window.__WB_CHANNEL_EVENT__;
  const STREAM_PATH_RE = /\/backend-api\/(?:f\/)?conversation\/?$/i;
  const STOP_PATH_RE = /\/backend-api\/(?:f\/)?conversation\/[^/]+\/?$|\/(stop|interrupt|cancel)(_generation)?\/?$/i;
  const RATE_LIMIT_RE = /too many requests|rate limit|usage cap|usage limit|try again later|too fast|请求过于频繁|频率过快|稍后再试/i;

  function makeEmitter(turnId) {
    let seq = 0;
    let terminated = false;
    return {
      isTerminated() {
        return terminated;
      },
      emit(kind, text, error, extra) {
        if (terminated) return;
        if (
          kind === 'done' ||
          kind === 'stopped' ||
          kind === 'error' ||
          kind === 'rate_limited' ||
          kind === 'human_check'
        ) {
          terminated = true;
        }
        seq += 1;
        const detail = Object.assign(
          {
            turn_id: turnId,
            seq,
            kind,
            text: text || '',
            error: error || '',
          },
          extra || {}
        );
        window.dispatchEvent(new CustomEvent(CHANNEL_EVENT, { detail }));
      },
    };
  }

  function isRateLimitText(msg) {
    return Boolean(msg && RATE_LIMIT_RE.test(String(msg)));
  }

  function resolveRequestMeta(input, init) {
    const url = typeof input === 'string' ? input : (input && input.url) || '';
    const method = String(
      (init && init.method) || (input && typeof input === 'object' && input.method) || 'GET'
    ).toUpperCase();
    return { url, method };
  }

  function isConversationStream(url, method) {
    if (method !== 'POST') return false;
    try {
      const u = new URL(url, location.origin);
      return STREAM_PATH_RE.test(u.pathname);
    } catch (_) {
      return STREAM_PATH_RE.test(url);
    }
  }

  function isStopRequest(url, method) {
    if (method === 'PATCH' || method === 'DELETE') {
      try {
        const u = new URL(url, location.origin);
        return /\/backend-api\/(?:f\/)?conversation\/[^/]+\/?$/i.test(u.pathname);
      } catch (_) {
        return false;
      }
    }
    if (method === 'POST') {
      try {
        const u = new URL(url, location.origin);
        return /\/(stop|interrupt|cancel)(_generation)?\/?$/i.test(u.pathname);
      } catch (_) {
        return STOP_PATH_RE.test(url);
      }
    }
    return false;
  }

  // Exported parser factory for deterministic Node unit testing and live stream use.
  function createChatgptStreamParser(emitter) {
    let activeSegment = '__default__';
    let lastSegmentRole = 'assistant';
    const segmentText = new Map();
    const segmentThinking = new Map();
    const seenAppends = new Set();
    let sawOutput = false;
    let userStopped = false;
    let currentEvent = '';

    function emitDelta(kind, chunk) {
      if (!chunk || typeof chunk !== 'string') return;
      sawOutput = true;
      emitter.emit(kind, chunk, '');
    }

    function applySnapshotText(segId, fullText, isThinking) {
      if (typeof fullText !== 'string' || !fullText) return;
      const store = isThinking ? segmentThinking : segmentText;
      const prev = store.get(segId) || '';
      if (fullText.length > prev.length && fullText.startsWith(prev)) {
        const delta = fullText.slice(prev.length);
        store.set(segId, fullText);
        emitDelta(isThinking ? 'thinking' : 'text', delta);
      } else if (!prev) {
        store.set(segId, fullText);
        emitDelta(isThinking ? 'thinking' : 'text', fullText);
      }
    }

    function applyPatchOp(path, op, val) {
      if (typeof path !== 'string') return;
      if (path === '/message/id' && typeof val === 'string' && val) {
        activeSegment = val;
        return;
      }
      if (path === '/message/author/role' && typeof val === 'string') {
        lastSegmentRole = val;
        return;
      }
      if (path === '/message/status' && typeof val === 'string') {
        if (val === 'finished_successfully') {
          if (sawOutput) {
            emitter.emit('done', '', '');
          } else {
            emitter.emit('error', '', 'chatgpt stream finished with empty content');
          }
        } else if (val === 'interrupted' || val === 'user_cancelled') {
          userStopped = true;
          emitter.emit('stopped', '', 'generation stopped');
        }
        return;
      }
      if (lastSegmentRole && lastSegmentRole !== 'assistant') return;

      const isThoughtPath =
        path.includes('/content/thoughts') ||
        path.includes('/content/reasoning') ||
        path.includes('/reasoning_content');
      const isTextPath =
        path === '/message/content/parts/0' ||
        /^\/message\/content\/parts\/\d+$/.test(path) ||
        path === '/message/content/text';

      if ((op === 'append' || op === 'add') && typeof val === 'string' && val.length > 0) {
        if (!isTextPath && !isThoughtPath) return;
        const dedupKey = `${activeSegment}|${path}|${val}`;
        if (seenAppends.has(dedupKey)) return;
        seenAppends.add(dedupKey);
        const store = isThoughtPath ? segmentThinking : segmentText;
        store.set(activeSegment, (store.get(activeSegment) || '') + val);
        emitDelta(isThoughtPath ? 'thinking' : 'text', val);
      } else if (op === 'replace' && typeof val === 'string' && val.length > 0) {
        if (isTextPath) {
          applySnapshotText(activeSegment, val, false);
        } else if (isThoughtPath) {
          applySnapshotText(activeSegment, val, true);
        }
      }
    }

    function handleMessageObject(msg) {
      if (!msg || typeof msg !== 'object') return;
      const role = msg.author && msg.author.role;
      if (role) lastSegmentRole = role;
      if (msg.id) activeSegment = String(msg.id);

      if (role && role !== 'assistant') return;

      const content = msg.content;
      if (content && typeof content === 'object') {
        if (Array.isArray(content.thoughts)) {
          const joined = content.thoughts
            .map((t) => (typeof t === 'string' ? t : (t && (t.content || t.summary)) || ''))
            .filter(Boolean)
            .join('\n');
          if (joined) applySnapshotText(activeSegment, joined, true);
        }
        if (content.content_type === 'thoughts' && typeof content.text === 'string') {
          applySnapshotText(activeSegment, content.text, true);
        } else if (Array.isArray(content.parts)) {
          const joined = content.parts.filter((p) => typeof p === 'string').join('');
          if (joined) applySnapshotText(activeSegment, joined, false);
        } else if (typeof content.text === 'string') {
          applySnapshotText(activeSegment, content.text, false);
        }
      }

      if (msg.status === 'finished_successfully') {
        if (sawOutput) {
          emitter.emit('done', '', '');
        } else {
          emitter.emit('error', '', 'chatgpt stream finished with empty content');
        }
      } else if (msg.status === 'interrupted' || msg.status === 'user_cancelled') {
        userStopped = true;
        emitter.emit('stopped', '', 'generation stopped');
      }
    }

    function handlePayload(obj) {
      if (!obj || typeof obj !== 'object') return;

      if (obj.error) {
        const errMsg =
          typeof obj.error === 'string'
            ? obj.error
            : obj.error.message || JSON.stringify(obj.error);
        if (isRateLimitText(errMsg)) {
          emitter.emit('rate_limited', '', errMsg, { retry_after_secs: 60 });
        } else {
          emitter.emit('error', '', errMsg);
        }
        return;
      }

      // Delta-encoding v1 patch list: { o: "patch", v: [{ p, o, v }, ...] }
      if (obj.o === 'patch' && Array.isArray(obj.v)) {
        for (const item of obj.v) {
          if (item && typeof item === 'object') {
            applyPatchOp(item.p || '', item.o || 'append', item.v);
          }
        }
        return;
      }

      // Single delta op: { p: "/message/content/parts/0", o: "append", v: "..." }
      if (typeof obj.p === 'string') {
        applyPatchOp(obj.p, obj.o || 'append', obj.v);
        return;
      }

      // Shorthand string delta: { v: "hello" } (default append to current segment text)
      if (typeof obj.v === 'string' && !obj.p && !obj.o && !obj.message) {
        if (!lastSegmentRole || lastSegmentRole === 'assistant') {
          const dedupKey = `${activeSegment}|shorthand|${obj.v}`;
          if (!seenAppends.has(dedupKey)) {
            seenAppends.add(dedupKey);
            segmentText.set(activeSegment, (segmentText.get(activeSegment) || '') + obj.v);
            emitDelta('text', obj.v);
          }
        }
        return;
      }

      // Nested message in `v.message` (add message envelope)
      if (obj.v && typeof obj.v === 'object' && obj.v.message) {
        handleMessageObject(obj.v.message);
        return;
      }

      // Classic full-snapshot frame: { message: { ... } }
      if (obj.message && typeof obj.message === 'object') {
        handleMessageObject(obj.message);
      }
    }

    return {
      markUserStopped() {
        userStopped = true;
      },
      feedLine(rawLine) {
        const line = rawLine.trim();
        if (!line) {
          currentEvent = '';
          return;
        }
        if (line.startsWith('event:')) {
          currentEvent = line.slice(6).trim().toLowerCase();
          return;
        }
        if (!line.startsWith('data:')) return;
        const payload = line.slice(5).trim();
        if (!payload) return;
        if (payload === '[DONE]') {
          if (userStopped) {
            emitter.emit('stopped', '', 'generation stopped');
          } else if (sawOutput) {
            emitter.emit('done', '', '');
          } else {
            emitter.emit('error', '', 'chatgpt stream ended with [DONE] and no content');
          }
          return;
        }
        if (currentEvent === 'error') {
          if (isRateLimitText(payload)) {
            emitter.emit('rate_limited', '', payload, { retry_after_secs: 60 });
          } else {
            emitter.emit('error', '', payload);
          }
          return;
        }
        try {
          handlePayload(JSON.parse(payload));
        } catch (_) {}
      },
      finishEof() {
        if (emitter.isTerminated()) return;
        if (userStopped) {
          emitter.emit('stopped', '', 'generation stopped');
        } else if (sawOutput) {
          emitter.emit('done', '', '');
        } else {
          emitter.emit('error', '', 'chatgpt SSE stream ended unexpectedly without content');
        }
      },
    };
  }

  let activeParser = null;

  function installFetchHook() {
    if (window.fetch && window.fetch.__wbChatgptWrapped) return;
    const origFetch = window.fetch;
    if (typeof origFetch !== 'function') return;

    const wrapped = async function (input, init) {
      const { url, method } = resolveRequestMeta(input, init);
      if (isStopRequest(url, method) && activeParser) {
        activeParser.markUserStopped();
      }

      const resp = await origFetch.apply(this, arguments);
      if (!isConversationStream(url, method)) return resp;

      const turnId = window.__WB_ACTIVE_TURN_ID__;
      if (!turnId) return resp;

      const emitter = makeEmitter(turnId);
      if (resp.status === 429) {
        const retryAfter = Number(resp.headers.get('retry-after') || 0);
        emitter.emit('rate_limited', '', 'HTTP 429 rate limited by ChatGPT', {
          retry_after_secs: retryAfter > 0 ? retryAfter : 60,
        });
        return resp;
      }
      if (resp.status === 401 || resp.status === 403) {
        emitter.emit('human_check', '', `HTTP ${resp.status} auth or Cloudflare check required`);
        return resp;
      }
      if (!resp.ok) {
        try {
          const clone = resp.clone();
          const bodyText = await clone.text();
          if (isRateLimitText(bodyText)) {
            emitter.emit('rate_limited', '', `HTTP ${resp.status}: ${bodyText.slice(0, 200)}`, {
              retry_after_secs: 60,
            });
          } else {
            emitter.emit('error', '', `HTTP ${resp.status}: ${bodyText.slice(0, 200)}`);
          }
        } catch (_) {
          emitter.emit('error', '', `HTTP ${resp.status} from ChatGPT conversation endpoint`);
        }
        return resp;
      }

      const ct = (resp.headers.get('content-type') || '').toLowerCase();
      if (!ct.includes('text/event-stream')) {
        return resp;
      }

      const parser = createChatgptStreamParser(emitter);
      activeParser = parser;

      const clone = resp.clone();
      (async () => {
        try {
          const reader = clone.body.getReader();
          const decoder = new TextDecoder();
          let buf = '';
          while (true) {
            const { value, done } = await reader.read();
            if (done) break;
            buf += decoder.decode(value, { stream: true });
            const lines = buf.split('\n');
            buf = lines.pop() || '';
            for (const line of lines) {
              parser.feedLine(line);
            }
          }
          if (buf.trim()) {
            parser.feedLine(buf);
          }
          parser.finishEof();
        } catch (err) {
          if (!emitter.isTerminated()) {
            const msg = String((err && err.message) || err || 'stream read failed');
            if (/abort/i.test(msg)) {
              emitter.emit('stopped', '', msg);
            } else {
              emitter.emit('error', '', msg);
            }
          }
        } finally {
          if (activeParser === parser) activeParser = null;
        }
      })();

      return resp;
    };

    wrapped.__wbChatgptWrapped = true;
    window.fetch = wrapped;
  }

  window.__wbEnsureChatgptHook = installFetchHook;
  window.__wbCreateChatgptStreamParser = createChatgptStreamParser;
  if (!window.__wbChatgptHookInstalled) {
    window.__wbChatgptHookInstalled = true;
    installFetchHook();
  }
})();

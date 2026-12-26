// Execution Context: MAIN world (page JavaScript context).
// Responsibilities: intercept window.fetch & XMLHttpRequest SSE streams, parse DeepSeek fragment patches,
// detect user stop_stream requests, capture accumulated_token_usage, and classify rate-limit errors.
(function () {
  const RATE_LIMIT_RE = /过于频繁|频率过快|稍后再发|稍后再试|请稍后重试|too frequently|rate limit|too many requests|too fast|usage cap|usage limit/i;

  function isRateLimitText(msg) {
    return Boolean(msg && RATE_LIMIT_RE.test(String(msg)));
  }

  function isMetadataPath(path) {
    if (!path) return false;
    const p = String(path).toLowerCase();
    return (
      p.includes('status') ||
      p.includes('elapsed') ||
      p.includes('token') ||
      p.includes('_id') ||
      p.endsWith('/id') ||
      p.includes('inserted_at') ||
      p.includes('has_pending') ||
      p.includes('ban_edit') ||
      p.includes('ban_regenerate') ||
      p.includes('search_indexes') ||
      p.includes('results')
    );
  }

  function isMetadataValue(val) {
    if (typeof val !== 'string') return false;
    const t = val.trim();
    return t === 'FINISHED' || t === 'WIP' || t === 'INCOMPLETE' || t === 'READY';
  }

  function fragTypeToKind(fragType) {
    const t = String(fragType || '').toUpperCase();
    if (t === 'THINK' || t === 'REASONING') return 'thinking';
    if (t === 'RESPONSE' || t === 'TEXT') return 'text';
    return null;
  }

  function createDeepseekStreamParser(emit) {
    const fragments = []; // [{ id, type, sentLen }]
    let activeIdx = -1;
    let currentPath = '';
    let currentEvent = '';
    let finished = false;
    let incomplete = false;
    let userStopped = false;
    let sawOutput = false;
    let terminalEmitted = false;
    let accumulatedTokens = null;
    let lineBuf = '';

    function emitContent(kind, delta) {
      if (!delta) return;
      sawOutput = true;
      emit(kind, delta);
    }

    function flushUsageIfAny() {
      if (typeof accumulatedTokens === 'number' && isFinite(accumulatedTokens) && accumulatedTokens > 0) {
        emit('usage', '', '', { accumulated_tokens: Math.floor(accumulatedTokens) });
      }
    }

    function emitTerminal(kind, errorMsg, extra) {
      if (terminalEmitted) return;
      if (kind === 'done') {
        flushUsageIfAny();
      }
      terminalEmitted = true;
      emit(kind, '', errorMsg || '', extra);
    }

    function emitDoneOnce() {
      if (terminalEmitted) return;
      if (userStopped) {
        emitTerminal('stopped', 'generation stopped by user');
      } else if (incomplete) {
        emitTerminal('error', 'DeepSeek response ended INCOMPLETE');
      } else if (sawOutput) {
        emitTerminal('done', '');
      } else {
        emitTerminal('error', 'DeepSeek stream finished with empty content');
      }
    }

    function recordAccumulatedTokens(val) {
      const n = Number(val);
      if (Number.isFinite(n) && n > 0) {
        accumulatedTokens = n;
      }
    }

    function upsertFragment(frag) {
      if (!frag || typeof frag !== 'object') return;
      const fragId = frag.id !== undefined && frag.id !== null ? String(frag.id) : null;
      const fragType = typeof frag.type === 'string' ? frag.type.toUpperCase() : null;
      const content = typeof frag.content === 'string' ? frag.content : '';

      let idx = -1;
      if (fragId !== null) {
        idx = fragments.findIndex((f) => f.id === fragId);
      }
      if (idx === -1) {
        const entry = {
          id: fragId !== null ? fragId : 'idx_' + fragments.length,
          type: fragType || 'RESPONSE',
          sentLen: 0,
        };
        fragments.push(entry);
        idx = fragments.length - 1;
      } else if (fragType) {
        fragments[idx].type = fragType;
      }
      activeIdx = idx;

      const entry = fragments[idx];
      const kind = fragTypeToKind(entry.type);
      if (kind && content.length > entry.sentLen) {
        const delta = content.slice(entry.sentLen);
        entry.sentLen = content.length;
        if (delta) emitContent(kind, delta);
      }
    }

    function resolveFragIndex(path) {
      const m = /response\/fragments\/(-?\d+)(?:\/|$)/.exec(path);
      if (m) {
        const rawIdx = parseInt(m[1], 10);
        if (rawIdx < 0) {
          const idx = fragments.length + rawIdx;
          return idx >= 0 ? idx : activeIdx;
        }
        return rawIdx < fragments.length ? rawIdx : activeIdx;
      }
      return activeIdx;
    }

    function appendContentByPath(path, delta, op) {
      if (typeof delta !== 'string' || !delta) return;
      if (isMetadataPath(path)) return;
      const idx = resolveFragIndex(path);
      if (idx >= 0 && fragments[idx]) {
        const entry = fragments[idx];
        const kind = fragTypeToKind(entry.type);
        if (!kind) return;
        if (op === 'SET') {
          if (delta.length > entry.sentLen) {
            const diff = delta.slice(entry.sentLen);
            entry.sentLen = delta.length;
            if (diff) emitContent(kind, diff);
          }
        } else {
          entry.sentLen += delta.length;
          emitContent(kind, delta);
        }
      } else {
        if (path.toLowerCase().includes('think') || path.toLowerCase().includes('reasoning')) {
          emitContent('thinking', delta);
        } else if (path.toLowerCase().includes('content') || path === '') {
          if (!isMetadataValue(delta)) emitContent('text', delta);
        }
      }
    }

    function applyPatch(path, op, val) {
      if (typeof path === 'string' && path.length > 0) {
        currentPath = path;
      }
      const p = typeof path === 'string' ? path : currentPath;
      const opUpper = typeof op === 'string' ? op.toUpperCase() : '';

      if (p === 'response/accumulated_token_usage' || p.endsWith('/accumulated_token_usage')) {
        recordAccumulatedTokens(val);
        return;
      }
      if (p === 'response/status' && typeof val === 'string') {
        const st = val.trim().toUpperCase();
        if (st === 'FINISHED') {
          finished = true;
        } else if (st === 'INCOMPLETE') {
          incomplete = true;
        }
        return;
      }
      if (isMetadataPath(p)) {
        return;
      }

      if (p === 'response/fragments' && Array.isArray(val)) {
        for (const frag of val) {
          upsertFragment(frag);
        }
        return;
      }

      if (p.startsWith('response/fragments/') && p.endsWith('/content') && typeof val === 'string') {
        appendContentByPath(p, val, opUpper || 'APPEND');
        return;
      }

      if (p.startsWith('response/fragments/') && p.endsWith('/type') && typeof val === 'string') {
        const idx = resolveFragIndex(p);
        if (idx >= 0 && fragments[idx]) {
          fragments[idx].type = val.toUpperCase();
        }
        return;
      }

      if (Array.isArray(val)) {
        for (const item of val) {
          if (!item || typeof item !== 'object') continue;
          if (typeof item.p === 'string') {
            applyPatch(item.p, item.o, item.v);
          } else if (typeof item.type === 'string' && ('content' in item || 'id' in item)) {
            upsertFragment(item);
          }
        }
        return;
      }

      if (val && typeof val === 'object' && val.response) {
        if (typeof val.response.accumulated_token_usage === 'number') {
          recordAccumulatedTokens(val.response.accumulated_token_usage);
        }
        if (Array.isArray(val.response.fragments)) {
          for (const frag of val.response.fragments) {
            upsertFragment(frag);
          }
        }
        if (val.response.status === 'FINISHED') {
          finished = true;
        } else if (val.response.status === 'INCOMPLETE') {
          incomplete = true;
        }
        return;
      }

      if (typeof val === 'string') {
        if (isMetadataValue(val)) return;
        appendContentByPath(p, val, opUpper || 'APPEND');
      }
    }

    function processLine(line) {
      const trimmed = line.replace(/\r$/, '');
      if (!trimmed) {
        currentEvent = '';
        return;
      }
      if (trimmed.startsWith('event:')) {
        currentEvent = trimmed.slice(6).trim().toLowerCase();
        return;
      }
      if (!trimmed.startsWith('data:')) return;
      const raw = trimmed.slice(5).trim();
      if (!raw) return;

      if (currentEvent === 'close' || currentEvent === 'finish') {
        emitDoneOnce();
        return;
      }
      if (raw === '[DONE]') {
        emitDoneOnce();
        return;
      }
      let obj;
      try {
        obj = JSON.parse(raw);
      } catch (_) {
        if (isRateLimitText(raw)) {
          emitTerminal('rate_limited', raw.slice(0, 200), { retry_after_secs: 60 });
        }
        return;
      }
      if (!obj || typeof obj !== 'object') return;

      if (obj.error || obj.code === 429 || (typeof obj.msg === 'string' && obj.code && obj.code !== 0)) {
        const errMsg =
          typeof obj.error === 'string'
            ? obj.error
            : (obj.error && obj.error.message) || obj.msg || JSON.stringify(obj);
        if (obj.code === 429 || isRateLimitText(errMsg)) {
          emitTerminal('rate_limited', errMsg, { retry_after_secs: 60 });
        } else {
          emitTerminal('error', errMsg);
        }
        return;
      }

      if (typeof obj.accumulated_token_usage === 'number') {
        recordAccumulatedTokens(obj.accumulated_token_usage);
      }

      if (obj.choices && obj.choices[0] && obj.choices[0].delta) {
        const d = obj.choices[0].delta;
        if (typeof d.reasoning_content === 'string' && d.reasoning_content) {
          emitContent('thinking', d.reasoning_content);
        }
        if (typeof d.content === 'string' && d.content) {
          emitContent('text', d.content);
        }
        if (obj.choices[0].finish_reason === 'stop') {
          finished = true;
        }
        return;
      }

      if ('v' in obj || 'p' in obj) {
        applyPatch(obj.p, obj.o, obj.v);
      } else if (typeof window !== 'undefined' && window.__WB_DEBUG_SSE__) {
        emit('debug_sse', JSON.stringify({ provider: 'deepseek', sample: raw.slice(0, 400) }));
      }
    }

    return {
      markUserStopped() {
        userStopped = true;
      },
      pushChunk(chunk) {
        if (!chunk) return;
        lineBuf += chunk;
        const lines = lineBuf.split('\n');
        lineBuf = lines.pop() || '';
        for (const line of lines) {
          processLine(line);
        }
      },
      finish() {
        if (lineBuf.trim()) {
          processLine(lineBuf);
          lineBuf = '';
        }
        emitDoneOnce();
      },
      isFinished() {
        return finished;
      },
      isDoneEmitted() {
        return terminalEmitted;
      },
    };
  }

  if (typeof window !== 'undefined') {
    window.__wbCreateDeepseekParser = createDeepseekStreamParser;
  }
  if (typeof module !== 'undefined' && module.exports) {
    module.exports = { createDeepseekStreamParser, isRateLimitText };
  }
  if (typeof window === 'undefined') return;

  function isTargetRequest(method, url) {
    return String(method || 'GET').toUpperCase() === 'POST' && String(url || '').includes('/api/v0/chat/completion');
  }

  function isStopRequest(method, url) {
    return String(method || 'GET').toUpperCase() === 'POST' && String(url || '').includes('/api/v0/chat/stop_stream');
  }

  function makeEmitter() {
    const turnId = window.__WB_ACTIVE_TURN_ID__ || '';
    const eventName = window.__WB_CHANNEL_EVENT__;
    let seq = 1;
    return function emit(kind, text, error, extra) {
      if (!eventName || !turnId) return;
      const detail = Object.assign(
        {
          turn_id: turnId,
          seq: seq++,
          kind,
          text: text || '',
          error: error || '',
        },
        extra || {}
      );
      window.dispatchEvent(new CustomEvent(eventName, { detail }));
    };
  }

  let activeParser = null;

  function installFetchHook() {
    if (window.fetch && window.fetch.__wbDeepseekWrapped) return;
    const origFetch = window.fetch;
    if (typeof origFetch !== 'function') return;

    const wrapped = async function (input, init) {
      const url = typeof input === 'string' ? input : (input && input.url) || '';
      const method = (init && init.method) || (input && input.method) || 'GET';

      if (isStopRequest(method, url) && activeParser) {
        activeParser.markUserStopped();
      }

      const res = await origFetch.apply(this, arguments);

      if (isTargetRequest(method, url)) {
        const emit = makeEmitter();
        if (res.status === 429) {
          const retryAfter = Number(res.headers.get('retry-after') || 0);
          emit('rate_limited', '', 'HTTP 429 from DeepSeek completion', {
            retry_after_secs: retryAfter > 0 ? retryAfter : 60,
          });
          return res;
        }
        if (res.status === 401 || res.status === 403) {
          emit('human_check', '', 'HTTP ' + res.status + ' auth or verification required');
          return res;
        }
        if (!res.ok || !res.body) {
          try {
            const cloneErr = res.clone();
            const bodyText = await cloneErr.text();
            if (isRateLimitText(bodyText)) {
              emit('rate_limited', '', 'HTTP ' + res.status + ': ' + bodyText.slice(0, 200), {
                retry_after_secs: 60,
              });
            } else {
              emit('error', '', 'HTTP ' + res.status + ': ' + bodyText.slice(0, 200));
            }
          } catch (_) {
            emit('error', '', 'HTTP ' + res.status);
          }
          return res;
        }
        const clone = res.clone();
        const parser = createDeepseekStreamParser(emit);
        activeParser = parser;
        (async () => {
          try {
            const reader = clone.body.getReader();
            const dec = new TextDecoder();
            while (true) {
              const { done, value } = await reader.read();
              if (done) break;
              parser.pushChunk(dec.decode(value, { stream: true }));
            }
            parser.pushChunk(dec.decode());
            parser.finish();
          } catch (err) {
            if (!parser.isDoneEmitted()) {
              const msg = String((err && err.message) || err || 'stream read error');
              if (/abort/i.test(msg)) {
                emit('stopped', '', msg);
              } else {
                emit('error', '', msg);
              }
            }
          } finally {
            if (activeParser === parser) activeParser = null;
          }
        })();
      }
      return res;
    };
    wrapped.__wbDeepseekWrapped = true;
    window.fetch = wrapped;
  }

  window.__wbEnsureDeepseekHook = installFetchHook;

  if (window.__wbDeepseekHookInstalled) {
    installFetchHook();
    return;
  }
  window.__wbDeepseekHookInstalled = true;

  // 1) 拦截 window.fetch
  installFetchHook();

  // 2) 拦截 XMLHttpRequest（DeepSeek 网页版实际走 XHR）
  const origOpen = XMLHttpRequest.prototype.open;
  const origSend = XMLHttpRequest.prototype.send;

  XMLHttpRequest.prototype.open = function (method, url) {
    this.__wbMethod = method;
    this.__wbUrl = url;
    return origOpen.apply(this, arguments);
  };

  XMLHttpRequest.prototype.send = function () {
    if (isStopRequest(this.__wbMethod, this.__wbUrl) && activeParser) {
      activeParser.markUserStopped();
    }
    if (isTargetRequest(this.__wbMethod, this.__wbUrl)) {
      const xhr = this;
      const emit = makeEmitter();
      const parser = createDeepseekStreamParser(emit);
      activeParser = parser;
      let lastOffset = 0;
      let errored = false;

      const drain = () => {
        try {
          const text = typeof xhr.responseText === 'string' ? xhr.responseText : '';
          if (text.length > lastOffset) {
            const delta = text.slice(lastOffset);
            lastOffset = text.length;
            parser.pushChunk(delta);
          }
        } catch (_) {}
      };

      xhr.addEventListener('progress', drain);

      xhr.addEventListener('readystatechange', () => {
        if (xhr.readyState === 3) {
          drain();
        } else if (xhr.readyState === 4) {
          drain();
          if (activeParser === parser) activeParser = null;
          if (errored || parser.isDoneEmitted()) return;
          if (xhr.status === 429) {
            errored = true;
            emit('rate_limited', '', 'HTTP 429 from DeepSeek XHR completion', { retry_after_secs: 60 });
          } else if (xhr.status === 401 || xhr.status === 403) {
            errored = true;
            emit('human_check', '', 'HTTP ' + xhr.status + ' auth or verification required');
          } else if (xhr.status >= 400) {
            errored = true;
            const body = typeof xhr.responseText === 'string' ? xhr.responseText : '';
            if (isRateLimitText(body)) {
              emit('rate_limited', '', 'HTTP ' + xhr.status + ': ' + body.slice(0, 200), { retry_after_secs: 60 });
            } else {
              emit('error', '', 'HTTP ' + xhr.status + ' from DeepSeek XHR completion');
            }
          } else if (xhr.status === 0 && !parser.isFinished()) {
            errored = true;
            emit('error', '', 'DeepSeek XHR connection closed unexpectedly');
          } else {
            parser.finish();
          }
        }
      });

      xhr.addEventListener('error', () => {
        if (activeParser === parser) activeParser = null;
        if (!errored && !parser.isDoneEmitted()) {
          errored = true;
          emit('error', '', 'DeepSeek XHR network error');
        }
      });

      xhr.addEventListener('abort', () => {
        if (activeParser === parser) activeParser = null;
        if (!errored && !parser.isDoneEmitted()) {
          errored = true;
          emit('stopped', '', 'DeepSeek XHR aborted');
        }
      });
    }
    return origSend.apply(this, arguments);
  };
})();
